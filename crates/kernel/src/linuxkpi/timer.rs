//! Kernel-side definitions for `include/linux/timer.h`: the
//! `jiffies` variable plus `timer_setup`/`mod_timer`/`del_timer`.
//! `del_timer_sync` is not declared in the header and is therefore
//! deliberately absent here (it needs wait-queue semantics of its
//! own; see the header comment).
//!
//! # Tick rate (documented, not invented)
//!
//! One jiffy is one DragOS tick: `crate::time::TICKS` increments
//! once per LAPIC timer tick at the kernel's nominal 1 ms tick
//! (`time.rs`: "This will increment 1000 times a second", LAPIC
//! calibration stub notwithstanding — AGENTS.md §7). The header
//! defines no HZ/msecs_to_jiffies conversion and neither does this
//! file: drivers take expiries from `jiffies` arithmetic only.
//! `jiffies` mirrors `TICKS` (zero-extended), updated once per tick
//! on CPU0 by [`tick_update_cpu0`].
//!
//! # Expiry scan and the parent-owned tick hook
//!
//! Armed timers live in a fixed-capacity leaf-lock registry keyed
//! by their `timer_list` address (the skeleton struct has no
//! linkage field of its own, so — like the spinlock side tables in
//! `hooks.rs` — kernel state that does not fit the C layout lives
//! beside it). The scan runs from [`tick_update_cpu0`], which the
//! parent must call once per tick on CPU0. The exact drafted
//! one-liner is in this directory's `README.md` (primary draft:
//! first statement of `vdso::tick_update`, before its `READY`
//! gate; equivalent alternative: the CPU0 block of
//! `time::timer_rust_handler` beside `expire_posix_timers` — pick
//! one). Until that line lands, `jiffies` stays 0 and no timer
//! fires: loud at link/behaviour level, never fake.
//!
//! The scan extracts every due timer under the registry lock,
//! snapshots its callback, drops the lock, and only then invokes
//! callbacks — so a callback may freely re-arm itself (`mod_timer`
//! re-inserts), queue work, or delete other timers. Callbacks run
//! in the CPU0 tick handler with interrupts masked (atomic
//! context, per the header): they may re-arm, queue work and do
//! atomic stores, and must never sleep or take a sleeping mutex,
//! `process.lock()` or `mm_lock` (AGENTS.md §1 corollary).
//!
//! # Return-value conventions (pinned here, per the header TODO)
//!
//! - `mod_timer` returns 1 if the timer was already pending
//!   (rearmed), 0 if it was not armed. An `expires` in the past is
//!   armed normally and fires on the next tick scan (never
//!   synchronously inside `mod_timer`, so callbacks cannot re-enter
//!   the scan).
//! - `del_timer` returns 1 if it removed a pending timer, 0 if the
//!   timer was not pending. It does not wait for a callback that
//!   has already been extracted/started (header contract); a
//!   callback extracted concurrently with `del_timer` may still
//!   run once — the same race Linux documents without the `_sync`
//!   variant.
//! - `timer_setup` disarms any pending instance (re-initialisation
//!   semantics), zeroes `expires`/`data`, stores `flags`, and
//!   panics loudly on non-zero `flags` (only 0 is defined yet) and
//!   on a NULL timer. A NULL callback is accepted by setup but
//!   `mod_timer` panics on it (arming a timer that cannot fire is
//!   a driver bug, not a state to fake).
//!
//! # Capacity
//!
//! The registry holds `MAX_TIMERS` armed timers; arming beyond
//! that panics loudly (there is no error channel in the void/
//! int-shaped API that would not be misread as success). Raise the
//! constant if a driver set needs more.

use core::ffi::c_int;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::sync::spinlock::SpinLock;

/// Mirror of the callback type in `struct timer_list` (timer.h):
/// the callback receives the timer itself.
pub type TimerCallback = extern "C" fn(*mut TimerList);

/// Mirror of `struct timer_list` (timer.h), field-for-field.
#[repr(C)]
pub struct TimerList {
    pub function: Option<TimerCallback>,
    pub expires: u64,
    pub data: u64,
    pub flags: u32,
}

const _: () = {
    assert!(core::mem::size_of::<TimerList>() == 32);
    assert!(core::mem::align_of::<TimerList>() == 8);
    assert!(core::mem::offset_of!(TimerList, function) == 0);
    assert!(core::mem::offset_of!(TimerList, expires) == 8);
    assert!(core::mem::offset_of!(TimerList, data) == 16);
    assert!(core::mem::offset_of!(TimerList, flags) == 24);
};

