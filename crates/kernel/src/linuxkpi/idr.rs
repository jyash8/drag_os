//! Kernel-side definitions for `include/linux/idr.h`: the dense integer
//! ID allocator DRM uses for GEM handle tables, file/minor tables and
//! driver-private object maps.
//!
//! # Representation
//!
//! `struct idr` is one opaque pointer on the C side (idr.h). The kernel
//! state behind it is a heap `IdrState` holding a `BTreeMap<u32, void *>`
//! under a leaf `SpinLock`. The map is created lazily on first use and
//! freed by `idr_destroy`. This is a real allocator, not a stub: IDs are
//! handed out lowest-free-first in `[start, end)`, stored pointers are
//! returned by `idr_find`/`idr_get_next`, and removed by `idr_remove`.
//!
//! # Concurrency contract (Linux's, restated)
//!
//! As in Linux, the *caller* owns the synchronization of one `struct
//! idr`: `idr_alloc`/`idr_remove`/`idr_destroy` must not race each other
//! or `idr_find` on the same idr. The internal `SpinLock` only makes
//! individual map operations atomic (so a reader never observes a torn
//! tree); it cannot make a multi-call sequence atomic, and `idr_destroy`
//! while a reader holds the pointer is a caller bug in Linux too.
//! `idr_init` must run before any other call (a zero-initialised static
//! is already in the initialised state: state NULL is "empty idr").
//!
//! # Contracts pinned here (where the header is silent)
//!
//! - `idr_alloc` returns the allocated id (>= 0), `-ENOSPC` when
//!   `[start, end)` has no free id (or `start >= end`, `start < 0`), or
//!   `-ENOMEM` when the lazily created state cannot be allocated.
//!   `end <= 0` means "no upper bound" and is capped at `INT_MAX`, the
//!   largest id the `int` return can express.
//! - `idr_alloc_u32` allocates exactly `*id` if it is free and
//!   `<= max`, updating `*id` on success; `-ENOSPC` if taken/out of
//!   range, `-EINVAL` on a NULL `id`.
//! - `idr_remove` on an absent id is a no-op (the Linux radix-tree
//!   remove is likewise tolerant); ids above `u32::MAX` cannot have been
//!   allocated and are ignored.
//! - `idr_find`/`idr_get_next` return NULL for a NULL/empty idr or an
//!   id that was never allocated. `idr_get_next` treats a negative
//!   `*next` as 0 and updates `*next` to the found id on success.
//! - `idr_init` overwrites the state pointer without freeing any
//!   previous tree (same as Linux's `INIT_RADIX_TREE`); re-initialising
//!   a live idr leaks its state by contract violation.
//! - `idr_destroy` on an already-destroyed idr is a no-op.
//!
//! Lock order (AGENTS.md §1): the internal map lock is a leaf. It is
//! never held across a callback, a park, or any other lock acquisition
//! (map insertion may allocate inside the allocator, which is the
//! documented leaf-direction KPI lock -> heap lock; nothing in the tree
//! takes this lock while holding the heap allocator).

use core::ffi::{c_int, c_void};

use alloc::collections::BTreeMap;

use crate::arch::sync::spinlock::SpinLock;

const EINVAL: c_int = 22;
const ENOMEM: c_int = 12;
const ENOSPC: c_int = 28;

/// Kernel state behind a C `struct idr` (one per idr, heap allocated).
struct IdrState {
    map: SpinLock<BTreeMap<u32, *mut c_void>>,
}

/// Mirror of `struct idr` (idr.h): one opaque state pointer.
#[repr(C)]
pub struct Idr {
    pub state: *mut IdrState,
}

const _: () = {
    assert!(core::mem::size_of::<Idr>() == 8);
    assert!(core::mem::align_of::<Idr>() == 8);
    assert!(core::mem::offset_of!(Idr, state) == 0);
};

/// Return the existing state, allocating and publishing it if absent.
/// Returns NULL only when the allocation fails. The caller serializes
/// idr operations (module docs), so the read/alloc/write cannot race.
fn ensure_state(idr: *mut Idr) -> *mut IdrState {
    // SAFETY: caller contract: `idr` addresses a live struct idr whose
    // `state` word is initialised (idr_init or zeroed static), and the
    // caller serializes access; reading the pointer is therefore sound.
    let existing = unsafe { core::ptr::addr_of!((*idr).state).read() };
    if !existing.is_null() {
        return existing;
    }
    let layout = alloc::alloc::Layout::new::<IdrState>();
    // SAFETY: `layout` is a valid Layout; failure is checked below.
    let fresh = unsafe { alloc::alloc::alloc(layout) } as *mut IdrState;
    if fresh.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `fresh` is a fresh allocation of exactly IdrState's
    // layout; `write` initialises it once, and the idr field is
    // published after the state is fully constructed.
    unsafe {
        fresh.write(IdrState {
            map: SpinLock::named("KPI_IDR", BTreeMap::new()),
        });
        core::ptr::addr_of_mut!((*idr).state).write(fresh);
    }
    fresh
}

