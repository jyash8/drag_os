//! Kernel-side definitions for every `extern "C"` hook declared in
//! `crates/linuxkpi/src/lib.rs`, plus the C backends declared in
//! `crates/linuxkpi/include/linux/kernel.h` (`kpi_bug_on`/`kpi_warn_on`)
//! and thin C-name wrappers for `include/linux/spinlock.h`/`mutex.h`.
//!
//! Signatures match the declarations exactly (see `README.md` in this
//! directory for the mapping table). The lock types below are local
//! `#[repr(C)]` mirrors of the linuxkpi crate's `KpiSpinLock`/
//! `KpiMutex` (single `u32` word, private field there); the hooks only
//! ever receive pointers to these types, so the kernel does not need a
//! Cargo dependency on the not-yet-workspace-member `linuxkpi` crate
//! for these definitions to link. The size/alignment asserts below are
//! the pin: if the crate layout ever changes, these asserts (and the
//! parent's layout-pinning exercise) must change with it.
//!
//! # Why a side table (spinlock/mutex storage)
//!
//! The placeholder layouts are a single `u32` word. DragOS's real
//! `SpinLock<T>` (`crate::arch::sync::spinlock::SpinLock`) is far
//! larger: it carries holder-CPU/RIP/file/line diagnostics used by the
//! same-CPU-reentry and AB-BA deadlock panics, an `SPIN_WAIT_ON` slot,
//! and the protected payload. There is no faithful way to store that
//! state *in* a 4-byte word, and faking the hooks with a no-op CAS on
//! the word would silently drop the reentry diagnostic and diverge
//! from every other kernel lock. So each lock pointer is mapped
//! through a small static side table to a slot containing a real
//! `SpinLock<()>`. The claim scan is lock-free (per-slot `AtomicUsize`
//! key claimed with CAS) and no table lock is ever held while
//! acquiring a slot lock — holding one would invert AGENTS.md §1
//! ordering and self-deadlock on nested KPI locks (DragOS spinlocks
//! are non-reentrant and panic on same-CPU reentry).
//!
//! Consequences, all documented rather than hidden:
//!
//! - Capacity is bounded (`MAX_SPIN_SLOTS`/`MAX_MUTEX_SLOTS` distinct
//!   lock addresses). Exhaustion panics loudly; it never degrades to
//!   "unlocked". Raising the constants costs ~90 bytes of `.bss` per
//!   slot. The proper fix at layout-pinning time is to grow
//!   `KpiSpinLock`/`KpiMutex` to embed the real primitive and delete
//!   the side tables (parent-owned change to `crates/linuxkpi`).
//! - Slots are never recycled. If a lock object is freed after being
//!   unlocked (the Linux contract) and a new lock lands at the same
//!   address, it reuses the old, unlocked slot — semantically fine.
//!   Freeing a *locked* lock is a caller contract violation in Linux
//!   too; here it would additionally leak the slot locked forever.
//! - An RAII `SpinLockGuard` cannot cross the C ABI or live inside
//!   the 4-byte lock word, so acquisition leaks the guard with
//!   `core::mem::forget` and release calls `SpinLock::force_unlock`
//!   plus a manual replicate of the guard-drop interrupt restore.
//!   The pre-lock interrupt state is recorded per slot
//!   (`saved_if_enabled`, written only by the holder after acquiring,
//!   read only by the holder at unlock) because a per-CPU single slot
//!   would break nested acquisitions of different locks. Caveat:
//!   `force_unlock` does not clear the holder metadata (private to
//!   `SpinLock`), so stale holder CPU/RIP may linger in diagnostics
//!   until the next acquisition overwrites it; `is_locked` is false,
//!   so no correctness check reads it. Holder file/line reported by
//!   `SpinLock` diagnostics will also name this file (the `lock()`
//!   call site here), not the original C driver line.
//! - Cross-CPU lock/unlock pairing is not supported: `saved_if_enabled`
//!   describes the locking CPU's interrupt state, so (as with Linux
//!   irqsave discipline in practice) unlock must happen on the same
//!   CPU/context that locked. The `state`/`locked` word is mirrored
//!   (1 = held, 0 = free) purely as advisory debug state; drivers must
//!   not read or write it (per the headers).
//!
//! # Mutex semantics at M0 (explicit placeholder)
//!
//! `kpi_mutex_lock` does **not** park. It busy-retries the slot's
//! `SpinLock::try_lock`; a failed try restores the caller's interrupt
//! state, so the timer can preempt this CPU and run a same-CPU holder
//! (no same-CPU livelock), and on success the caller's original IF is
//! restored for the hold duration. That gives mutual exclusion with
//! preemptible spinning, not Linux sleeping-mutex semantics: no
//! fairness/FIFO, wasted CPU under contention, and it must still never
//! be called while holding a spinlock/`FRAME_ALLOCATOR`/`process.lock()`
//! or in IRQ context (AGENTS.md §1 corollary) — a warning is printed
//! when entry IF is masked, but a full sleep-in-atomic assert needs
//! preempt-count infrastructure that does not exist yet. Real parking
//! needs a new `PendingBlock` variant in `tasks/wait.rs` plus park/
//! wake branches in `tasks/wait.rs`/`smp.rs` (parent-owned files);
//! see `README.md`. Callers must also not rely on the spinning loop
//! being fair or on it holding interrupts masked (it does not).

use core::ffi::{CStr, c_char, c_int};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::arch::sync::spinlock::SpinLock;
use crate::interrupts::{disable_interrupts, enable_interrupts, interrupts_enabled};

/// Maximum number of distinct spinlock addresses mapped through the
/// side table (see module docs). Exhaustion panics.
const MAX_SPIN_SLOTS: usize = 64;
/// Maximum number of distinct mutex addresses mapped (see above).
const MAX_MUTEX_SLOTS: usize = 32;

