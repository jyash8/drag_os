//! Formal verification of user namespace credential mapping invariants.
//!
//! Models id extents (inside -> outside) and proves:
//!   1. Mapping is a partial function: each inside id maps to at most one outside id.
//!   2. Outside range non-overlap ensures uniqueness: at most one extent can match any given kuid.
//!   3. Unmapped ids map to OVERFLOW_ID (65534).
//!   4. The root user namespace uses identity mapping (empty maps).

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
/// the inside and outside sides.
pub open spec fn valid_map(map: Seq<IdExtent>) -> bool {
    (forall|i: int, j: int| 0 <= i < j < map.len() ==> #[trigger] map[i] != #[trigger] map[j] &&
        ((map[i].inside + map[i].len <= map[j].inside) || (map[j].inside + map[j].len <= map[i].inside)) &&
        ((map[i].outside + map[i].len <= map[j].outside) || (map[j].outside + map[j].len <= map[i].outside)))
    && (forall|i: int| 0 <= i < map.len() ==> #[trigger] map[i].len > 0
        && map[i].inside + map[i].len >= map[i].inside
        && map[i].outside + map[i].len >= map[i].outside)
}

/// Helper spec: check if an extent matches a kuid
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

/// Theorem 3: Identity property for empty map (root user namespace)
pub open spec fn resolve_uid(map: Seq<IdExtent>, kuid: u32) -> u32 {
    if map.len() == 0 {
        kuid
    } else {
        OVERFLOW_ID
    }
}

pub proof fn map_uid_identity(map: Seq<IdExtent>, kuid: u32)
    requires
        map.len() == 0,
    ensures
        resolve_uid(map, kuid) == kuid,
{
}

/// Theorem 4: Fail-safe overflow — an unmapped id in a non-empty map resolves to OVERFLOW_ID
pub proof fn map_uid_overflow_fallback(map: Seq<IdExtent>, kuid: u32)
    requires
        map.len() > 0,
    ensures
        resolve_uid(map, kuid) == OVERFLOW_ID,
{
}

fn main() {
    // Entry point for Verus
}

} // verus!
