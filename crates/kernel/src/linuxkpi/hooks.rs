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
//! `SpinLock<T>` (`crate::sync::spinlock::SpinLock`) is far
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
//! - Cross-CPU lock/unlock pairing is not supported for the *spin*
//!   hooks: `saved_if_enabled` describes the locking CPU's interrupt
//!   state, so (as with Linux irqsave discipline in practice) unlock
//!   must happen on the same CPU/context that locked. The mutex hook
//!   has no saved interrupt state (it never masks), so its ownership
//!   word is CPU-agnostic. The `state`/`locked` word is mirrored
//!   (1 = held, 0 = free) purely as advisory debug state; drivers must
//!   not read or write it (per the headers).
//!
//! # Mutex semantics
//!
//! `kpi_mutex_lock` is a sleeping mutex: ownership is one atomic CAS on
//! the side slot, and a contender parks via
//! `PendingBlock::KpiMutex { addr }` on `MUTEX_WAIT_QUEUE`
//! (`tasks/wait.rs`; park arm in `smp.rs` registers the thread then
//! re-checks the owner word, so a release racing the park is not
//! lost). `kpi_mutex_unlock` releases the word and wakes every waiter
//! of that address; `kpi_mutex_trylock` never blocks. The holder takes
//! no kernel lock for the mutex itself, so driver code may acquire
//! ordinary kernel locks while holding it (AGENTS.md §1) -- but it
//! must still never be called while holding a spinlock/
//! `FRAME_ALLOCATOR`/`process.lock()` or in IRQ context (§1
//! corollary); a warning is printed when entry IF is masked and the
//! lock falls back to preemptible spinning (parking would enable
//! interrupts and break irqsave discipline, §2).

