//! Formal verification of user namespace credential mapping invariants.
//!
//! Modelled kernel code:
//! - `crates/kernel/src/fs/ns.rs`: `IdExtent` (:28-32), `OVERFLOW_ID`
//!   (:35), `UserNamespace::map_uid` (:86-97) and `unmap_uid` (:100-111).
//! - `crates/kernel/src/fs/procfs.rs`: `write_id_map` (:69-100), the only
//!   writer of `uid_map`/`gid_map` via `/proc/self/{uid,gid}_map`.
//!
//! What the kernel actually does (verified by reading the code above):
//! - Writer (`write_id_map`, procfs.rs): the buffer must split into exactly
//!   3 whitespace-separated `u32`s (:74-81, else EINVAL); `len == 0` is
//!   EINVAL (:83-85); a map that is already non-empty is EINVAL on any
//!   further write (:94-96). So the writer is one-shot and installs exactly
//!   one extent. It performs NO other check: no permission/ownership check,
//!   no parent-namespace range check, and no wrap check on `inside + len`
//!   or `outside + len`.
//! - Reader (`map_uid`, ns.rs:88-96): an EMPTY map returns the input id
//!   unchanged (identity) for every namespace — root (`new_root`,
//!   ns.rs:61-69) and fresh child (`new_child`, ns.rs:73-81) alike. This
//!   contradicts `new_child`'s own comment ("all ids overflow until
//!   written", ns.rs:71) and its unit test (ns.rs:366-372); the model here
//!   encodes the actual code, not that comment. A non-empty map returns
//!   `inside + (kuid - outside)` for the first extent with
//!   `outside <= kuid < outside + len`, else `OVERFLOW_ID` (65534).
//!
//! Proved here:
//! 1. Theorem 1/2: under the `valid_map` assumption, a map is functional
//!    (at most one extent matches any given kuid / inside id).
//! 2. Theorem 3 (writer): `write_id_map_model` reproduces the kernel
//!    writer's reachable-state semantics for an already-parsed triple —
//!    success iff the map was empty and `len > 0`, leaving a singleton
//!    map; both rejection cases leave the map length unchanged.
//! 3. Theorem 4 (resolve): for writer-reachable maps (empty, or a
//!    singleton), `resolve_uid` gives identity (empty map, root or child),
//!    the mapped id (singleton match), or `OVERFLOW_ID` (singleton
//!    no-match).
//!
//! NOT proved / scope limits (audit C6):
//! - `valid_map` is NOT enforced by the kernel writer. The writer
//!   guarantees only "at most one extent" and "`len > 0` for that extent";
//!   for a singleton the pairwise non-overlap clauses are vacuous. The
//!   no-wrap clauses added to `valid_map` below are assumptions the
//!   kernel never checks (procfs.rs:69-99 has no range test), so
//!   Theorems 1-2 are conditional mathematics, not kernel guarantees.
//! - Buffer parsing (UTF-8, field count, `u32` parses, procfs.rs:70-81),
//!   permissions, and `setgroups` are outside the model; the writer model
//!   takes an already-parsed `(inside, outside, len)` triple.
//! - `resolve_uid` is only specified by theorems for maps of length <= 1
//!   (the writer-reachable states). For length > 1 the kernel loop scans
//!   further extents (ns.rs:91-95); this spec fn returns `OVERFLOW_ID`
//!   there as an out-of-domain placeholder and no theorem covers it.
//! - Wrap divergence: the kernel evaluates `outside + len` in `u32`
//!   (ns.rs:92), which wraps for extents with `outside + len > u32::MAX`;
//!   `extent_matches_kuid` here uses mathematical integers. The
//!   singleton resolve theorems therefore require the no-wrap bound.
//!   The result addition is modelled modulo 2^32 (`as u32` cast), matching
//!   release-mode wrapping `u32` arithmetic in ns.rs:93.
//! - Only the kuid -> uid direction is modelled. `unmap_uid`
//!   (ns.rs:100-111) and the gid pair (:114-138) have the identical shape
//!   but are not modelled.

use vstd::prelude::*;

