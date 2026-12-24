//! Installs the `kernel-drivers` function-pointer boundary. Every hook is a
//! thin forwarder to the kernel facility it replaces, so the split crate
//! stays kernel-free (see crates/kernel-drivers/src/hooks.rs).

use core::sync::atomic::Ordering;

use kernel_drivers::hooks::{self, Install};

pub fn install() {
    hooks::install(Install {
        wake_pipe_waiters: crate::tasks::wake_pipe_waiters,
        // Exactly the expression the fence used before the split
        // (`monotonic_nanos(TICKS)`), not the TSC-precise variant.
        monotonic_nanos_now: || {
            crate::time::monotonic_nanos(crate::time::TICKS.load(Ordering::Relaxed)) as u64
        },
    });
}