use core::ffi::{CStr, c_char, c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::sync::spinlock::SpinLock;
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

/// One side-table slot for a C `struct mutex`. Ownership is a plain
/// atomic flag (`owner`), not a kernel spinlock: a sleeping-mutex
/// holder runs arbitrary driver code and must stay free to take kernel
/// locks (AGENTS.md §1) without creating a lock-order edge against the
/// scheduler that the park arm could invert.
struct MutexSlot {
    key: AtomicUsize,
    /// Ownership truth: true while the mutex is held. Acquired by CAS,
    /// released with a Release store by the holder.
    owner: AtomicBool,
    /// Holder tid for same-thread reentry diagnostics (0 = unknown,
    /// e.g. early boot before any thread exists).
    holder_tid: AtomicU64,
}

impl MutexSlot {
    const fn new() -> Self {
        Self {
            key: AtomicUsize::new(0),
            owner: AtomicBool::new(false),
            holder_tid: AtomicU64::new(0),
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
    if slot.owner.load(Ordering::Acquire) {
        panic!("linuxkpi: kpi_mutex_init on a held mutex at {mutex:p}");
    }
    slot.holder_tid.store(0, Ordering::Relaxed);
    mutex_locked(mutex).store(0, Ordering::Release);
}

/// Acquire `slot`'s ownership word once, recording the holder and the
/// advisory mirror. Lock-free (one CAS); no interrupts masked.
fn mutex_try_acquire(slot: &MutexSlot, mutex: *mut KpiMutex) -> bool {
    if slot
        .owner
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    slot.holder_tid
        .store(crate::tasks::fault_tid(), Ordering::Relaxed);
    mutex_locked(mutex).store(1, Ordering::Release);
    true
}

/// Is the LinuxKPI mutex at `addr` free? One atomic load over the side
/// table for the smp park arm's register-then-recheck (no lock, so it is
/// safe under `SCHEDULER -> CPUS[k]`). A not-yet-claimed slot reads as
/// free: the waiter then resumes and its hook loop claims/retries.
pub(crate) fn kpi_mutex_owner_free(addr: u64) -> bool {
    for slot in &MUTEX_SLOTS {
        if slot.key.load(Ordering::Acquire) == addr as usize {
            return !slot.owner.load(Ordering::Acquire);
        }
    }
    true
}

/// `fn kpi_mutex_lock(mutex: *mut KpiMutex)` — acquire, parking the
/// thread on contention (sleeping-mutex semantics, Ferrite SleepMutex
/// shape). The park path is `PendingBlock::KpiMutex { addr }` on
/// MUTEX_WAIT_QUEUE: the smp park arm registers the thread and re-checks
/// the owner word, and `kpi_mutex_unlock` wakes every waiter of this
/// address, so a release racing the park is never lost.
///
/// Contract (unchanged from the placeholder): sleepable context only —
/// never in IRQ context and never while holding any spinlock,
/// `FRAME_ALLOCATOR`, or `process.lock()` (AGENTS.md §1 corollary).
/// Entering with interrupts masked prints a warning and falls back to
/// preemptible spinning (a park would `sti` and break the caller's
/// irqsave discipline, AGENTS.md §2) rather than panicking, so
/// early-boot probe paths with IF=0 still make progress.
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
    // Park only from process context with interrupts enabled: the park
    // path enables IF itself (`block_current_thread`'s `sti; int 0x81`),
    // so entering with IF=0 (spinlock held / IRQ context) must spin
    // instead. A failed try leaves IF untouched either way.
    let can_sleep = was_enabled && crate::tasks::current_thread().is_some();
    loop {
        if mutex_try_acquire(slot, mutex) {
            return;
        }
        // Same-thread reentry: Linux mutexes are non-recursive and would
        // self-deadlock; fail loudly (the SpinLock this replaced had a
        // same-CPU reentry panic, so this keeps that diagnostic).
        let me = crate::tasks::fault_tid();
        let holder = slot.holder_tid.load(Ordering::Relaxed);
        if me != 0 && holder == me {
            panic!(
                "linuxkpi: kpi_mutex_lock recursive acquisition at {mutex:p} (holder tid {me})"
            );
        }
        if can_sleep {
            crate::tasks::block_current_thread(crate::tasks::PendingBlock::KpiMutex {
                addr: mutex as u64,
            });
        } else {
            core::hint::spin_loop();
        }
    }
}

/// `fn kpi_mutex_unlock(mutex: *mut KpiMutex)` — release the ownership
/// word and wake every parked waiter of this address. The caller must
/// currently hold the mutex. Unlike the M0 placeholder this does not
/// touch the interrupt flag: a sleeping mutex is held with the caller's
/// interrupts exactly as Linux's `mutex_unlock` leaves them.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mutex_unlock(mutex: *mut KpiMutex) {
    require_mutex(mutex, "kpi_mutex_unlock");
    let slot = mutex_slot_for(mutex);
    if !slot.owner.load(Ordering::Acquire) {
        panic!("linuxkpi: kpi_mutex_unlock on unlocked mutex (double unlock?)");
    }
    mutex_locked(mutex).store(0, Ordering::Release);
    slot.holder_tid.store(0, Ordering::Relaxed);
    slot.owner.store(false, Ordering::Release);
    // Wake AFTER the release: a waiter that re-checks first takes the
    // mutex itself; one that re-parks is woken by a later unlock.
    crate::tasks::wake_kpi_mutex_waiters(mutex as u64);
}

/// `fn kpi_mutex_trylock(mutex: *mut KpiMutex) -> c_int` — 1 if
/// acquired, 0 immediately if contended. Never parks or spins.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mutex_trylock(mutex: *mut KpiMutex) -> c_int {
    require_mutex(mutex, "kpi_mutex_trylock");
    let slot = mutex_slot_for(mutex);
    if mutex_try_acquire(slot, mutex) { 1 } else { 0 }
}

// ---------------------------------------------------------------------------
// Delays (declared in crates/linuxkpi/src/lib.rs)
// ---------------------------------------------------------------------------

/// `fn kpi_udelay(us: u32)` — busy-wait for at least `us` microseconds.
///
/// TSC-deadline loop on `crate::prof::tsc_khz()`: the TSC frequency is
/// PIT-calibrated once (10 ms gate, cached) and is already available by
/// the time any driver runs, because `lapic_timer_start` reaches it via
/// `tsc_ticks_for_us` during boot (AGENTS.md §7's uncalibrated
/// `LAPIC_TICKS_PER_MS` stub is deliberately NOT used here). The
/// wrapping deadline arithmetic is correct across TSC wrap. Calibration
/// is lazily taken on first use if an early boot caller beats the timer
/// path; the PIT programming is context-free but must not run from IRQ
/// context (it would spin ~10 ms with port I/O) — no IRQ-context KPI
/// caller exists before the timer is up.
///
/// Safe to call with interrupts masked (pure spin, no tick dependence),
/// and it never parks.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_udelay(us: u32) {
    if us == 0 {
        return;
    }
    let khz = crate::prof::tsc_khz().max(1);
    let ticks = (us as u64).saturating_mul(khz) / 1000;
    let deadline = <crate::arch::Current as crate::arch::Arch>::cycles().wrapping_add(ticks);
    while (deadline.wrapping_sub(<crate::arch::Current as crate::arch::Arch>::cycles())) as i64 > 0 {
        core::hint::spin_loop();
    }
}