/// `extern volatile unsigned long jiffies` (timer.h). `unsigned
/// long` is 64-bit on this target. Written once per tick on CPU0
/// by `tick_update_cpu0` through an atomic view; C readers treat
/// it as volatile. Nothing else may write it.
#[unsafe(no_mangle)]
pub static mut jiffies: u64 = 0;

/// Max simultaneously armed timers (see module docs).
const MAX_TIMERS: usize = 32;

struct ArmedTimers {
    slots: [*mut TimerList; MAX_TIMERS],
    len: usize,
}

// SAFETY: every access to the raw pointers inside is serialized by the
// SpinLock<ArmedTimers> static that owns this registry.
unsafe impl Send for ArmedTimers {}

impl ArmedTimers {
    const fn new() -> Self {
        Self {
            slots: [core::ptr::null_mut(); MAX_TIMERS],
            len: 0,
        }
    }

    fn position(&self, timer: *mut TimerList) -> Option<usize> {
        self.slots[..self.len].iter().position(|&t| t == timer)
    }

    fn remove(&mut self, idx: usize) {
        self.len -= 1;
        self.slots[idx] = self.slots[self.len];
        self.slots[self.len] = core::ptr::null_mut();
    }
}

static ARMED: SpinLock<ArmedTimers> = SpinLock::named("KPI_TIMERS", ArmedTimers::new());

fn jiffies_atomic() -> &'static AtomicU64 {
    // SAFETY: `jiffies` is a single `u64` static (8/8, as asserted
    // by the layout discipline for `unsigned long` on x86_64);
    // `AtomicU64` has identical size/alignment, so viewing it
    // atomically is sound. Only `tick_update_cpu0` writes it.
    unsafe { &*core::ptr::addr_of_mut!(jiffies).cast::<AtomicU64>() }
}

fn require_timer(timer: *mut TimerList, who: &str) {
    if timer.is_null() {
        panic!("linuxkpi: NULL timer_list passed to {who}");
    }
}

/// Field accessors. SAFETY (shared contract, per function):
/// `timer` addresses a live `timer_list` (header layout asserted
/// above). `expires`/callback writes happen under the `ARMED` lock
/// (serialised with the tick scan); drivers write `function`/`data`
/// only via `timer_setup`/before arming, never while armed — the
/// same discipline the header's setup API implies.
fn read_function(timer: *mut TimerList) -> Option<TimerCallback> {
    // SAFETY: per the helper contract above.
    unsafe { core::ptr::addr_of!((*timer).function).read() }
}

fn write_function(timer: *mut TimerList, f: Option<TimerCallback>) {
    // SAFETY: per the helper contract above; called from
    // `timer_setup`, where the caller has exclusive access.
    unsafe { core::ptr::addr_of_mut!((*timer).function).write(f) }
}

fn write_expires(timer: *mut TimerList, expires: u64) {
    // SAFETY: per the helper contract above; `mod_timer` calls this
    // under the `ARMED` lock.
    unsafe { core::ptr::addr_of_mut!((*timer).expires).write(expires) }
}

fn write_setup_fields(timer: *mut TimerList, f: Option<TimerCallback>, flags: u32) {
    // SAFETY: per the helper contract above; `timer_setup` calls
    // this with the `ARMED` lock held and caller-exclusive access.
    unsafe {
        core::ptr::addr_of_mut!((*timer).function).write(f);
        core::ptr::addr_of_mut!((*timer).expires).write(0);
        core::ptr::addr_of_mut!((*timer).data).write(0);
        core::ptr::addr_of_mut!((*timer).flags).write(flags);
    }
}

