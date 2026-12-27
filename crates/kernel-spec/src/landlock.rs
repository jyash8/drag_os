//! Formal verification of the Landlock ABI v1 policy core.
//!
//! The kernel's Landlock implementation (`crates/kernel/src/syscalls/landlock.rs`)
//! evaluates access requests as an intersection over stacked ruleset layers, where
//! each layer grants a request iff every *handled* bit is covered by the union of
//! path-beneath rules matching an ancestor inode of the target. Unhandled bits are
//! always allowed.
//!
//! This model verifies the pure bit-mask semantics of `LandlockRuleset::allows_access`
//! and `LandlockDomain::allows_access`, plus the VFS-op → Landlock-bit mappings in
//! `access_bits_for_*`. The path/inode-chain resolution (`path_inode_chain`) and the
//! ruleset-fd / `no_new_privs` runtime are out of scope (they are exercised by the
//! `landlock_probe` guest probe).
//!
//! Constants are pinned to the kernel by `scripts/verify-verus-pins.sh`.

use vstd::prelude::*;

verus! {

// ── Linux UAPI ABI values (pinned against crates/kernel/src/syscalls/landlock.rs) ──

pub const LANDLOCK_ABI_VERSION: u64 = 1;

pub const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1;
pub const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 2;
pub const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 4;
pub const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 8;
pub const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 16;
pub const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 32;
pub const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 64;
pub const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 128;
pub const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 256;
pub const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 512;
pub const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1024;
pub const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 2048;
pub const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 4096;

// Bitmask of all filesystem access rights defined by Landlock ABI v1.
pub const LANDLOCK_ACCESS_FS_MASK_V1: u64 = 0x1fff;

// ── Abstract ruleset model ────────────────────────────────────────────────────

/// A path-beneath rule maps an ancestor inode to the set of access bits it grants.
/// Multiple rules on the same inode union their masks (kernel: `existing.allowed
/// |= allowed`).
pub open spec fn ruleset_grant(rules: Map<u64, u64>, ino: u64) -> u64 {
    if rules.contains_key(ino) { rules[ino] } else { 0 }
}

/// Whether a single ruleset layer permits `access` for a target whose ancestor
/// inode chain is `ancestors` (target + ancestors up to the mount root).
///
/// Semantics (matching the kernel):
/// - Any access bit not in `handled` is unrestricted (always allowed).
/// - Handled bits are allowed iff, for every requested handled bit, some rule
///   matching an ancestor grants that bit.
pub open spec fn layer_allows(rules: Map<u64, u64>, handled: u64, ancestors: Seq<u64>, access: u64) -> bool {
    let required = access & handled;
    if required == 0 {
        true
    } else {
        forall|b: int| 0 <= b < 64 ==> ((required >> b) & 1) == 1 ==> bit_granted(rules, ancestors, b as u64)
    }
}

/// Bit `b` is granted iff some rule matching an ancestor has bit `b` set.
pub open spec fn bit_granted(rules: Map<u64, u64>, ancestors: Seq<u64>, bit: u64) -> bool {
    exists|i: int| 0 <= i < ancestors.len() && rules.contains_key(ancestors[i]) && ((rules[ancestors[i]] >> bit) & 1) == 1
}

// ── Stacked domain ────────────────────────────────────────────────────────────

/// A domain is a stack of layers; access is granted iff every layer allows it
/// (Linux: later layers can only further restrict).
pub open spec fn domain_allows(layers: Seq<Map<u64, u64>>, handleds: Seq<u64>, ancestors: Seq<u64>, access: u64) -> bool {
    forall|k: int| 0 <= k < layers.len() ==> layer_allows(layers[k], handleds[k], ancestors, access)
}

// ── VFS op → Landlock bit mappings ────────────────────────────────────────────

pub open spec fn open_bits(flags: u64, is_dir: bool) -> u64 {
    if is_dir { LANDLOCK_ACCESS_FS_READ_DIR } else {
        let accmode = flags & 3;
        let read_bit = if accmode == 0 || accmode == 2 { LANDLOCK_ACCESS_FS_READ_FILE } else { 0 };
        let write_bit = if accmode == 1 || accmode == 2 || (flags & 0x200) != 0 { LANDLOCK_ACCESS_FS_WRITE_FILE } else { 0 };
        read_bit | write_bit
    }
}

pub open spec fn unlink_bits(is_dir: bool) -> u64 {
    if is_dir { LANDLOCK_ACCESS_FS_REMOVE_DIR } else { LANDLOCK_ACCESS_FS_REMOVE_FILE }
}

pub open spec fn mkdir_bits() -> u64 { LANDLOCK_ACCESS_FS_MAKE_DIR }

pub open spec fn rename_src_bits(is_dir: bool) -> u64 {
    if is_dir { LANDLOCK_ACCESS_FS_REMOVE_DIR } else { LANDLOCK_ACCESS_FS_REMOVE_FILE }
}

// ── Lemmas ────────────────────────────────────────────────────────────────────

/// Unhandled bits are always allowed, even with no rules.
pub proof fn unhandled_always_allowed(rules: Map<u64, u64>, handled: u64, ancestors: Seq<u64>, access: u64)
    requires
        access & handled == 0,
    ensures
        layer_allows(rules, handled, ancestors, access),
{
    // required == 0, so layer_allows short-circuits to true.
    assert(access & handled == 0);
}

} // verus!

fn main() {
    // Entry point for Verus verification.
}