/// `fn kpi_mdelay(ms: u32)` — busy-wait for at least `ms` milliseconds,
/// chunked through `kpi_udelay` so each deadline stays a bounded tick
/// count (the same TSC basis; see `kpi_udelay`). Never parks, even for
/// large `ms` (Linux `mdelay` is likewise a busy wait); callers needing
/// millisecond sleeps should prefer task parking
/// (`PendingBlock::Sleep`) in kernel code.
#[unsafe(no_mangle)]
pub extern "C" fn kpi_mdelay(ms: u32) {
    let mut left = ms;
    while left > 0 {
        let chunk = left.min(1000);
        kpi_udelay(chunk.saturating_mul(1000));
        left -= chunk;
    }
}

/// `void udelay(unsigned int usecs)` (kernel.h) — C-name wrapper
/// over `kpi_udelay` (identical TSC basis and calibration limits; see
/// `kpi_udelay`). Safe with interrupts masked (pure spin).
#[unsafe(no_mangle)]
pub extern "C" fn udelay(us: u32) {
    kpi_udelay(us)
}

/// `void mdelay(unsigned int msec)` (kernel.h) — C-name wrapper over
/// `kpi_mdelay` (identical basis/limits; see `kpi_mdelay`). Busy-waits
/// even for large values, as Linux `mdelay` does; kernel code needing
/// sleeps should park (`PendingBlock::Sleep`) instead.
#[unsafe(no_mangle)]
pub extern "C" fn mdelay(ms: u32) {
    kpi_mdelay(ms)
}

/// `void msleep(unsigned int msecs)` (kernel.h) — sleep for at least
/// `msecs` milliseconds by parking on `PendingBlock::Sleep` in
/// one-tick slices (the same park `flush_work` uses), re-checking the
/// tick deadline after every wake. One jiffy is one tick (timer.rs
/// docs: nominal 1 ms), so the deadline is `TICKS + msecs`.
///
/// Context policy (documented divergence): Linux `msleep` requires
/// sleepable context and BUGs elsewhere. Here, when interrupts are
/// masked or no current thread exists (early boot/IRQ), it prints a
/// warning and busy-waits via `kpi_mdelay` instead of panicking, so
/// probe paths that run pre-scheduler still make progress instead of
/// dying. Sleepable callers get a real park (no CPU burn).
#[unsafe(no_mangle)]
pub extern "C" fn msleep(ms: u32) {
    if ms == 0 {
        return;
    }
    if !interrupts_enabled() || crate::tasks::current_thread().is_none() {
        crate::dprintln!(
            "[kpi] WARNING: msleep({ms}) in atomic/no-thread context; \
             busy-waiting (see linuxkpi hooks.rs)"
        );
        kpi_mdelay(ms);
        return;
    }
    let deadline = (crate::time::TICKS.load(Ordering::Relaxed) as u64).saturating_add(ms as u64);
    while (crate::time::TICKS.load(Ordering::Relaxed) as u64) < deadline {
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep { deadline });
    }
}

