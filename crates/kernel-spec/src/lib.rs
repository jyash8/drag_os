//! Formal specification models for the DragOS kernel.
//!
//! The modules in this crate's `src/` are Verus programs (the `verus!`
//! macro). They are verified with the Verus toolchain and are NOT
//! compiled by cargo - `lib.rs` is intentionally empty so the crate
//! still participates in the workspace.
//!
//! Run one module with:
//!
//!   /home/jyash8/.cargo/bin/verus crates/kernel-spec/src/<module>.rs --verify-root
//!
//! `scripts/verify-verus-pins.sh` cross-checks the hand-copied constants
//! in these models against the kernel sources.