// ---------------------------------------------------------------------------
// ABI mirror types (must match `crates/linuxkpi/src/lib.rs` layouts).
// ---------------------------------------------------------------------------

/// Mirror of `linuxkpi::KpiSpinLock`: one `u32` state word, 0 = free.
/// The word is only ever written by these hooks (advisory mirror of
/// the side slot's lock state); driver code must not touch it.
#[repr(C)]
pub struct KpiSpinLock {
    state: u32,
}

impl KpiSpinLock {
    pub const fn new() -> Self {
        Self { state: 0 }
    }
}

/// Mirror of `linuxkpi::KpiMutex`: one `u32` word, 0 = free.
#[repr(C)]
pub struct KpiMutex {
    locked: u32,
}

impl KpiMutex {
    pub const fn new() -> Self {
        Self { locked: 0 }
    }
}

const _: () = {
    assert!(core::mem::size_of::<KpiSpinLock>() == 4);
    assert!(core::mem::align_of::<KpiSpinLock>() == 4);
    assert!(core::mem::offset_of!(KpiSpinLock, state) == 0);
    assert!(core::mem::size_of::<KpiMutex>() == 4);
    assert!(core::mem::align_of::<KpiMutex>() == 4);
    assert!(core::mem::offset_of!(KpiMutex, locked) == 0);
};

// ---------------------------------------------------------------------------
// Side tables.
// ---------------------------------------------------------------------------

struct SpinSlot {
    key: AtomicUsize,
    saved_if_enabled: AtomicBool,
    inner: SpinLock<()>,
}

impl SpinSlot {
    const fn new() -> Self {
        Self {
            key: AtomicUsize::new(0),
            saved_if_enabled: AtomicBool::new(false),
            inner: SpinLock::new(()),
        }
    }
}

static SPIN_SLOTS: [SpinSlot; MAX_SPIN_SLOTS] = [const { SpinSlot::new() }; MAX_SPIN_SLOTS];

struct MutexSlot {
    key: AtomicUsize,
    saved_if_enabled: AtomicBool,
    inner: SpinLock<()>,
}

impl MutexSlot {
    const fn new() -> Self {
        Self {
            key: AtomicUsize::new(0),
            saved_if_enabled: AtomicBool::new(false),
            inner: SpinLock::new(()),
        }
    }
}

static MUTEX_SLOTS: [MutexSlot; MAX_MUTEX_SLOTS] = [const { MutexSlot::new() }; MAX_MUTEX_SLOTS];

/// Find the spin slot for `lock`, claiming an empty one if needed.
///
/// Lock-free by design (AGENTS.md §1): this scan takes no lock, so it
/// is safe to call with interrupts masked and can never invert the
/// lock order or re-enter a held table lock on nested acquisitions.
/// A NULL `lock` never reaches here (callers panic first), so 0 is a
/// safe "empty" sentinel; a slot's `SpinLock` is const-initialized,
/// so a slot won by a racing claim is usable immediately.
///
/// The scan is strictly sequential per slot (load, then CAS on that
/// same slot, reloading the CAS failure value) — that ordering is
/// what guarantees at most one slot per address: a CPU that stalls
/// between load and CAS loses with the winner's address in hand and
/// returns the winner's slot instead of claiming a second one.
/// Slots never return to empty, so a full pass with no claim and no
/// match means the table is genuinely full for this address.
fn spin_slot_for(lock: *mut KpiSpinLock) -> &'static SpinSlot {
    let addr = lock as usize;
    for slot in &SPIN_SLOTS {
        match slot.key.load(Ordering::Acquire) {
            k if k == addr => return slot,
            0 => match slot
                .key
                .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return slot,
                Err(actual) if actual == addr => return slot,
                Err(_) => continue,
            },
            _ => continue,
        }
    }
    panic!(
        "linuxkpi: spinlock side table exhausted ({} slots) for lock at {addr:#x}; \
         raise MAX_SPIN_SLOTS in linuxkpi/hooks.rs (see README.md)",
        SPIN_SLOTS.len()
    );
}

/// Find the mutex slot for `mutex`, claiming an empty one if needed.
/// Same lock-free sequential claim as `spin_slot_for` (keep in sync).
fn mutex_slot_for(mutex: *mut KpiMutex) -> &'static MutexSlot {
    let addr = mutex as usize;
    for slot in &MUTEX_SLOTS {
        match slot.key.load(Ordering::Acquire) {
            k if k == addr => return slot,
            0 => match slot
                .key
                .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return slot,
                Err(actual) if actual == addr => return slot,
                Err(_) => continue,
            },
            _ => continue,
        }
    }
    panic!(
        "linuxkpi: mutex side table exhausted ({} slots) for mutex at {addr:#x}; \
         raise MAX_MUTEX_SLOTS in linuxkpi/hooks.rs (see README.md)",
        MUTEX_SLOTS.len()
    );
}

/// Advisory mirror word views. SAFETY (both helpers): per the caller
/// contract every hook documents, the pointer addresses a live,
/// properly initialized (zero-init statics included) lock object of
/// align 4 whose first word is the `u32` state; `AtomicU32` has the
/// same size/alignment/layout as `u32`, so viewing the word atomically
/// is sound. Only these hooks write the word.
fn spin_state(lock: *mut KpiSpinLock) -> &'static AtomicU32 {
    // SAFETY: see helper contract above; `addr_of_mut!` derives the
    // field pointer without creating an intermediate reference.
    unsafe { &*core::ptr::addr_of_mut!((*lock).state).cast::<AtomicU32>() }
}

/// See `spin_state`.
fn mutex_locked(mutex: *mut KpiMutex) -> &'static AtomicU32 {
    // SAFETY: same contract as `spin_state`, for the mutex word.
    unsafe { &*core::ptr::addr_of_mut!((*mutex).locked).cast::<AtomicU32>() }
}