/// `void usleep_range(unsigned long min, unsigned long max)`
/// (kernel.h) — busy-wait at least `min_us` microseconds, chunked
/// through `kpi_udelay`.
///
/// Documented divergence: Linux may sleep for large ranges; this always
/// busy-waits, which is legal in atomic context and never sleeps less
/// than `min`. `max` is accepted for source compatibility and ignored
/// (waiting the minimum is within the Linux contract's allowed range).
/// Callers that want to yield should use `msleep` instead.
#[unsafe(no_mangle)]
pub extern "C" fn usleep_range(min_us: u64, _max_us: u64) {
    let mut left = min_us;
    while left > 0 {
        let chunk = left.min(u32::MAX as u64) as u32;
        kpi_udelay(chunk);
        left -= chunk as u64;
    }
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
    fn push_hex(&mut self, mut value: u64, upper: bool) {        let mut digits = [0u8; 16];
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

    /// Two-digit lower-case hex byte (`0a` style), for memory dumps.
    fn push_hex_byte(&mut self, byte: u8) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        self.push_byte(HEX[(byte >> 4) as usize]);
        self.push_byte(HEX[(byte & 0xf) as usize]);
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
/// truncation, and return semantics. This is a true C variadic
/// (`mut ap: ...`), NOT a plain `VaList` parameter: a C caller passes
/// varargs in registers/on the stack per the SysV variadic ABI, so a
/// plain-`VaList` signature would read garbage and SIGSEGV (the F2
/// bug; oracle `virtio_net.c` calls `printk`×4). Argument reads use
/// `VaList::next_arg` on the variadic `ap`. Output forwards once via
/// `kpi_print` to debugcon (section contract above; AGENTS.md §0a —
/// not COM1). The crate-level `#![feature(c_variadic)]` gate in
/// `lib.rs` is now warning-only on toolchains where the feature is
/// stable; dropping it is a parent-owned follow-up (not this change).
///
/// # Safety (caller contract, as in C)
/// `fmt` must be a valid NUL-terminated string for the call, and the
/// variadic arguments must match the conversions in `fmt` in count and
/// type (the usual C variadic contract). Each `VaList::next_arg` below
/// relies on that match; consuming more arguments than were passed, or
/// of the wrong type, is undefined behaviour on the caller's side and
/// cannot be detected here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn printk(fmt: *const c_char, mut ap: ...) -> c_int {
    let mut out = PrintkOut::new();
    // SAFETY: per the caller contract above.
    let level = unsafe { format_args_into(&mut out, fmt, &mut ap) };
    out.finish(level)
}

/// Shared formatting core of `printk` and the `dev_*` wrappers below:
/// consume an optional leading `<n>` level prefix and expand `fmt` with
/// `ap` into `out`. Returns the level (default when no prefix).
///
/// # Safety
/// `fmt` must be NULL or a valid NUL-terminated string for the call, and
/// the variadic arguments must match its conversions in count and type.
unsafe fn format_args_into(
    out: &mut PrintkOut,
    fmt: *const c_char,
    ap: &mut core::ffi::VaList<'_>,
) -> c_int {
    if fmt.is_null() {
        return PRINTK_DEFAULT_LEVEL;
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
                if fmt_bytes.get(i + 2).copied() == Some(b'a') {
                    // Linux `%pa`: print the dereferenced `resource_size_t`/`phys_addr_t`.
                    if ptr.is_null() {
                        out.push_bytes(b"(null)");
                    } else {
                        // SAFETY: caller contract for `%pa` guarantees a valid `*const u64`.
                        let addr = unsafe { *(ptr as *const u64) };
                        out.push_bytes(b"0x");
                        out.push_hex(addr, false);
                    }
                    i += 3;
                } else {
                    if ptr.is_null() {
                        // Linux kernel convention for a NULL `%p` (chosen
                        // here and documented; headers are silent).
                        out.push_bytes(b"(null)");
                    } else {
                        out.push_hex(ptr as usize as u64, false);
                    }
                    i += 2;
                }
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
                Some(b'l') => match fmt_bytes.get(i + 3).copied() {
                    Some(b'd' | b'i') => {
                        // SAFETY: `%lld`/`%lli` promise a `long long` (`i64`).
                        let value: i64 = unsafe { ap.next_arg() };
                        out.push_i64_dec(value);
                        i += 4;
                    }
                    Some(b'u') => {
                        // SAFETY: `%llu` promises an `unsigned long long` (`u64`).
                        let value: u64 = unsafe { ap.next_arg() };
                        out.push_u64_dec(value);
                        i += 4;
                    }
                    Some(b'x') => {
                        // SAFETY: `%llx` promises an `unsigned long long` (`u64`).
                        let value: u64 = unsafe { ap.next_arg() };
                        out.push_hex(value, false);
                        i += 4;
                    }
                    Some(b'X') => {
                        // SAFETY: `%llX` promises an `unsigned long long` (`u64`).
                        let value: u64 = unsafe { ap.next_arg() };
                        out.push_hex(value, true);
                        i += 4;
                    }
                    _ => {
                        out.push_bytes(b"%ll");
                        i += 3;
                    }
                },
                // `%l` not followed by a supported conversion (or at
                // end of string): unknown-conversion rule — emit
                // literally, consume no vararg; the following byte is
                // then processed as ordinary format text.
                _ => {
                    out.push_bytes(b"%l");
                    i += 2;
                }
            },
            b'z' => match fmt_bytes.get(i + 2).copied() {
                Some(b'd' | b'i') => {
                    // SAFETY: `%zd`/`%zi` promise a `ssize_t` (`i64` on LP64).
                    let value: i64 = unsafe { ap.next_arg() };
                    out.push_i64_dec(value);
                    i += 3;
                }
                Some(b'u') => {
                    // SAFETY: `%zu` promises a `size_t` (`u64` on LP64).
                    let value: u64 = unsafe { ap.next_arg() };
                    out.push_u64_dec(value);
                    i += 3;
                }
                Some(b'x') => {
                    // SAFETY: `%zx` promises a `size_t` (`u64` on LP64).
                    let value: u64 = unsafe { ap.next_arg() };
                    out.push_hex(value, false);
                    i += 3;
                }
                Some(b'X') => {
                    // SAFETY: `%zX` promises a `size_t` (`u64` on LP64).
                    let value: u64 = unsafe { ap.next_arg() };
                    out.push_hex(value, true);
                    i += 3;
                }
                _ => {
                    out.push_bytes(b"%z");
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
    level
}

// ---------------------------------------------------------------------------
// Driver-facing kernel helpers the C e1000 links (device.h print wrappers,
// string.h, reboot.h, and the scheduler/timestamp odds and ends).
// ---------------------------------------------------------------------------

/// `LOG_ERR` / `LOG_WARNING` / `LOG_INFO` levels for the `dev_*` wrappers
/// (the linuxkpi crate's KERN_* values; printk's default is INFO).
const DEV_LOG_ERR: c_int = 3;
const DEV_LOG_WARNING: c_int = 4;
const DEV_LOG_INFO: c_int = 6;

/// `[<device name>] ` prefix, as Linux's `dev_printk` emits it.
fn push_device_prefix(out: &mut PrintkOut, dev: *const super::pci::Device) {
    out.push_byte(b'[');
    let name = if dev.is_null() {
        core::ptr::null()
    } else {
        // SAFETY: live device per the caller contract; scalar field read.
        unsafe { core::ptr::addr_of!((*dev).init_name).read() }
    };
    if name.is_null() {
        out.push_bytes(b"(null)");
    } else {
        // SAFETY: init_name is NULL or a NUL-terminated 'static string
        // (linuxkpi/pci.rs leaks it once per probed function).
        out.push_bytes(unsafe { CStr::from_ptr(name) }.to_bytes());
    }
    out.push_bytes(b"] ");
}

/// `int dev_err(const struct device *dev, const char *fmt, ...)`
/// (device.h) - error message prefixed with the device name, at
/// LOG_ERR. Same conversion set as `printk` (see the section contract).
///
/// # Safety (caller contract, as in C)
/// `fmt` must be a valid NUL-terminated string and the varargs must match
/// its conversions in count and type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dev_err(
    dev: *const super::pci::Device,
    fmt: *const c_char,
    mut ap: ...
) -> c_int {
    let mut out = PrintkOut::new();
    push_device_prefix(&mut out, dev);
    // SAFETY: forwarded from the caller contract above.
    unsafe { format_args_into(&mut out, fmt, &mut ap) };
    out.finish(DEV_LOG_ERR)
}

/// `int dev_warn(const struct device *dev, const char *fmt, ...)`
/// (device.h) - warning message, LOG_WARNING. See [`dev_err`].
///
/// # Safety (caller contract, as in C)
/// As [`dev_err`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dev_warn(
    dev: *const super::pci::Device,
    fmt: *const c_char,
    mut ap: ...
) -> c_int {
    let mut out = PrintkOut::new();
    push_device_prefix(&mut out, dev);
    // SAFETY: forwarded from the caller contract above.
    unsafe { format_args_into(&mut out, fmt, &mut ap) };
    out.finish(DEV_LOG_WARNING)
}

/// `int dev_info(const struct device *dev, const char *fmt, ...)`
/// (device.h) - informational message, LOG_INFO. See [`dev_err`].
///
/// # Safety (caller contract, as in C)
/// As [`dev_err`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dev_info(
    dev: *const super::pci::Device,
    fmt: *const c_char,
    mut ap: ...
) -> c_int {
    let mut out = PrintkOut::new();
    push_device_prefix(&mut out, dev);
    // SAFETY: forwarded from the caller contract above.
    unsafe { format_args_into(&mut out, fmt, &mut ap) };
    out.finish(DEV_LOG_INFO)
}