/// Read the state pointer of an initialised idr (NULL when never used).
fn state_of(idr: *const Idr) -> *mut IdrState {
    // SAFETY: caller contract: `idr` addresses a live, initialised
    // struct idr (module docs); only the pointer word is read.
    unsafe { core::ptr::addr_of!((*idr).state).read() }
}

/// `void idr_init(struct idr *idr)` (idr.h) — put `idr` in the empty
/// state. Overwrites without freeing (module docs).
///
/// # Safety (caller contract, per the header)
/// `idr` must address a live `struct idr` the caller exclusively owns;
/// no operation may be in flight on it.
#[unsafe(no_mangle)]
pub extern "C" fn idr_init(idr: *mut Idr) {
    if idr.is_null() {
        panic!("linuxkpi: idr_init(NULL)");
    }
    // SAFETY: per the caller contract above; a plain pointer store.
    unsafe { core::ptr::addr_of_mut!((*idr).state).write(core::ptr::null_mut()) };
}

/// `void idr_destroy(struct idr *idr)` (idr.h) — free the state. The
/// caller must have removed every entry and quiesced readers.
///
/// # Safety (caller contract, per the header)
/// `idr` must address a live idr with no concurrent operation.
#[unsafe(no_mangle)]
pub extern "C" fn idr_destroy(idr: *mut Idr) {
    if idr.is_null() {
        panic!("linuxkpi: idr_destroy(NULL)");
    }
    // SAFETY: caller contract above; single-threaded by contract.
    let state = unsafe { core::ptr::addr_of!((*idr).state).read() };
    if state.is_null() {
        return;
    }
    // Unpublish first so a (contract-violating) late reader sees NULL
    // instead of a freed tree.
    // SAFETY: as above; plain pointer store while exclusively owned.
    unsafe { core::ptr::addr_of_mut!((*idr).state).write(core::ptr::null_mut()) };
    // SAFETY: `state` came from `ensure_state`'s Layout allocation and
    // is unreachable now; drop the map (and its lock) then release the
    // exact same layout.
    unsafe {
        core::ptr::drop_in_place(state);
        alloc::alloc::dealloc(state as *mut u8, alloc::alloc::Layout::new::<IdrState>());
    }
}

/// `int idr_alloc(struct idr *idr, void *ptr, int start, int end, gfp_t
/// gfp)` (idr.h) — allocate the lowest free id in `[start, end)` and
/// store `ptr` under it. Returns the id or a negative errno (module
/// docs). `gfp` is accepted and ignored: the DragOS global allocator
/// never parks (same documented divergence as `slab.h`).
///
/// # Safety (caller contract, per the header)
/// `idr` must be initialised and exclusively serialized by the caller;
/// `ptr` is stored verbatim and must stay valid until removed.
#[unsafe(no_mangle)]
pub extern "C" fn idr_alloc(
    idr: *mut Idr,
    ptr: *mut c_void,
    start: c_int,
    end: c_int,
    _gfp: u32,
) -> c_int {
    if idr.is_null() {
        panic!("linuxkpi: idr_alloc(NULL)");
    }
    if start < 0 {
        return -EINVAL;
    }
    let state = ensure_state(idr);
    if state.is_null() {
        return -ENOMEM;
    }
    let start_u = start as u32;
    let end_u = if end <= 0 {
        i32::MAX as u32
    } else {
        end as u32
    };
    if start_u >= end_u {
        return -ENOSPC;
    }
    // SAFETY: `state` is the live heap state of this idr (ensure_state
    // above), and the caller serializes writers per contract.
    let mut map = unsafe { &*state }.map.lock();
    let mut candidate = start_u;
    for (&key, _) in map.range(start_u..end_u) {
        if key > candidate {
            break;
        }
        if key == candidate {
            candidate = match candidate.checked_add(1) {
                Some(next) => next,
                None => return -ENOSPC,
            };
        }
    }
    if candidate >= end_u {
        return -ENOSPC;
    }
    map.insert(candidate, ptr);
    candidate as c_int
}

