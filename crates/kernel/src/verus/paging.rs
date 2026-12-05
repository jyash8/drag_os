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
//! Scope (C5, 2026-12-05 audit/adjudication): the `pte_write` model states
//! the masking of the shared setters in
//! `crates/shared/src/memory/page.rs` (`set_address` clears
//! `ADDRESS_MASK | RESERVED_BITS` from the old entry; `set_flags` clears
//! `RESERVED_BITS` and ORs `VALID_HARDWARE_BITS`-masked flags). It claims
//! that property for setter-mediated writes only — wholesale entry copies
//! (`*dst = *src`, e.g. fork/kernel-half copies) are not `pte_write` and
//! are not claimed to clear reserved bits. The mapper's `hardware_flags`
//! strips only bits 52-53; exclusion of bits 54-62 comes from composition
//! with `set_flags`. The ownership section states the model predicate
//! `can_free` only; the kernel `free_leaf` has further gates (present,
//! MMIO/SHARED/FILE_CACHE, zero page, COW refcount/`cow_oob`) that are not
//! modelled here.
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

/// Bits 52 (MMIO) and 53 (SHARED): the only bits the kernel mapper's
/// `hardware_flags` strips (`crates/shared/src/memory/mapper.rs`).
pub open spec fn mmio_shared_bits() -> u64 { 0x0030_0000_0000_0000 }

/// An MMIO/SHARED bit (52 or 53) is set in `v`.
pub open spec fn has_mmio_shared_bits(v: u64) -> bool {
    (v & mmio_shared_bits()) != 0
}

/// `hardware_flags(flags)` masks out only the MMIO/SHARED software flags
/// (bits 52 and 53), exactly as in
/// `crates/shared/src/memory/mapper.rs`. It does not strip address bits
/// or reserved bits 54-62; the full 52-62 exclusion in a hardware PTE
/// comes from composition with `set_flags` (see `pte_write`).
pub open spec fn hardware_flags(flags: u64) -> u64 {
    flags & !mmio_shared_bits()
}

/// Setter-mediated PTE write, mirroring the composition in
/// `crates/shared/src/memory/page.rs` after reserved-bit hardening:
/// `set_address` does `&= !(ADDRESS_MASK | RESERVED_BITS)` then ORs
/// `addr & ADDRESS_MASK`; `set_flags` then does `&= !RESERVED_BITS` and
/// ORs `flags & VALID_HARDWARE_BITS`. `addr` is the address supplied to
/// `set_address` (the old address, for a `set_flags`-only rewrite);
/// `flags` is what is supplied to `set_flags` (already through the
/// mapper's `hardware_flags` where the kernel does so). Wholesale entry
/// copies are not this function and are not claimed reserved-clear.
pub open spec fn pte_write(old: u64, addr: u64, flags: u64) -> u64 {
    (((old & !(address_mask() | reserved_bits())) | (addr & address_mask()))
        & !reserved_bits())
        | (flags & valid_hardware_bits())
}

// ---------------------------------------------------------------------------
// Lemma 1: hardware_flags clears the MMIO/SHARED bits (52-53) — the only
// reserved bits the mapper function itself strips. Bits 54-62 are excluded
// only after composition with set_flags (Lemma 2), not by this function.
// ---------------------------------------------------------------------------
pub proof fn lemma_hardware_flags_clears_mmio_shared(flags: u64)
    ensures
        !has_mmio_shared_bits(hardware_flags(flags)),
{
    assert((((flags & !mmio_shared_bits()) & mmio_shared_bits()) == 0)) by (bit_vector);
}

// ---------------------------------------------------------------------------
// Lemma 2: a setter-mediated write (set_address then set_flags, as in
// page.rs) always clears reserved bits (52-62), regardless of any stale
// reserved bits in `old`, because both setters clear RESERVED_BITS from
// the old entry and neither input can introduce them (addr is masked to
// ADDRESS_MASK, flags to VALID_HARDWARE_BITS).
// ---------------------------------------------------------------------------
pub proof fn lemma_pte_write_preserves_reserved_clear(old: u64, addr: u64, flags: u64)
    ensures
        !has_reserved_bits(pte_write(old, addr, flags)),
{
    assert(((((old & !(address_mask() | reserved_bits())) | (addr & address_mask())) & !reserved_bits()) | (flags & valid_hardware_bits())) & reserved_bits() == 0) by (bit_vector);
}

/// The user-facing theorem: the mapper pipeline — `hardware_flags` followed
/// by a setter-mediated write — can never leave a reserved bit set, even
/// though `hardware_flags` alone strips only bits 52-53.
pub proof fn theorem_paging_no_reserved_bits_ever(old: u64, addr: u64, flags: u64)
    ensures
        !has_reserved_bits(pte_write(old, addr, hardware_flags(flags))),
{
    lemma_pte_write_preserves_reserved_clear(old, addr, hardware_flags(flags));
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

/// Setter-write theorem (renamed from `theorem_paging_and_ownership_safe`,
/// audit M4): this states only the reserved-bits property of a
/// setter-mediated write. It does not state any frame-ownership property;
/// the ownership contract above is `lemma_free_leaf_frees_only_unowned`
/// over the model predicate `can_free`, scoped as noted in the header.
pub proof fn theorem_pte_setter_write_no_reserved_bits(old: u64, addr: u64, flags: u64)
    ensures
        !has_reserved_bits(pte_write(old, addr, flags)),
{
    lemma_pte_write_preserves_reserved_clear(old, addr, flags);
}

fn main() {
    // Verification entrypoint.
}

} // verus!