fn require_spinlock(lock: *mut KpiSpinLock, who: &str) {
    if lock.is_null() {
        panic!("linuxkpi: NULL spinlock passed to {who}");
    }
}

fn require_mutex(mutex: *mut KpiMutex, who: &str) {
    if mutex.is_null() {
        panic!("linuxkpi: NULL mutex passed to {who}");
    }
}

// ---------------------------------------------------------------------------
// Spin slot helpers (shared actual work for the kpi_* hooks and the
// C-name wrappers, so each behaviour exists exactly once).
// ---------------------------------------------------------------------------

/// Acquire `slot` DragOS-style (interrupts masked while held) and
/// remember the pre-lock interrupt state in the slot. The caller must
/// be the prospective holder; on return this CPU holds the lock.
/// Returns the pre-lock interrupt state (the irqsave flags bit).
fn spin_acquire(slot: &SpinSlot) -> bool {
    let was_enabled = interrupts_enabled();
    let guard = slot.inner.lock();
    // Only the holder writes `saved_if_enabled`, and only after
    // acquiring, so no other CPU can race this store (waiters are
    // still spinning inside `lock()`); unlock reads it back under
    // the same single-holder discipline.
    slot.saved_if_enabled.store(was_enabled, Ordering::Release);
    // The RAII guard cannot outlive this C-ABI call or be stored in
    // the 4-byte lock word; releasing is done explicitly at unlock
    // via `force_unlock` + the saved-IF restore (see module docs).
    core::mem::forget(guard);
    was_enabled
}

/// Try to acquire `slot`; on success behaves exactly like
/// `spin_acquire`. On failure the interrupt state is unchanged from
/// entry (`SpinLock::try_lock` restores it itself).
fn spin_try_acquire(slot: &SpinSlot) -> bool {
    let was_enabled = interrupts_enabled();
    match slot.inner.try_lock() {
        Some(guard) => {
            slot.saved_if_enabled.store(was_enabled, Ordering::Release);
            core::mem::forget(guard);
            true
        }
        None => false,
    }
}

fn spin_release_slot(slot: &SpinSlot, who: &str) {
    if !slot.inner.is_locked() {
        panic!("linuxkpi: {who} on unlocked spinlock (double unlock?)");
    }
    let was_enabled = slot.saved_if_enabled.load(Ordering::Acquire);
    // SAFETY: the hook contract guarantees the caller holds this slot
    // via a matching acquire by this CPU/context. `force_unlock` is
    // the guard-drop release minus holder-metadata clearing (private
    // fields; stale values are inert while `is_locked` is false) and
    // minus the interrupt restore, which we replicate immediately
    // below from the lock-time saved state.
    unsafe { slot.inner.force_unlock() };
    if was_enabled {
        enable_interrupts();
    }
}

// ---------------------------------------------------------------------------
// kpi_print (declared in crates/linuxkpi/src/lib.rs)
// ---------------------------------------------------------------------------

fn level_name(level: c_int) -> &'static str {
    match level {
        0 => "EMERG",
        1 => "ALERT",
        2 => "CRIT",
        3 => "ERR",
        4 => "WARNING",
        5 => "NOTICE",
        6 => "INFO",
        7 => "DEBUG",
        _ => "UNKNOWN",
    }
}

/// Kernel-side definition of the single print hook declared in
/// `crates/linuxkpi/src/lib.rs`
/// (`fn kpi_print(level: c_int, text: *const u8, len: usize)`).
///
/// Forwards to the kernel debug-print path used across the fs/tasks
/// code (`crate::dprint!`, defined in `debugcon.rs`): bytes go to the
/// QEMU isa-debugcon (0x402 → `uefi_debug.log`), serialized across
/// CPUs by the debugcon leaf lock, allocation-free. Per AGENTS.md
/// §0a this does **not** reach COM1, so nothing a test asserts on may
/// rely on this path. A NULL pointer or zero length is a silent no-op
/// (the print path must never panic recursively); non-UTF-8 payloads
/// print their valid UTF-8 prefix plus an omission note instead of
/// allocating a lossy conversion.
///
/// # Safety (caller contract, as declared in the linuxkpi crate)
/// When non-null with `len > 0`, `text[..len]` must be valid for the
/// duration of the call and is not retained.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_print(level: c_int, text: *const u8, len: usize) {
    if text.is_null() || len == 0 {
        return;
    }
    // SAFETY: forwarded from the caller contract above; the slice is
    // only read during this call.
    let bytes = unsafe { core::slice::from_raw_parts(text, len) };
    match core::str::from_utf8(bytes) {
        Ok(s) => {
            crate::dprint!("[kpi:{}:{}] {}", level, level_name(level), s);
        }
        Err(e) => {
            let valid = e.valid_up_to();
            // SAFETY: `valid_up_to` is a prefix boundary of `bytes`
            // on which UTF-8 decoding succeeded, so the fallback
            // "?" (unreachable in practice) keeps this total.
            let prefix = core::str::from_utf8(&bytes[..valid]).unwrap_or("?");
            crate::dprint!(
                "[kpi:{}:{}] {}<invalid-utf8 omitted>",
                level,
                level_name(level),
                prefix
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Spinlock hooks (declared in crates/linuxkpi/src/lib.rs)
// ---------------------------------------------------------------------------

/// `fn kpi_spin_lock(lock: *mut KpiSpinLock)` — irqsave-style acquire
/// over DragOS `SpinLock` semantics (AGENTS.md §2; the C header notes
/// plain `spin_lock` deliberately maps onto the same irqsave
/// primitive, as there is no bottom-half concept here). Interrupts
/// remain masked for the whole hold; `kpi_spin_unlock` restores the
/// pre-lock interrupt state.
///
/// # Safety (caller contract, as declared in the linuxkpi crate)
/// `lock` must be non-null, initialized (zero-initialized counts, so
/// `DEFINE_SPINLOCK` statics need no init call), and released with a
/// matching unlock on the same CPU/context. Must not sleep while held.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_spin_lock(lock: *mut KpiSpinLock) {
    require_spinlock(lock, "kpi_spin_lock");
    let slot = spin_slot_for(lock);
    spin_acquire(slot);
    spin_state(lock).store(1, Ordering::Release);
}

/// `fn kpi_spin_unlock(lock: *mut KpiSpinLock)` — release a
/// `kpi_spin_lock` acquisition, restoring the lock-time interrupt
/// state. See `kpi_spin_lock` for the contract.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_spin_unlock(lock: *mut KpiSpinLock) {
    require_spinlock(lock, "kpi_spin_unlock");
    let slot = spin_slot_for(lock);
    spin_release_slot(slot, "kpi_spin_unlock");
    spin_state(lock).store(0, Ordering::Release);
}

/// `fn kpi_spin_lock_irqsave(lock: *mut KpiSpinLock) -> usize` —
/// acquire and return the saved interrupt state (1 = interrupts were
/// enabled, 0 = already masked) for `kpi_spin_unlock_irqrestore`.
/// The flags word is opaque to callers and must be passed back
/// unchanged, on the same CPU/context.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_spin_lock_irqsave(lock: *mut KpiSpinLock) -> usize {
    require_spinlock(lock, "kpi_spin_lock_irqsave");
    let slot = spin_slot_for(lock);
    let was_enabled = spin_acquire(slot);
    spin_state(lock).store(1, Ordering::Release);
    was_enabled as usize
}

