//! Leaf synchronisation primitives: `Once`, `Lazy` and the lock-dependency
//! checker.
//!
//! Incremental crate split (sync -> ipc -> sched -> drivers -> arch;
//! memory+tasks stay together until their coherence work settles). The
//! crate is kernel-free: per-CPU identity and logging are function-pointer
//! hooks installed by the kernel at boot (`hooks`), so the dependency
//! points kernel -> kernel-sync and never back.
#![no_std]

extern crate alloc;

pub mod hooks;
pub mod lazy;
#[cfg(any(feature = "lockdep", test))]
pub mod lockdep;
pub mod once;
pub mod spinlock;