verus! {

pub const OVERFLOW_ID: u32 = 65534;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct IdExtent {
    pub inside: u32,
    pub outside: u32,
    pub len: u32,
}

/// Specification of a valid id map: extents are non-overlapping on both
/// the inside and outside sides, every extent has `len > 0`, and neither
/// side wraps `u32` (`inside + len` / `outside + len` fit in `u32` when
/// computed over the integers). The no-wrap clauses are NOT enforced by
/// the kernel writer — see the module header.
pub open spec fn valid_map(map: Seq<IdExtent>) -> bool {
    (forall|i: int, j: int| 0 <= i < j < map.len() ==> #[trigger] map[i] != #[trigger] map[j] &&
        ((map[i].inside + map[i].len <= map[j].inside) || (map[j].inside + map[j].len <= map[i].inside)) &&
        ((map[i].outside + map[i].len <= map[j].outside) || (map[j].outside + map[j].len <= map[i].outside)))
    && (forall|i: int| 0 <= i < map.len() ==> #[trigger] map[i].len > 0
        && (map[i].inside as int + map[i].len as int <= u32::MAX as int)
        && (map[i].outside as int + map[i].len as int <= u32::MAX as int))
}

/// Helper spec: check if an extent matches a kuid (integer arithmetic;
/// see the wrap-divergence note in the module header).
pub open spec fn extent_matches_kuid(e: IdExtent, kuid: u32) -> bool {
    e.outside <= kuid && kuid < e.outside + e.len
}

/// Theorem 1: map is functional — for any valid map, at most one extent matches any given kuid.
pub proof fn map_uid_functional(map: Seq<IdExtent>, kuid: u32)
    requires
        valid_map(map),
    ensures
        forall|i: int, j: int|
            0 <= i < map.len() && 0 <= j < map.len() &&
            extent_matches_kuid(#[trigger] map[i], kuid) &&
            extent_matches_kuid(#[trigger] map[j], kuid)
            ==> i == j,
{
    assert forall|i: int, j: int|
        0 <= i < map.len() && 0 <= j < map.len() &&
        extent_matches_kuid(map[i], kuid) &&
        extent_matches_kuid(map[j], kuid)
        implies i == j
    by {
        if i < j {
            assert((map[i].outside + map[i].len <= map[j].outside) || (map[j].outside + map[j].len <= map[i].outside));
            assert(false);
        } else if j < i {
            assert((map[j].outside + map[j].len <= map[i].outside) || (map[i].outside + map[i].len <= map[j].outside));
            assert(false);
        }
    }
}

/// Theorem 2: Inside uniqueness — for any valid map, at most one extent matches any inside id.
pub proof fn map_uid_inside_unique(map: Seq<IdExtent>, inside_id: u32)
    requires
        valid_map(map),
    ensures
        forall|i: int, j: int|
            0 <= i < map.len() && 0 <= j < map.len() &&
            (#[trigger] map[i].inside <= inside_id && inside_id < map[i].inside + map[i].len) &&
            (#[trigger] map[j].inside <= inside_id && inside_id < map[j].inside + map[j].len)
            ==> i == j,
{
    assert forall|i: int, j: int|
        0 <= i < map.len() && 0 <= j < map.len() &&
        (map[i].inside <= inside_id && inside_id < map[i].inside + map[i].len) &&
        (map[j].inside <= inside_id && inside_id < map[j].inside + map[j].len)
        implies i == j
    by {
        if i < j {
            assert((map[i].inside + map[i].len <= map[j].inside) || (map[j].inside + map[j].len <= map[i].inside));
            assert(false);
        } else if j < i {
            assert((map[j].inside + map[j].len <= map[i].inside) || (map[i].inside + map[i].len <= map[j].inside));
            assert(false);
        }
    }
}

/// Theorem 3 (writer model): one-shot, single-extent `write_id_map`
/// semantics for an already-parsed triple, mirroring procfs.rs:83-99
/// (parsing and its EINVAL cases at :70-81 are modelled out — see the
/// module header). Returns `(success, resulting_map_len)`; on failure
/// the errno is always EINVAL (`res.0 == false`).
pub fn write_id_map_model(map_len: usize, len: u32) -> (res: (bool, usize))
    ensures
        res.0 ==> res.1 == 1 && len > 0 && map_len == 0,
        !res.0 ==> res.1 == map_len,
        map_len == 0 && len > 0 ==> res.0 && res.1 == 1,
        len == 0 ==> !res.0,
        map_len > 0 ==> !res.0,
{
    if len == 0 {
        (false, map_len)
    } else if map_len != 0 {
        (false, map_len)
    } else {
        (true, 1)
    }
}

/// Resolve a kuid through a writer-reachable map (length <= 1), encoding
/// the actual `map_uid` code (ns.rs:88-96): empty map is identity, a
/// matching singleton maps, a non-matching singleton overflows. For
/// length > 1 this returns `OVERFLOW_ID` as an out-of-domain placeholder
/// (the kernel would scan further extents); no theorem covers that case.
/// The mapped value is computed modulo 2^32, matching the kernel's `u32`
/// addition in release mode (ns.rs:93).
pub open spec fn resolve_uid(map: Seq<IdExtent>, kuid: u32) -> u32 {
    if map.len() == 0 {
        kuid
    } else if map.len() == 1 && extent_matches_kuid(map[0], kuid) {
        ((map[0].inside as int + (kuid as int - map[0].outside as int)) as u32)
    } else {
        OVERFLOW_ID
    }
}

/// Theorem 4a: an empty map is the identity — for the root namespace AND
/// for a fresh child namespace, matching the actual code at ns.rs:88-90
/// (not `new_child`'s comment at ns.rs:71).
pub proof fn map_uid_identity(map: Seq<IdExtent>, kuid: u32)
    requires
        map.len() == 0,
    ensures
        resolve_uid(map, kuid) == kuid,
{
}

/// Theorem 4b: a singleton extent that matches the kuid maps it to
/// `inside + (kuid - outside)` (mod 2^32). The no-wrap precondition
/// excludes the kernel's wrapping `u32` range test (ns.rs:92) for
/// extents with `outside + len > u32::MAX`, which the writer accepts
/// but this model does not cover.
pub proof fn map_uid_singleton_matched(map: Seq<IdExtent>, kuid: u32)
    requires
        map.len() == 1,
        extent_matches_kuid(map[0], kuid),
        map[0].outside as int + map[0].len as int <= u32::MAX as int,
    ensures
        resolve_uid(map, kuid) == ((map[0].inside as int + (kuid as int - map[0].outside as int)) as u32),
{
}

/// Theorem 4c: a singleton extent that does not match the kuid resolves
/// to `OVERFLOW_ID` (ns.rs:96). Same no-wrap precondition as Theorem 4b.
pub proof fn map_uid_singleton_unmatched_overflow(map: Seq<IdExtent>, kuid: u32)
    requires
        map.len() == 1,
        !extent_matches_kuid(map[0], kuid),
        map[0].outside as int + map[0].len as int <= u32::MAX as int,
    ensures
        resolve_uid(map, kuid) == OVERFLOW_ID,
{
}

fn main() {
    // Entry point for Verus
}

} // verus!
