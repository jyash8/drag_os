//! The kernel boundary for this crate: every kernel service a moved driver
//! needs is a plain function pointer installed once at boot by the kernel.
//! Keeps the dependency arrow kernel -> kernel-drivers only.
use core::sync::atomic::{AtomicUsize, Ordering};

const N_HOOKS: usize = 2;
const H_WAKE_PIPE: usize = 0;
const H_MONOTONIC_NANOS: usize = 1;

static RAW: [AtomicUsize; N_HOOKS] = [const { AtomicUsize::new(0) }; N_HOOKS];

fn store(idx: usize, f: usize) {
    RAW[idx].store(f, Ordering::Release);
}

#[inline]
fn raw(idx: usize) -> usize {
    RAW[idx].load(Ordering::Relaxed)
}

/// Wake threads parked on the pipe wait queue (the kernel's
/// `tasks::wake_pipe_waiters`). Producers call it after releasing their
/// data lock, never while holding it (AGENTS.md §1).
pub fn wake_pipe_waiters() {
    let f = raw(H_WAKE_PIPE);
    if f == 0 {
        return;
    }
    // SAFETY: install stores only fn().
    let f: fn() = unsafe { core::mem::transmute(f) };
    f()
}

/// Current monotonic time in nanoseconds (the kernel's
/// `time::monotonic_nanos_precise`).
pub fn monotonic_nanos_now() -> u64 {
    let f = raw(H_MONOTONIC_NANOS);
    if f == 0 {
        return 0;
    }
    // SAFETY: install stores only fn() -> u64.
    let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
    f()
}

/// Everything the kernel installs, in one call site (kernel
/// `drivers::hooks_install::install`).
pub struct Install {
    pub wake_pipe_waiters: fn(),
    pub monotonic_nanos_now: fn() -> u64,
}

pub fn install(i: Install) {
    store(H_WAKE_PIPE, i.wake_pipe_waiters as usize);
    store(H_MONOTONIC_NANOS, i.monotonic_nanos_now as usize);
}