/// `fn kpi_spin_unlock_irqrestore(lock: *mut KpiSpinLock, flags: usize)`
/// — release an irqsave acquisition and restore interrupts iff
/// `flags` bit 0 is set (flags 0 explicitly re-masks). Pair only with
/// `kpi_spin_lock_irqsave`; plain lock/unlock pairing is handled by
/// `kpi_spin_unlock` and mixing the two pairings is a caller bug
/// (it happens to work here because both record the same slot state,
/// but that is not a contract).
#[unsafe(no_mangle)]
pub extern "C" fn kpi_spin_unlock_irqrestore(lock: *mut KpiSpinLock, flags: usize) {
    require_spinlock(lock, "kpi_spin_unlock_irqrestore");
    let slot = spin_slot_for(lock);
    if !slot.inner.is_locked() {
        panic!("linuxkpi: kpi_spin_unlock_irqrestore on unlocked spinlock (double unlock?)");
    }
    // SAFETY: same single-holder contract as `spin_release_slot`; the
    // passed `flags` (not the slot copy) is authoritative for the
    // interrupt restore, per the Linux irqsave contract.
    unsafe { slot.inner.force_unlock() };
    spin_state(lock).store(0, Ordering::Release);
    if flags & 1 != 0 {
        enable_interrupts();
    } else {
        disable_interrupts();
    }
}

/// `fn kpi_spin_trylock(lock: *mut KpiSpinLock) -> c_int` — 1 if
/// acquired (interrupts masked, like `kpi_spin_lock`), 0 if contended
/// (interrupt state unchanged). Never spins.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_spin_trylock(lock: *mut KpiSpinLock) -> c_int {
    require_spinlock(lock, "kpi_spin_trylock");
    let slot = spin_slot_for(lock);
    if spin_try_acquire(slot) {
        spin_state(lock).store(1, Ordering::Release);
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Mutex hooks (declared in crates/linuxkpi/src/lib.rs) — M0 spinning
// placeholder; see module docs and README.md before relying on this.
// ---------------------------------------------------------------------------

/// `fn kpi_mutex_init(mutex: *mut KpiMutex)` — claim the mutex's side
/// slot and mark it free. The caller must have exclusive access and
/// the mutex must not currently be held.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mutex_init(mutex: *mut KpiMutex) {
    require_mutex(mutex, "kpi_mutex_init");
    let slot = mutex_slot_for(mutex);
    if slot.inner.is_locked() {
        panic!("linuxkpi: kpi_mutex_init on a held mutex at {mutex:p}");
    }
    slot.saved_if_enabled.store(false, Ordering::Release);
    mutex_locked(mutex).store(0, Ordering::Release);
}

/// `fn kpi_mutex_lock(mutex: *mut KpiMutex)` — acquire with mutual
/// exclusion by preemptible busy-retry (module docs explain why this
/// is not yet a sleeping mutex: TODO park on a wait queue).
///
/// Contract (stricter than the happy path suggests): sleepable
/// context only — never in IRQ context and never while holding any
/// spinlock, `FRAME_ALLOCATOR`, or `process.lock()` (AGENTS.md §1
/// corollary). Entering with interrupts masked prints a warning
/// because that is exactly the sleep-in-atomic shape; it proceeds
/// (spinning) rather than panicking so early-boot probe paths with
/// IF=0 still make progress on a cross-CPU holder.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mutex_lock(mutex: *mut KpiMutex) {
    require_mutex(mutex, "kpi_mutex_lock");
    let slot = mutex_slot_for(mutex);
    let was_enabled = interrupts_enabled();
    if !was_enabled {
        crate::dprintln!(
            "[kpi] WARNING: kpi_mutex_lock at {mutex:p} entered with interrupts masked \
             (sleep-in-atomic shape; see linuxkpi hooks README)"
        );
    }
    loop {
        // `try_lock` restores the entry IF on failure, so between
        // attempts the timer can preempt this CPU and run a same-CPU
        // holder to completion — the busy loop cannot livelock the
        // way a masked-critical-section spin would.
        if let Some(guard) = slot.inner.try_lock() {
            slot.saved_if_enabled.store(was_enabled, Ordering::Release);
            // Guard intentionally leaked across the C ABI (see
            // `spin_acquire`); release is `force_unlock` at unlock.
            core::mem::forget(guard);
            if was_enabled {
                // Hold the mutex under the caller's original
                // interrupt state, like a Linux sleeping lock —
                // NOT masked for the whole hold.
                enable_interrupts();
            }
            mutex_locked(mutex).store(1, Ordering::Release);
            return;
        }
        core::hint::spin_loop();
    }
}

