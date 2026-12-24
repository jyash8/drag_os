//! IPC subsystems: POSIX message queues (`mqueue`) and System V IPC (`sysv`).
//!
//! Incremental crate split (following `kernel-sync`). All kernel services
//! (user-memory validation, VFS fd plumbing, VM/frame operations, scheduler
//! park/wake, timestamps, logging) are function-pointer hooks installed once
//! at boot by the kernel (`crates/kernel/src/ipc/hooks_install.rs`), so the
//! dependency arrow points `kernel -> kernel-ipc -> kernel-sync` only.
#![no_std]

extern crate alloc;

pub mod abi;
pub mod hooks;
pub mod mqueue;
pub mod sysv;
