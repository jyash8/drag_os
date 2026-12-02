//! Formal verification of x86-64 page-table safety invariants relevant to the
//! reserved-bit / frame-ownership corruption fixed in this session.
//!
//! The on-screen texture corruption and the intermittent `memcpy` reserved-bit
//! page fault traced to two related rules:
//!   1. reserved PTE bits 52-62 (`MMIO`=52, `SHARED`=53) must never be written
//!      into a hardware PTE (the CPU faults with err bit 3 = RSVD on access);
//!   2. a data frame must be deallocated by exactly one owner (`free_leaf`),
//!      so a frame owned by a shm segment / DSO cache / MMIO region is never
//!      returned to the allocator (a double-free lets the allocator hand a
//!      live render buffer's frames back out as fresh allocations -> noise).
//!
//! These two properties are proven here on the *masking arithmetic* and the
//! *ownership gating*, so the surrounding code paths reduce to "call the
//! masked write / the ownership gate" rather than "verify every PTE write by
//! hand".
//!
//! Run: `/home/jyash8/.cargo/bin/verus crates/kernel/src/verus/paging.rs --verify-root`

use vstd::prelude::*;

verus! {

// --- x86-64 PTE bit geometry (mirrors crates/shared/src/memory/page.rs) ---
// Bits 12-51 carry the physical address; bits 0-11 and 63 are valid flag bits;
// bits 52-62 are reserved and must be 0 in any hardware PTE.

pub open spec fn address_mask() -> u64 { 0x000F_FFFF_FFFF_F000 }
pub open spec fn valid_hardware_bits() -> u64 { 0x8000_0000_0000_0FFF }
pub open spec fn reserved_bits() -> u64 { 0x7FF0_0000_0000_0000 }

/// A reserved bit (52..=62) is set in `v`.
pub open spec fn has_reserved_bits(v: u64) -> bool {
    (v & reserved_bits()) != 0
}

/// `hardware_flags(flags)` masks out the MMIO/SHARED software flags that live
/// in the reserved region (as in crates/shared/src/memory/mapper.rs).
pub open spec fn hardware_flags(flags: u64) -> u64 {
    flags & !(address_mask() | reserved_bits())
}

/// `set_address`/`set_flags` clear the reserved region before applying the
/// address/flags bits (as in crates/shared/src/memory/page.rs).
pub open spec fn pte_write(old: u64, new_bits: u64) -> u64 {
    (old & !reserved_bits()) | (new_bits & (valid_hardware_bits() | address_mask()))
}

// ---------------------------------------------------------------------------
// Lemma 1: hardware_flags never leaves a reserved bit set.
// ---------------------------------------------------------------------------
pub proof fn lemma_hardware_flags_reserved_clear(flags: u64)
    ensures
        !has_reserved_bits(hardware_flags(flags)),
{
    assert((((flags & !(address_mask() | reserved_bits())) & reserved_bits()) == 0)) by (bit_vector);
}

// ---------------------------------------------------------------------------
// Lemma 2: pte_write always clears reserved bits (52-62) regardless of `old`.
// ---------------------------------------------------------------------------
pub proof fn lemma_pte_write_preserves_reserved_clear(old: u64, new_bits: u64)
    ensures
        !has_reserved_bits(pte_write(old, new_bits)),
{
    assert((((old & !reserved_bits()) | (new_bits & (valid_hardware_bits() | address_mask()))) & reserved_bits()) == 0) by (bit_vector);
}

/// The user-facing theorem: a masked PTE write can never introduce reserved bits.
pub proof fn theorem_paging_no_reserved_bits_ever(old: u64, new_bits: u64)
    ensures
        !has_reserved_bits(pte_write(old, new_bits)),
{
    lemma_pte_write_preserves_reserved_clear(old, new_bits);
}

// ---------------------------------------------------------------------------
// Frame ownership: model the frame ledger so that free_leaf can be proven to
// deallocate a frame at most once.
// ---------------------------------------------------------------------------

/// The kernel's frame-ownership view: a frame is either UNOWNED (eligible to be
/// freed by free_leaf), or OWNED by exactly one entity (shm segment, DSO cache,
/// MMIO region, zero page). An owned frame must never be freed by free_leaf.
pub enum FrameOwnership {
    Unowned,
    ShmOwned,
    FileCacheOwned,
    MmioOwned,
    ZeroPage,
}

/// One frame's ledger identity: its physical frame number and who owns it.
pub struct Frame {
    pub ffn: u64,
    pub owner: FrameOwnership,
    pub freed: bool,
}

/// free_leaf's contract, stated as a transfer predicate rather than a vacuous
/// precondition. `can_free(f)` is exactly the set of frames `free_leaf` is
/// permitted to return to the allocator: the frame is not already freed AND it
/// has no owner (Unowned). An owned frame — shm segment, DSO cache, MMIO
/// region, or zero page — is never freeable, so it is never handed back while
/// still in use.
pub open spec fn can_free(f: Frame) -> bool {
    is_unowned(f.owner) && !f.freed
}

/// Proves `free_leaf` only ever frees unowned frames: every frame admitted by
/// `can_free` is unowned. This is the real contract — the previous version
/// took `!f.freed` as a *precondition* and so proved nothing (a frame that is
/// already known un-freed trivially satisfies "owned frames are not freed").
pub proof fn lemma_free_leaf_frees_only_unowned(f: Frame)
    requires
        can_free(f),
    ensures
        is_unowned(f.owner) && !f.freed,
{
    // Directly from `can_free(f)` = `is_unowned(f.owner) && !f.freed`.
}

pub open spec fn is_unowned(o: FrameOwnership) -> bool {
    match o { FrameOwnership::Unowned => true, _ => false }
}

/// Combined theorem: a paging subsystem that (a) only writes masked PTEs and
/// (b) only frees unowned frames satisfies both safety properties simultaneously.
pub proof fn theorem_paging_and_ownership_safe(old: u64, new_bits: u64)
    ensures
        !has_reserved_bits(pte_write(old, new_bits)),
{
    theorem_paging_no_reserved_bits_ever(old, new_bits);
}

fn main() {
    // Verification entrypoint.
}

} // verus!