/// `enum system_states system_state` (reboot.h): the kernel is up and
/// running. C sees a 4-byte enum; `SYSTEM_RUNNING` is 1 in the adapter's
/// enum order (BOOTING, RUNNING, HALT, POWER_OFF, RESTART, SUSPEND).
#[unsafe(no_mangle)]
pub static mut system_state: u32 = 1;

/// `char *strcpy(char *dest, const char *src)` (string.h) - copy `src`
/// including its NUL. Returns `dest`. NULL arguments return `dest`
/// unchanged instead of faulting.
///
/// Compare two NUL-terminated C strings (`include/linux/string.h`).
///
/// # Safety (caller contract, per the header)
/// `s1` and `s2` are valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub extern "C" fn strcmp(s1: *const c_char, s2: *const c_char) -> c_int {
    if s1 == s2 {
        return 0;
    }
    if s1.is_null() {
        return -1;
    }
    if s2.is_null() {
        return 1;
    }
    let mut i = 0usize;
    loop {
        // SAFETY: caller guarantees `s1` and `s2` are valid NUL-terminated strings.
        let a = unsafe { *s1.add(i) } as u8;
        let b = unsafe { *s2.add(i) } as u8;
        if a != b || a == 0 {
            return (a as c_int) - (b as c_int);
        }
        i += 1;
    }
}

