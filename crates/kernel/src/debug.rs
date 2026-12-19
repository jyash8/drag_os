//! Debug helpers.
//!
//! The instruction sequence lives in `arch::x86_64::debug` (ARCH SEAM M0);
//! this module keeps the long-standing `crate::debug::` path for callers.
pub use crate::arch::x86_64::debug::set_hw_breakpoint;