/// Per-tick entry point (CPU0 only): mirror `TICKS` into `jiffies`
/// and fire every timer whose expiry has passed.
///
/// Called from the parent-owned tick path — see the module docs and
/// `README.md` for the drafted one-liner. Must run with no KPI
/// timer lock held (it takes `ARMED` itself, as a leaf lock) and
/// in the tick handler's atomic context; callbacks inherit that
/// context. Idempotent for a repeated call within the same tick
/// (due timers are extracted exactly once), so stray extra calls
/// from the alternate draft site are harmless.
pub fn tick_update_cpu0() {
    let now = crate::time::TICKS.load(Ordering::Relaxed) as u64;
    jiffies_atomic().store(now, Ordering::Relaxed);

    // Extract due timers (with callback snapshots) under the lock...
    let mut due = [core::ptr::null_mut::<TimerList>(); MAX_TIMERS];
    let mut due_fns: [Option<TimerCallback>; MAX_TIMERS] = [None; MAX_TIMERS];
    let mut due_len = 0usize;
    {
        // Tick context: never block pre-EOI (see wake_expired_waiters).
        let Some(mut armed) = ARMED.try_lock() else { return };
        let mut i = 0;
        while i < armed.len {
            let timer = armed.slots[i];
            // SAFETY: `timer` comes from our own armed registry, so
            // it addresses a live `timer_list`; reading `expires`
            // under the lock is serialised with `mod_timer`.
            let expires = unsafe { core::ptr::addr_of!((*timer).expires).read() };
            if expires <= now {
                due[due_len] = timer;
                due_fns[due_len] = read_function(timer);
                due_len += 1;
                armed.remove(i);
                // Do not advance `i`: the swap-remove moved the last
                // entry into slot `i`, which must be examined next.
            } else {
                i += 1;
            }
        }
    }
    // ...then run callbacks lock-free, in the tick handler's
    // atomic context (see module docs for what callbacks may do).
    for (timer, func) in due[..due_len]
        .iter()
        .copied()
        .zip(due_fns[..due_len].iter().copied())
    {
        match func {
            Some(f) => {
                // The snapshot was taken under the lock from the
                // live timer above; `mod_timer` rejects NULL
                // callbacks, so a due timer always has one.
                f(timer);
            }
            None => panic!(
                "linuxkpi: timer at {timer:p} expired with NULL callback \
                 (armed without timer_setup?)"
            ),
        }
    }
}

/// `void timer_setup(struct timer_list *timer, void (*function)(...),
/// unsigned int flags)` (timer.h). Initialises the callback/expiry/
/// data/flags fields and disarms any pending instance. Only
/// `flags == 0` is defined; other values panic (see module docs).
///
/// # Safety (caller contract, per the header)
/// `timer` must address a live `timer_list` the caller exclusively
/// owns (not armed/firing elsewhere) for the call.
#[unsafe(no_mangle)]
pub extern "C" fn timer_setup(timer: *mut TimerList, function: Option<TimerCallback>, flags: u32) {
    require_timer(timer, "timer_setup");
    if flags != 0 {
        panic!(
            "linuxkpi: timer_setup flags={flags:#x} at {timer:p}; \
             only flags==0 is defined at this milestone"
        );
    }
    let mut armed = ARMED.lock();
    if let Some(idx) = armed.position(timer) {
        armed.remove(idx);
    }
    write_setup_fields(timer, function, flags);
}

/// `int mod_timer(struct timer_list *timer, unsigned long expires)`
/// (timer.h) — (re)arm `timer` to fire at jiffies time `expires`.
/// Returns 1 if the timer was already pending, 0 otherwise (pinned
/// convention, see module docs). A past expiry fires on the next
/// tick scan, never synchronously.
///
/// # Safety (caller contract, per the header)
/// `timer` must address a live `timer_list` initialised by
/// `timer_setup` (or `DEFINE_TIMER`) with a non-NULL callback, and
/// must outlive the armed period (disarm with `del_timer` first).
#[unsafe(no_mangle)]
pub extern "C" fn mod_timer(timer: *mut TimerList, expires: u64) -> c_int {
    require_timer(timer, "mod_timer");
    if read_function(timer).is_none() {
        panic!("linuxkpi: mod_timer on timer at {timer:p} with NULL callback (timer_setup not called?)");
    }
    let mut armed = ARMED.lock();
    let was_pending = match armed.position(timer) {
        Some(_) => true,
        None => {
            if armed.len >= MAX_TIMERS {
                panic!(
                    "linuxkpi: timer registry full ({} armed); \
                     raise MAX_TIMERS in linuxkpi/timer.rs",
                    MAX_TIMERS
                );
            }
            let idx = armed.len;
            armed.slots[idx] = timer;
            armed.len += 1;
            false
        }
    };
    write_expires(timer, expires);
    was_pending as c_int
}

/// `int del_timer(struct timer_list *timer)` (timer.h) — cancel
/// `timer` if pending. Returns 1 if a pending timer was removed,
/// 0 if it was not pending (pinned convention, see module docs).
/// Does not wait for a callback already running.
///
/// # Safety (caller contract, per the header)
/// `timer` must address a live `timer_list`.
#[unsafe(no_mangle)]
pub extern "C" fn del_timer(timer: *mut TimerList) -> c_int {
    require_timer(timer, "del_timer");
    let mut armed = ARMED.lock();
    match armed.position(timer) {
        Some(idx) => {
            armed.remove(idx);
            1
        }
        None => 0,
    }
}
