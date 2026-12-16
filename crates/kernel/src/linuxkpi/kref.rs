//! Kernel-side definitions for `include/linux/kref.h`: the
//! reference-count primitive every DRM object (GEM handles, fences,
//! connectors, ...) embeds.
//!
//! # Layout and atomicity
//!
//! The C side is Linux's shape, `struct kref { unsigned int refcount; }`.
//! The Rust mirror stores that same word as [`AtomicU32`] (identical
//! size/alignment/offset, const-asserted below), so every operation here
//! is a real atomic read-modify-write on the *only* copy of the count.
//! Drivers must not touch `refcount` directly (Linux forbids it too:
//! the field is an implementation detail behind `kref_*`).
//!
//! # Contracts pinned here
//!
//! - `kref_init` stores 1 (the caller's own reference), matching Linux.
//! - `kref_get` on a zero count panics: that is use-after-free (the last
//!   `kref_put` already ran the release callback and the object may be
//!   gone), never a resurrection.
//! - `kref_put` decrements with release ordering. The thread that drops
//!   the last reference performs an acquire fence, then runs the release
//!   callback exactly once and returns 1; every other caller returns 0.
//!   A `kref_put` on an already-zero count panics (underflow, double put).
//! - `kref_get_unless_zero` is the "lookup under a lock/RCU, take a
//!   reference only if still alive" helper: it returns 1 when it
//!   incremented, 0 when the object was already dead (count 0) and
//!   nothing was changed.
//! - `kref_read` is diagnostic only (the header's contract); it observes
//!   the count with acquire ordering.
//!
//! All entry points panic on a NULL `kref` (void/int returns have no
//! other honest failure channel; same convention as the sibling files).
//! No kernel lock is taken by any operation here, so the module adds no
//! lock-order edge (AGENTS.md §1). The release callback runs on the
//! caller's context exactly as in Linux: it must be safe there (a
//! callback that sleeps must only be reached from sleepable context,
//! which is the caller's responsibility).

use core::ffi::c_int;
use core::sync::atomic::{AtomicU32, Ordering, fence};

/// Mirror of `struct kref` (kref.h): one reference-count word.
#[repr(C)]
pub struct Kref {
    pub refcount: AtomicU32,
}

const _: () = {
    assert!(core::mem::size_of::<Kref>() == 4);
    assert!(core::mem::align_of::<Kref>() == 4);
    assert!(core::mem::offset_of!(Kref, refcount) == 0);
};

/// `void (*)(struct kref *)` (kref.h): the release callback passed to
/// `kref_put`. `Option` represents the C NULL pointer at the same size.
pub type KrefRelease = extern "C" fn(*mut Kref);

fn require_kref(kref: *mut Kref, who: &str) {
    if kref.is_null() {
        panic!("linuxkpi: NULL kref passed to {who}");
    }
}

/// Atomic view of a live kref's count. SAFETY (helper contract): `kref`
/// addresses a live `struct kref` (layout asserted above); the field is
/// already an `AtomicU32` in the mirror, so this is just a raw-pointer
/// borrow without forming a reference to the caller's struct.
fn refcount(kref: *mut Kref) -> &'static AtomicU32 {
    // SAFETY: per the helper contract above.
    unsafe { &*core::ptr::addr_of_mut!((*kref).refcount) }
}

fn refcount_const(kref: *const Kref) -> &'static AtomicU32 {
    // SAFETY: per the helper contract above (shared borrow).
    unsafe { &*core::ptr::addr_of!((*kref).refcount) }
}

/// `void kref_init(struct kref *kref)` (kref.h) — initialise to 1
/// (the caller's reference).
///
/// # Safety (caller contract, per the header)
/// `kref` must address a live, exclusively owned `struct kref` that is
/// not concurrently used; it must not already be initialised.
#[unsafe(no_mangle)]
pub extern "C" fn kref_init(kref: *mut Kref) {
    require_kref(kref, "kref_init");
    refcount(kref).store(1, Ordering::Release);
}

/// `void kref_get(struct kref *kref)` (kref.h) — take one more
/// reference; panics if the count is already zero (use-after-free).
///
/// # Safety (caller contract, per the header)
/// The caller must already hold a live reference to the object that
/// owns `kref`.
#[unsafe(no_mangle)]
pub extern "C" fn kref_get(kref: *mut Kref) {
    require_kref(kref, "kref_get");
    let previous = refcount(kref).fetch_add(1, Ordering::Relaxed);
    if previous == 0 {
        panic!(
            "linuxkpi: kref_get at {kref:p} on a zero refcount \
             (use-after-free: the object was already released)"
        );
    }
}

/// `int kref_get_unless_zero(struct kref *kref)` (kref.h) — increment
/// iff the count is nonzero. Returns 1 on success, 0 if the object was
/// already dead (nothing changed).
///
/// # Safety (caller contract, per the header)
/// `kref` must address a live (possibly dying) `struct kref`; the
/// caller's surrounding lookup must guarantee the memory itself is
/// valid for the call (e.g. under the owning container's lock).
#[unsafe(no_mangle)]
pub extern "C" fn kref_get_unless_zero(kref: *mut Kref) -> c_int {
    require_kref(kref, "kref_get_unless_zero");
    let count = refcount(kref);
    let mut current = count.load(Ordering::Acquire);
    loop {
        if current == 0 {
            return 0;
        }
        match count.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Acquire,
        ) {
            Ok(_) => return 1,
            Err(actual) => current = actual,
        }
    }
}

/// `int kref_put(struct kref *kref, void (*release)(struct kref *))`
/// (kref.h) — drop one reference. Returns 1 iff this call dropped the
/// last one and ran `release`; 0 otherwise. Panics on a zero count
/// (underflow / double put) and on a NULL `release`.
///
/// # Safety (caller contract, per the header)
/// The caller must hold a reference; `release` must be the object's
/// release callback and must tolerate running in this context. After
/// `release` returns, `kref` and its container must be treated as
/// freed by this thread.
#[unsafe(no_mangle)]
pub extern "C" fn kref_put(kref: *mut Kref, release: Option<KrefRelease>) -> c_int {
    require_kref(kref, "kref_put");
    let Some(release) = release else {
        panic!("linuxkpi: kref_put at {kref:p} with NULL release callback");
    };
    let previous = refcount(kref).fetch_sub(1, Ordering::Release);
    if previous == 0 {
        panic!(
            "linuxkpi: kref_put at {kref:p} on a zero refcount \
             (underflow: double put or put without a reference?)"
        );
    }
    if previous == 1 {
        // Acquire pairs with every earlier Release decrement: all
        // work done under the dropped references is visible before
        // the release callback tears the object down (Linux shape).
        fence(Ordering::Acquire);
        release(kref);
        return 1;
    }
    0
}

/// `unsigned int kref_read(const struct kref *kref)` (kref.h) —
/// current count for diagnostics.
///
/// # Safety (caller contract, per the header)
/// `kref` must address a live `struct kref`.
#[unsafe(no_mangle)]
pub extern "C" fn kref_read(kref: *const Kref) -> u32 {
    if kref.is_null() {
        panic!("linuxkpi: NULL kref passed to kref_read");
    }
    refcount_const(kref).load(Ordering::Acquire)
}