/// `fn kpi_mutex_unlock(mutex: *mut KpiMutex)` — release; restores
/// the interrupt state captured at lock time. The caller must
/// currently hold the mutex (same holder context; CPU affinity of
/// the holder is otherwise not tracked at M0).
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mutex_unlock(mutex: *mut KpiMutex) {
    require_mutex(mutex, "kpi_mutex_unlock");
    let slot = mutex_slot_for(mutex);
    if !slot.inner.is_locked() {
        panic!("linuxkpi: kpi_mutex_unlock on unlocked mutex (double unlock?)");
    }
    let was_enabled = slot.saved_if_enabled.load(Ordering::Acquire);
    disable_interrupts();
    // SAFETY: same single-holder contract as `spin_release_slot`;
    // interrupts are masked across the release so no IRQ-time user
    // of this mutex on this CPU can interleave with the unlock.
    unsafe { slot.inner.force_unlock() };
    mutex_locked(mutex).store(0, Ordering::Release);
    if was_enabled {
        enable_interrupts();
    }
}

/// `fn kpi_mutex_trylock(mutex: *mut KpiMutex) -> c_int` — 1 if
/// acquired (caller's interrupt state restored for the hold, as in
/// `kpi_mutex_lock`), 0 immediately if contended. Never parks and
/// never spins beyond the single attempt inside `try_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mutex_trylock(mutex: *mut KpiMutex) -> c_int {
    require_mutex(mutex, "kpi_mutex_trylock");
    let slot = mutex_slot_for(mutex);
    let was_enabled = interrupts_enabled();
    match slot.inner.try_lock() {
        Some(guard) => {
            slot.saved_if_enabled.store(was_enabled, Ordering::Release);
            core::mem::forget(guard);
            if was_enabled {
                enable_interrupts();
            }
            mutex_locked(mutex).store(1, Ordering::Release);
            1
        }
        None => 0,
    }
}

// ---------------------------------------------------------------------------
// Delays (declared in crates/linuxkpi/src/lib.rs)
// ---------------------------------------------------------------------------

/// `fn kpi_udelay(us: u32)` — busy-wait.
///
/// Calibration limits (read before trusting timings): there is still
/// no exported TSC frequency — vDSO calibration in `vdso.rs` is
/// private and `calibrate_lapic` is the fixed stub AGENTS.md §7 warns
/// about, so this deliberately does **not** use either. Instead it
/// uses the same uncalibrated spin basis as the existing kernel helper
/// `crate::time::busy_wait_ms` (5000 `spin_loop` iterations per
/// millisecond = 5 per microsecond), which keeps `kpi_udelay` and
/// `kpi_mdelay` mutually consistent but only order-of-magnitude
/// accurate: actual duration varies with CPU frequency, QEMU host
/// speed, and whether the vCPU is throttled. Sub-microsecond calls
/// may return almost immediately. TODO(linuxkpi): calibrate from the
/// TSC once `vdso.rs` exposes its measured frequency (parent-owned
/// file), then implement both delays as TSC-deadline loops. Safe to
/// call with interrupts masked (pure spin, no tick dependence).
#[unsafe(no_mangle)]
pub extern "C" fn kpi_udelay(us: u32) {
    let iterations = (us as u64) * 5;
    for _ in 0..iterations {
        core::hint::spin_loop();
    }
}

/// `fn kpi_mdelay(ms: u32)` — busy-wait via the existing kernel helper
/// `crate::time::busy_wait_ms`. Same calibration limits as
/// `kpi_udelay` (module TODO applies to both). Note this never parks,
/// even for large `ms` — Linux `mdelay` is likewise a busy wait, but
/// callers needing millisecond sleeps should prefer task parking
/// (`PendingBlock::Sleep`) in kernel code; driver probe paths are the
/// intended users here.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mdelay(ms: u32) {
    crate::time::busy_wait_ms(ms);
}

// ---------------------------------------------------------------------------
// BUG_ON / WARN_ON backends (declared in include/linux/kernel.h for C
// callers; the Rust crate's own `bug_on!`/`warn_on!` macros are
// self-contained — see README.md mapping notes).
// ---------------------------------------------------------------------------

/// Convert a NUL-terminated C string to `&str`, `"?"` when null or
/// non-UTF-8. SAFETY (at the `from_ptr` call): the kernel.h contract
/// passes string literals (`__FILE__`, stringified condition), which
/// are valid for the call duration; the null fallback keeps this
/// total even for a misbehaving caller.
fn cstr_or_unknown(ptr: *const c_char) -> &'static str {
    if ptr.is_null() {
        return "?";
    }
    // SAFETY: per the helper contract above.
    let s = unsafe { CStr::from_ptr(ptr) };
    s.to_str().unwrap_or("?")
}

/// `void kpi_bug_on(int condition, const char *file, int line, const char *expr)`
/// — if `condition` is non-zero, panic (kernel profiles abort) with
/// the caller-supplied file/line/expression; otherwise return. The C
/// `BUG_ON` macro calls this unconditionally with `!!(condition)`, so
/// the check lives here. Must not return when the condition holds.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_bug_on(
    condition: c_int,
    file: *const c_char,
    line: c_int,
    expr: *const c_char,
) {
    if condition != 0 {
        panic!(
            "BUG_ON({}) at {}:{}",
            cstr_or_unknown(expr),
            cstr_or_unknown(file),
            line
        );
    }
}