/// `int idr_alloc_u32(struct idr *idr, void *ptr, u32 *id, unsigned long
/// max, gfp_t gfp)` (idr.h) — allocate exactly `*id` if free and
/// `<= max`. Returns 0 on success (with `*id` unchanged), `-ENOSPC`
/// when taken or out of range, `-EINVAL` on a NULL `id`, `-ENOMEM`
/// when the state cannot be created.
///
/// # Safety (caller contract)
/// As `idr_alloc`; `id` must address a readable/writable `u32`.
#[unsafe(no_mangle)]
pub extern "C" fn idr_alloc_u32(
    idr: *mut Idr,
    ptr: *mut c_void,
    id: *mut u32,
    max: usize,
    _gfp: u32,
) -> c_int {
    if idr.is_null() {
        panic!("linuxkpi: idr_alloc_u32(NULL)");
    }
    if id.is_null() {
        return -EINVAL;
    }
    // SAFETY: caller contract above: `id` addresses a live u32.
    let wanted = unsafe { core::ptr::addr_of!(*id).read() };
    if wanted as usize > max {
        return -ENOSPC;
    }
    let state = ensure_state(idr);
    if state.is_null() {
        return -ENOMEM;
    }
    // SAFETY: live state, caller-serialized (as `idr_alloc`).
    let mut map = unsafe { &*state }.map.lock();
    if map.contains_key(&wanted) {
        return -ENOSPC;
    }
    map.insert(wanted, ptr);
    0
}

/// `void *idr_find(const struct idr *idr, unsigned long id)` (idr.h) —
/// return the pointer stored under `id`, or NULL.
///
/// # Safety (caller contract, per the header)
/// `idr` must be initialised and not concurrently destroyed; the
/// returned pointer's lifetime is the caller's to manage.
#[unsafe(no_mangle)]
pub extern "C" fn idr_find(idr: *const Idr, id: usize) -> *mut c_void {
    if idr.is_null() || id > u32::MAX as usize {
        return core::ptr::null_mut();
    }
    let state = state_of(idr);
    if state.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: live state per contract; the guard is a leaf lock held
    // only for this lookup.
    let map = unsafe { &*state }.map.lock();
    map.get(&(id as u32))
        .copied()
        .unwrap_or(core::ptr::null_mut())
}

/// `void *idr_get_next(struct idr *idr, int *next)` (idr.h) —
/// first entry at or after `*next`; updates `*next` to its id on
/// success. Backs the `idr_for_each_entry` macro (idr.h).
///
/// # Safety (caller contract, per the header)
/// As `idr_find`; `next` must address a live `int`.
#[unsafe(no_mangle)]
pub extern "C" fn idr_get_next(idr: *mut Idr, next: *mut c_int) -> *mut c_void {
    if idr.is_null() || next.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: caller contract above: `next` addresses a live int.
    let start = unsafe { core::ptr::addr_of!(*next).read() };
    let start_u = if start < 0 { 0 } else { start as u32 };
    let state = state_of(idr);
    if state.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: live state per contract; leaf lock held for the lookup.
    let map = unsafe { &*state }.map.lock();
    match map.range(start_u..).next() {
        Some((&key, &value)) => {
            if key > i32::MAX as u32 {
                // Cannot round-trip through the int in/out parameter;
                // ids that large are outside this int-flavoured ABI.
                return core::ptr::null_mut();
            }
            // SAFETY: `next` is live per contract; write under the map
            // lock is fine (the lock orders map readers, and `next` is
            // caller-owned stack/state, not part of the map).
            unsafe { core::ptr::addr_of_mut!(*next).write(key as c_int) };
            value
        }
        None => core::ptr::null_mut(),
    }
}

/// `void idr_remove(struct idr *idr, unsigned long id)` (idr.h) —
/// drop the entry stored under `id`, if any (module docs).
///
/// # Safety (caller contract, per the header)
/// `idr` must be initialised and caller-serialized; no reader may keep
/// the removed pointer afterwards without its own lifetime management.
#[unsafe(no_mangle)]
pub extern "C" fn idr_remove(idr: *mut Idr, id: usize) {
    if idr.is_null() {
        panic!("linuxkpi: idr_remove(NULL)");
    }
    if id > u32::MAX as usize {
        return;
    }
    let state = state_of(idr);
    if state.is_null() {
        return;
    }
    // SAFETY: live state per contract; leaf lock held for the removal.
    let mut map = unsafe { &*state }.map.lock();
    map.remove(&(id as u32));
}

/// `bool idr_is_empty(const struct idr *idr)` (idr.h) — true when no
/// entry is allocated (a never-used idr is empty).
///
/// # Safety (caller contract, per the header)
/// `idr` must be initialised and not concurrently destroyed.
#[unsafe(no_mangle)]
pub extern "C" fn idr_is_empty(idr: *const Idr) -> bool {
    if idr.is_null() {
        return true;
    }
    let state = state_of(idr);
    if state.is_null() {
        return true;
    }
    // SAFETY: live state per contract; leaf lock held for the check.
    let map = unsafe { &*state }.map.lock();
    map.is_empty()
}
