//! Scheduler core: intrusive CFS run queue and its red-black tree.
//!
//! Incremental crate split (sync -> ipc -> sched -> ...; memory+tasks stay
//! together until their coherence work settles). The crate is kernel-free:
//! it is generic over [`sched_rb::SchedNode`], which the kernel implements
//! for its `Thread` (`crates/kernel/src/sched_rq.rs`), so the dependency
//! arrow points `kernel -> kernel-sched -> kernel-sync` and never back.
#![cfg_attr(not(test), no_std)]
// Moved kernel code mixes explicit and implicit unsafe operations inside
// `unsafe fn` (same convention as the kernel crate).
#![allow(unsafe_op_in_unsafe_fn)]

extern crate alloc;

pub mod sched_rb;
pub mod sched_rq;

#[cfg(test)]
pub(crate) mod testing;