/// `int kpi_warn_on(int condition, const char *file, int line, const char *expr)`
/// — if `condition` is non-zero, log a `[kpi] WARN_ON(...)` line via
/// the debugcon path; return `condition` unchanged in all cases so
/// `WARN_ON` is usable as a value (kernel.h contract).
#[unsafe(no_mangle)]
pub extern "C" fn kpi_warn_on(
    condition: c_int,
    file: *const c_char,
    line: c_int,
    expr: *const c_char,
) -> c_int {
    if condition != 0 {
        crate::dprintln!(
            "[kpi] WARN_ON({}) at {}:{}",
            cstr_or_unknown(expr),
            cstr_or_unknown(file),
            line
        );
    }
    condition
}

// ---------------------------------------------------------------------------
// C-name wrappers for include/linux/spinlock.h and mutex.h.
//
// The headers declare the Linux-spelling entry points drivers link
// against; the linuxkpi crate declares only the kpi_* hooks. These
// one-line wrappers close that gap without duplicating behaviour.
// Signatures match the headers (`unsigned long` == `usize` on this
// target, as in the crate's own declarations).
// ---------------------------------------------------------------------------

/// `void spin_lock_init(spinlock_t *lock)` (spinlock.h). There is no
/// `kpi_spin_init` hook in the crate; initialization is just a side
/// slot claim + free-state assert, and zero-initialized locks work
/// without this call.
#[unsafe(no_mangle)]
pub extern "C" fn spin_lock_init(lock: *mut KpiSpinLock) {
    require_spinlock(lock, "spin_lock_init");
    let slot = spin_slot_for(lock);
    if slot.inner.is_locked() {
        panic!("linuxkpi: spin_lock_init on a held lock at {lock:p}");
    }
    slot.saved_if_enabled.store(false, Ordering::Release);
    spin_state(lock).store(0, Ordering::Release);
}

/// `void spin_lock(spinlock_t *lock)` — see `kpi_spin_lock`.
#[unsafe(no_mangle)]
pub extern "C" fn spin_lock(lock: *mut KpiSpinLock) {
    kpi_spin_lock(lock);
}

/// `void spin_unlock(spinlock_t *lock)` — see `kpi_spin_unlock`.
#[unsafe(no_mangle)]
pub extern "C" fn spin_unlock(lock: *mut KpiSpinLock) {
    kpi_spin_unlock(lock);
}

/// `int spin_trylock(spinlock_t *lock)` — see `kpi_spin_trylock`.
#[unsafe(no_mangle)]
pub extern "C" fn spin_trylock(lock: *mut KpiSpinLock) -> c_int {
    kpi_spin_trylock(lock)
}

/// `unsigned long spin_lock_irqsave(spinlock_t *lock)` — see
/// `kpi_spin_lock_irqsave`.
#[unsafe(no_mangle)]
pub extern "C" fn spin_lock_irqsave(lock: *mut KpiSpinLock) -> usize {
    kpi_spin_lock_irqsave(lock)
}

/// `void spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags)`
/// — see `kpi_spin_unlock_irqrestore`.
#[unsafe(no_mangle)]
pub extern "C" fn spin_unlock_irqrestore(lock: *mut KpiSpinLock, flags: usize) {
    kpi_spin_unlock_irqrestore(lock, flags);
}

/// `void mutex_init(struct mutex *lock)` — see `kpi_mutex_init`.
#[unsafe(no_mangle)]
pub extern "C" fn mutex_init(mutex: *mut KpiMutex) {
    kpi_mutex_init(mutex);
}

/// `void mutex_lock(struct mutex *lock)` — see `kpi_mutex_lock`
/// (M0 spinning placeholder caveats apply).
#[unsafe(no_mangle)]
pub extern "C" fn mutex_lock(mutex: *mut KpiMutex) {
    kpi_mutex_lock(mutex);
}

/// `void mutex_unlock(struct mutex *lock)` — see `kpi_mutex_unlock`.
#[unsafe(no_mangle)]
pub extern "C" fn mutex_unlock(mutex: *mut KpiMutex) {
    kpi_mutex_unlock(mutex);
}

/// `int mutex_trylock(struct mutex *lock)` — see `kpi_mutex_trylock`.
#[unsafe(no_mangle)]
pub extern "C" fn mutex_trylock(mutex: *mut KpiMutex) -> c_int {
    kpi_mutex_trylock(mutex)
}