/// # Safety (caller contract, per the header)
/// `dest` is writable for `strlen(src) + 1` bytes and the two regions do
/// not overlap.
#[unsafe(no_mangle)]
pub extern "C" fn strcpy(dest: *mut c_char, src: *const c_char) -> *mut c_char {
    if dest.is_null() || src.is_null() {
        return dest;
    }
    let mut i = 0usize;
    loop {
        // SAFETY: per the caller contract, `src` is NUL-terminated and
        // `dest` has room for the whole string; index `i` stays within
        // both until the NUL.
        let byte = unsafe { src.add(i).read() };
        unsafe { dest.add(i).write(byte) };
        if byte == 0 {
            return dest;
        }
        i += 1;
    }
}

/// `long strscpy(char *dest, const char *src, size_t count)` (string.h) -
/// copy `src` into `dest` (size `count`), always NUL-terminating when
/// `count > 0`. Returns the copied length (excluding NUL) or `-E2BIG`
/// when truncated (Linux's contract). `-E2BIG` also for NULL pointers or
/// `count == 0`.
///
/// # Safety (caller contract, per the header)
/// `dest` is writable for `count` bytes; `src` is NUL-terminated or at
/// least `count` bytes readable.
#[unsafe(no_mangle)]
pub extern "C" fn strscpy(dest: *mut c_char, src: *const c_char, count: usize) -> isize {
    const E2BIG: isize = 7;
    if dest.is_null() || src.is_null() || count == 0 {
        return -E2BIG;
    }
    let mut i = 0usize;
    while i < count {
        // SAFETY: per the contract, `src` is readable up to its NUL or
        // `count` bytes and `dest` has `count` writable bytes.
        let byte = unsafe { src.add(i).read() };
        if byte == 0 {
            unsafe { dest.add(i).write(0) };
            return i as isize;
        }
        if i + 1 == count {
            break;
        }
        unsafe { dest.add(i).write(byte) };
        i += 1;
    }
    // Truncated: terminate in the last slot and report Linux's -E2BIG.
    unsafe { dest.add(count - 1).write(0) };
    -E2BIG
}

/// `int cond_resched(void)` (sched.h) - "voluntarily yield if needed".
/// The KPI exposes no should-resched flag to check, and preemption already
/// happens on the timer tick, so this reports "did not reschedule" (0) -
/// an allowed outcome in Linux when there is nothing to resched, not a
/// fake yield.
#[unsafe(no_mangle)]
pub extern "C" fn cond_resched() -> c_int {
    0
}

/// `void msleep_interruptible(unsigned int msecs)` (delay.h) - sleep
/// `msecs` milliseconds, ignoring signals. The KPI has no signal-interrupted
/// sleep primitive here (msleep below parks one deadline), so this is
/// `msleep`; a signal does not shorten it (documented divergence).
#[unsafe(no_mangle)]
pub extern "C" fn msleep_interruptible(msecs: u32) {
    msleep(msecs)
}

