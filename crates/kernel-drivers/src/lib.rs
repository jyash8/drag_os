//! Driver modules split out of the kernel.
//!
//! Incremental crate split (sync -> ipc -> sched -> drivers). This crate
//! holds the driver code whose kernel dependencies are either plain
//! dependencies on the already-extracted crates ([`kernel_sync`],
//! [`kernel_hal`]) or go through the function-pointer boundary in
//! [`hooks`]. The kernel depends on this crate and re-exports each moved
//! module at its old path (`crate::drivers::<name>`), so no call site
//! changes.
//!
//! Modules whose code is coupled to kernel-owned ABI types (`Errno`),
//! the scheduler/task internals, or the memory/address-space code stay
//! in the kernel; see `artifacts/crate-split/DRIVERS.md` for the
//! per-module inventory and the reason each one stayed.
#![no_std]
#![allow(unsafe_op_in_unsafe_fn)]

extern crate alloc;

pub mod drm;
pub mod hooks;
pub mod linuxkpi;
pub mod nvme_policy;
pub mod pit;
pub mod port;
pub mod rtc;
pub mod serial;
pub mod uevent;
pub mod wifi;