// ---------------------------------------------------------------------------
// printk C backend (include/linux/kernel.h: `int printk(const char *fmt,
// ...)`). Appended after the sections above; no existing hook above is
// changed — this section funnels into the same `kpi_print` sink, exactly
// once per non-empty formatted message.
//
// Contract (precise; see also PRINTK_PCI.md in this directory):
//
// - Supported conversions, consuming one vararg each: `%d`/`%i` (`int`,
//   signed decimal), `%u` (`unsigned int`, decimal), `%ld`/`%li`
//   (`long`, signed decimal; LP64 here, read as `i64`), `%lu`
//   (`unsigned long`, read as `u64`), `%x`/`%X` (`unsigned int`, hex
//   without `0x`, lower/upper case), `%lx` (`unsigned long`, hex, lower
//   case; `%lX` is also accepted — a superset of the required list),
//   `%s` (`const char *`), `%c` (`int`, truncated to its low byte), `%p`
//   (any pointer, hex without `0x`), and `%%` (a literal `%`, no arg).
// - `%s` with a NULL pointer prints `(null)`, and `%p` with a NULL
//   pointer prints `(null)` too. Neither DragOS header states this; the
//   choice follows the upstream Linux kernel `vsnprintf` convention, so
//   a driver ported from Linux sees identical output for these cases.
// - A leading `<n>` log-level prefix (`KERN_*` in kernel.h, `n` in
//   `0`..=`7`) is consumed as the level passed to `kpi_print` and is not
//   part of the output text (nor of the returned length). Without a
//   valid prefix the level defaults to `6` (INFO, matching the linuxkpi
//   crate's `LOG_INFO`/`printk!`). An invalid prefix (`<8>`, `<x>`, ...)
//   is ordinary literal text at the default level. Only a prefix at
//   byte 0 of the format string is recognised.
// - Unknown conversions are emitted literally and consume no vararg:
//   `%` followed by the next character is copied verbatim (e.g. `%5d`
//   prints `%5d` and consumes nothing; `%f`, `%n`, `%lld`, `%zu` and
//   width/precision forms likewise print literally — `%n` in particular
//   is never honoured, so there is no write-through-format-string path).
//   A lone trailing `%` (format ends right after it) prints `%`.
// - Formatting is into a fixed 1024-byte stack buffer: this section
//   never allocates, never locks (the only lock taken is the pre-existing
//   debugcon leaf lock inside `kpi_print`'s `dprint!`), and is therefore
//   reentrant per call (each call owns its buffer; nested output can
//   still interleave at the debugcon per `kpi_print`'s docs). At most
//   1023 bytes are stored (one byte reserved for the terminating NUL);
//   surplus output is counted but not stored. 1 KiB of stack is
//   acceptable against the 16 KiB per-CPU syscall stack (AGENTS.md
//   §16.8) — a driver calling printk from a deeper kernel stack must
//   still budget for it.
// - Return value: the would-be length of the formatted output in bytes
//   (excluding the terminating NUL and excluding a consumed `<n>`
//   prefix), i.e. what `strlen` of the untruncated output would be,
//   clamped to `c_int::MAX`. Bytes past the buffer are counted, not
//   stored, so a truncated message still returns its full length.
// - NULL `fmt`: emits nothing and returns 0. (Upstream Linux would BUG;
//   the print path must never panic recursively — same policy as
//   `kpi_print`'s NULL handling above — so this backend deliberately
//   diverges into a harmless no-op instead.)
// - Output goes through `kpi_print`, hence to `crate::dprint!`
//   (debugcon 0x402), NOT COM1 (AGENTS.md §0a): nothing a test asserts
//   on may rely on reaching serial via printk. No newline is added;
//   drivers include `\n` in the format or `%s` argument, as Linux
//   drivers do, and bytes are forwarded verbatim (embedded NULs from
//   `%c` count in the length; `kpi_print` handles non-UTF-8 payloads).
// ---------------------------------------------------------------------------

/// Capacity of the printk staging buffer, including the reserved
/// terminating NUL (so at most `PRINTK_BUF_CAP - 1` content bytes).
const PRINTK_BUF_CAP: usize = 1024;

/// Default level when the format carries no valid `<n>` prefix:
/// `LOG_INFO` in the linuxkpi crate.
const PRINTK_DEFAULT_LEVEL: c_int = 6;

/// Fixed-size, allocation-free output accumulator for `printk`.
/// `stored` counts bytes actually written (bounded by the buffer);
/// `would_be` counts every byte the untruncated output would have had.
struct PrintkOut {
    buf: [u8; PRINTK_BUF_CAP],
    stored: usize,
    would_be: usize,
}

impl PrintkOut {
    fn new() -> Self {
        Self {
            buf: [0; PRINTK_BUF_CAP],
            stored: 0,
            would_be: 0,
        }
    }

    fn push_byte(&mut self, byte: u8) {
        self.would_be = self.would_be.saturating_add(1);
        if self.stored + 1 < PRINTK_BUF_CAP {
            self.buf[self.stored] = byte;
            self.stored += 1;
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push_byte(byte);
        }
    }

    /// Unsigned decimal for a 64-bit value (20 digits max).
    fn push_u64_dec(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut n = digits.len();
        loop {
            n -= 1;
            digits[n] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push_bytes(&digits[n..]);
    }

    /// Signed decimal; `unsigned_abs` keeps `i64::MIN` total.
    fn push_i64_dec(&mut self, value: i64) {
        if value < 0 {
            self.push_byte(b'-');
        }
        self.push_u64_dec(value.unsigned_abs());
    }

    /// Hex without `0x` and without leading zeros (`0` prints as `0`),
    /// 16 digits max; lower case unless `upper`.
    fn push_hex(&mut self, mut value: u64, upper: bool) {
        let mut digits = [0u8; 16];
        let mut n = digits.len();
        loop {
            n -= 1;
            let nibble = (value & 0xf) as u8;
            digits[n] = match nibble {
                0..=9 => b'0' + nibble,
                _ if upper => b'A' + (nibble - 10),
                _ => b'a' + (nibble - 10),
            };
            value >>= 4;
            if value == 0 {
                break;
            }
        }
        self.push_bytes(&digits[n..]);
    }

    /// NUL-terminate, forward the stored bytes in ONE `kpi_print` call
    /// (the same sink every other KPI print uses), and return the
    /// would-be length clamped to `c_int::MAX`. An empty message makes
    /// no `kpi_print` call at all (`kpi_print` would no-op anyway).
    fn finish(mut self, level: c_int) -> c_int {
        self.buf[self.stored] = 0;
        if self.stored > 0 {
            kpi_print(level, self.buf.as_ptr(), self.stored);
        }
        self.would_be.min(c_int::MAX as usize) as c_int
    }
}

/// `int printk(const char *fmt, ...)` (kernel.h) — see the section
/// contract above for the exact conversion set, level-prefix handling,
/// truncation, and return semantics. Requires the crate-level
/// `#![feature(c_variadic)]` gate (parent-owned `lib.rs` change; see
/// PRINTK_PCI.md) — this definition does not compile without it on
/// toolchains where the feature is still unstable. Argument reads use
/// `VaList::next_arg` (the current-nightly spelling; `c_variadic` is
/// stable there, so the gate is a harmless warning).
///
/// # Safety (caller contract, as in C)
/// `fmt` must be a valid NUL-terminated string for the call, and the
/// variadic arguments must match the conversions in `fmt` in count and
/// type (the usual C variadic contract). Each `VaList::next_arg` below
/// relies on that match; consuming more arguments than were passed, or
/// of the wrong type, is undefined behaviour on the caller's side and
/// cannot be detected here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn printk(fmt: *const c_char, mut ap: core::ffi::VaList) -> c_int {
    if fmt.is_null() {
        return 0;
    }
    // SAFETY: per the caller contract above, `fmt` addresses a valid
    // NUL-terminated string for the duration of the call. `to_bytes`
    // borrows it without the trailing NUL; we only read it here.
    let fmt_bytes = unsafe { CStr::from_ptr(fmt) }.to_bytes();

