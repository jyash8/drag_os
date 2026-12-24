//! IPC subsystems now live in the `kernel-ipc` crate (crate split).
//! Re-exported so every `crate::ipc::mqueue`/`sysv` path keeps working.

pub mod hooks_install;
pub use kernel_ipc::{mqueue, sysv};