/// `int ethtool_op_get_ts_info(struct net_device *dev,
/// struct kernel_ethtool_ts_info *info)` (ethtool.h) - timestamping
/// capabilities. The KPI has no PTP/timestamping clock, so this reports
/// `-EOPNOTSUPP` rather than advertising software timestamping the stack
/// cannot deliver. (The ethtool core that would call it does not exist
/// yet either; see the KPI report.)
#[unsafe(no_mangle)]
pub extern "C" fn ethtool_op_get_ts_info(
    _dev: *mut super::netdevice::NetDevice,
    _info: *mut core::ffi::c_void,
) -> c_int {
    const EOPNOTSUPP: c_int = 95;
    -EOPNOTSUPP
}

/// `void print_hex_dump(const char *level, const char *prefix_str, int
/// prefix_type, int rowsize, int groupsize, const void *buf, size_t len,
/// bool ascii)` (kernel.h) - hexadecimal dump of `buf` through the printk
/// sink, one line per `rowsize` bytes. Supports the four public prefix
/// types (NONE, ADDRESS, OFFSET, OFFSET_ASCII - ASCII is the `ascii`
/// argument, the prefix type only changes the leading field), groups of
/// `groupsize` bytes, and an ASCII column.
///
/// # Safety (caller contract, per the header)
/// `buf` is readable for `len` bytes; `level`/`prefix_str` are NULL or
/// NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn print_hex_dump(
    level: *const c_char,
    prefix_str: *const c_char,
    prefix_type: c_int,
    rowsize: c_int,
    groupsize: c_int,
    buf: *const c_void,
    len: usize,
    ascii: bool,
) {
    const DUMP_PREFIX_ADDRESS: c_int = 1;
    const DUMP_PREFIX_OFFSET: c_int = 2;
    if buf.is_null() || len == 0 {
        return;
    }
    // Same level-prefix handling as printk (a `<n>` prefix in `level`);
    // printk's default otherwise.
    let level_num = if level.is_null() {
        PRINTK_DEFAULT_LEVEL
    } else {
        // SAFETY: NUL-terminated per the contract.
        let bytes = unsafe { CStr::from_ptr(level) }.to_bytes();
        if bytes.len() >= 3 && bytes[0] == b'<' && bytes[2] == b'>' && (b'0'..=b'7').contains(&bytes[1])
        {
            (bytes[1] - b'0') as c_int
        } else {
            PRINTK_DEFAULT_LEVEL
        }
    };
    let row = if rowsize <= 0 { 16 } else { rowsize as usize };
    let group = if groupsize <= 0 { 1 } else { groupsize as usize };
    let prefix: &[u8] = if prefix_str.is_null() {
        &[]
    } else {
        // SAFETY: NUL-terminated per the contract.
        unsafe { CStr::from_ptr(prefix_str) }.to_bytes()
    };
    let mut offset = 0usize;
    while offset < len {
        let n = core::cmp::min(row, len - offset);
        let mut out = PrintkOut::new();
        out.push_bytes(prefix);
        match prefix_type {
            DUMP_PREFIX_ADDRESS => {
                out.push_hex((buf as usize + offset) as u64, false);
                out.push_bytes(b": ");
            }
            DUMP_PREFIX_OFFSET => {
                out.push_hex(offset as u64, false);
                out.push_bytes(b": ");
            }
            _ => {}
        }
        for i in 0..row {
            if i != 0 && i % group == 0 {
                out.push_byte(b' ');
            }
            if i < n {
                // SAFETY: `offset + i < len` and `buf` is readable for
                // `len` bytes per the contract.
                let byte = unsafe { (buf as *const u8).add(offset + i).read() };
                out.push_hex_byte(byte);
            } else {
                out.push_bytes(b"  ");
            }
        }
        if ascii {
            out.push_bytes(b"  ");
            for i in 0..n {
                // SAFETY: as above.
                let byte = unsafe { (buf as *const u8).add(offset + i).read() };
                out.push_byte(if (0x20..0x7f).contains(&byte) { byte } else { b'.' });
            }
        }
        out.push_byte(b'\n');
        out.finish(level_num);
        offset += n;
    }
}