    // Consume a leading KERN_* level prefix, if one is present.
    let mut level = PRINTK_DEFAULT_LEVEL;
    let mut i = 0usize;
    if fmt_bytes.len() >= 3
        && fmt_bytes[0] == b'<'
        && fmt_bytes[2] == b'>'
        && (b'0'..=b'7').contains(&fmt_bytes[1])
    {
        level = (fmt_bytes[1] - b'0') as c_int;
        i = 3;
    }

    let mut out = PrintkOut::new();
    while i < fmt_bytes.len() {
        if fmt_bytes[i] != b'%' {
            out.push_byte(fmt_bytes[i]);
            i += 1;
            continue;
        }
        // `%` at the very end of the format: literal, no argument.
        let Some(&next) = fmt_bytes.get(i + 1) else {
            out.push_byte(b'%');
            break;
        };
        match next {
            b'%' => {
                out.push_byte(b'%');
                i += 2;
            }
            b'd' | b'i' => {
                // SAFETY: `%d`/`%i` promise an `int` vararg (C caller
                // contract); `next_arg` reads exactly that slot.
                let value: c_int = unsafe { ap.next_arg() };
                out.push_i64_dec(value as i64);
                i += 2;
            }
            b'u' => {
                // SAFETY: `%u` promises an `unsigned int` vararg.
                let value: u32 = unsafe { ap.next_arg() };
                out.push_u64_dec(value as u64);
                i += 2;
            }
            b'x' => {
                // SAFETY: `%x` promises an `unsigned int` vararg.
                let value: u32 = unsafe { ap.next_arg() };
                out.push_hex(value as u64, false);
                i += 2;
            }
            b'X' => {
                // SAFETY: `%X` promises an `unsigned int` vararg.
                let value: u32 = unsafe { ap.next_arg() };
                out.push_hex(value as u64, true);
                i += 2;
            }
            b'c' => {
                // SAFETY: `%c` promises an `int` vararg (default
                // argument promotions); only its low byte is emitted.
                let value: c_int = unsafe { ap.next_arg() };
                out.push_byte(value as u8);
                i += 2;
            }
            b's' => {
                // SAFETY: `%s` promises a `char *` vararg naming a
                // NUL-terminated string (or NULL, handled below).
                let ptr: *const c_char = unsafe { ap.next_arg() };
                if ptr.is_null() {
                    // Linux kernel convention for a NULL `%s`.
                    out.push_bytes(b"(null)");
                } else {
                    // SAFETY: per the caller contract, `ptr` is a
                    // valid NUL-terminated string for the call; its
                    // bytes are copied out before returning.
                    let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
                    out.push_bytes(bytes);
                }
                i += 2;
            }
            b'p' => {
                // SAFETY: `%p` promises an object-pointer vararg; any
                // pointer occupies the same SysV slot as `*const c_void`.
                let ptr: *const core::ffi::c_void = unsafe { ap.next_arg() };
                if ptr.is_null() {
                    // Linux kernel convention for a NULL `%p` (chosen
                    // here and documented; headers are silent).
                    out.push_bytes(b"(null)");
                } else {
                    out.push_hex(ptr as usize as u64, false);
                }
                i += 2;
            }
            b'l' => match fmt_bytes.get(i + 2).copied() {
                Some(b'd' | b'i') => {
                    // SAFETY: `%ld`/`%li` promise a `long` vararg,
                    // LP64 `i64` on this target.
                    let value: i64 = unsafe { ap.next_arg() };
                    out.push_i64_dec(value);
                    i += 3;
                }
                Some(b'u') => {
                    // SAFETY: `%lu` promises an `unsigned long` vararg,
                    // LP64 `u64` on this target.
                    let value: u64 = unsafe { ap.next_arg() };
                    out.push_u64_dec(value);
                    i += 3;
                }
                Some(b'x') => {
                    // SAFETY: `%lx` promises an `unsigned long` vararg,
                    // LP64 `u64` on this target.
                    let value: u64 = unsafe { ap.next_arg() };
                    out.push_hex(value, false);
                    i += 3;
                }
                Some(b'X') => {
                    // SAFETY: `%lX` promises an `unsigned long` vararg,
                    // LP64 `u64` on this target.
                    let value: u64 = unsafe { ap.next_arg() };
                    out.push_hex(value, true);
                    i += 3;
                }
                // `%l` not followed by a supported conversion (or at
                // end of string): unknown-conversion rule — emit
                // literally, consume no vararg; the following byte is
                // then processed as ordinary format text.
                _ => {
                    out.push_bytes(b"%l");
                    i += 2;
                }
            },
            // Unknown conversion: emit `%` + char literally, consume
            // no vararg (see the section contract).
            other => {
                out.push_byte(b'%');
                out.push_byte(other);
                i += 2;
            }
        }
    }
    out.finish(level)
}
