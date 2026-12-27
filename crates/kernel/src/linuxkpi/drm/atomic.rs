//! LinuxKPI DRM atomic modeset core (`include/drm/drm_atomic.h`,
//! `drm_atomic_helper.h`).
//!
//! Allocates/refcounts `DrmAtomicState` transactions and dispatches
//! `driver->atomic_check` / `driver->atomic_commit`. Returns `-EOPNOTSUPP`
//! honestly when a driver does not provide an atomic commit hook.

use alloc::boxed::Box;
use core::ffi::{c_int, c_void};
use core::sync::atomic::AtomicU32;

use crate::linuxkpi::drm::{DrmDevice, EINVAL, EOPNOTSUPP};
use crate::linuxkpi::kref::{Kref, kref_get, kref_put};

/// Minimal mirror of `struct drm_atomic_state`.
#[repr(C)]
pub struct DrmAtomicState {
    pub refcount: Kref,
    pub dev: *mut DrmDevice,
    pub allow_modeset: bool,
    pub legacy_cursor_update: bool,
    pub async_update: bool,
    pub duplicated: bool,
    pub driver_priv: *mut c_void,
}

extern "C" fn atomic_state_release(kref: *mut Kref) {
    // SAFETY: `refcount` is at offset 0 of `DrmAtomicState`, allocated via
    // `Box::into_raw` in `drm_atomic_state_alloc`.
    let state = kref as *mut DrmAtomicState;
    unsafe { drop(Box::from_raw(state)) };
}

/// Allocate a new `DrmAtomicState` for `dev` with refcount 1.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_state_alloc(dev: *mut DrmDevice) -> *mut DrmAtomicState {
    if dev.is_null() {
        return core::ptr::null_mut();
    }
    let state = Box::new(DrmAtomicState {
        refcount: Kref {
            refcount: AtomicU32::new(1),
        },
        dev,
        allow_modeset: false,
        legacy_cursor_update: false,
        async_update: false,
        duplicated: false,
        driver_priv: core::ptr::null_mut(),
    });
    Box::into_raw(state)
}

/// Take a reference on `state`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_state_get(state: *mut DrmAtomicState) {
    if state.is_null() {
        return;
    }
    // SAFETY: `state` is live with refcount >= 1.
    unsafe { kref_get(&mut (*state).refcount) };
}

/// Drop a reference on `state`, freeing it on the last put.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_state_put(state: *mut DrmAtomicState) {
    if state.is_null() {
        return;
    }
    // SAFETY: caller owns one reference to `state`.
    unsafe { kref_put(&mut (*state).refcount, Some(atomic_state_release)) };
}

/// Clear transient state fields before re-use or teardown.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_state_clear(state: *mut DrmAtomicState) {
    if state.is_null() {
        return;
    }
    // SAFETY: caller has exclusive access to `state`.
    unsafe {
        (*state).allow_modeset = false;
        (*state).legacy_cursor_update = false;
        (*state).async_update = false;
        (*state).duplicated = false;
        (*state).driver_priv = core::ptr::null_mut();
    }
}

/// Validate an atomic transaction via `driver->atomic_check`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_check(
    dev: *mut DrmDevice,
    state: *mut DrmAtomicState,
) -> c_int {
    if dev.is_null() || state.is_null() {
        return -EINVAL;
    }
    // SAFETY: `dev` and `state` are live; driver callback runs unlocked.
    let check_cb = unsafe {
        if (*dev).driver.is_null() {
            return -EINVAL;
        }
        (*(*dev).driver).atomic_check
    };
    match check_cb {
        Some(cb) => cb(dev, state),
        None => 0,
    }
}

/// Commit an atomic transaction (blocking or non-blocking).
fn commit_impl(state: *mut DrmAtomicState, nonblock: bool) -> c_int {
    if state.is_null() {
        return -EINVAL;
    }
    // SAFETY: `state` and its `dev` are live per caller contract.
    let dev = unsafe { (*state).dev };
    if dev.is_null() {
        return -EINVAL;
    }
    let check_rc = drm_atomic_helper_check(dev, state);
    if check_rc != 0 {
        return check_rc;
    }
    let commit_cb = unsafe {
        if (*dev).driver.is_null() {
            return -EINVAL;
        }
        (*(*dev).driver).atomic_commit
    };
    match commit_cb {
        Some(cb) => cb(dev, state, nonblock),
        None => -EOPNOTSUPP,
    }
}

/// Synchronous atomic commit.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_commit(state: *mut DrmAtomicState) -> c_int {
    commit_impl(state, false)
}

/// Non-blocking atomic commit.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_nonblocking_commit(state: *mut DrmAtomicState) -> c_int {
    commit_impl(state, true)
}

/// Helper alias matching `drm_atomic_helper_commit`.
#[unsafe(no_mangle)]
pub extern "C" fn drm_atomic_helper_commit(
    dev: *mut DrmDevice,
    state: *mut DrmAtomicState,
    nonblock: bool,
) -> c_int {
    if dev.is_null() || state.is_null() {
        return -EINVAL;
    }
    unsafe { (*state).dev = dev };
    commit_impl(state, nonblock)
}
