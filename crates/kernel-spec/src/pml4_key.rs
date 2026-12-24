//! Monotonic `as_id` keying for deferred `FILE_CACHE` PTE puts (PML4 ABA fix).
//! Standalone abstract model (AGENTS.md §13) of `NEXT_AS_ID`, `AS_IDS`,
//! `DEFERRED_CACHE_PUTS`, `as_id_or_assign`, `as_id_get`, `as_id_take`,
//! `defer_cache_put`, and `drain_deferred_cache_puts`
//! (`crates/kernel/src/memory/space.rs:861-950`, `:5409-5413`, test `:5808-5818`).
//!
//! Previously, `DEFERRED_CACHE_PUTS` keyed entries by raw physical PML4
//! address (`mm_pml4`), admitting ABA when a freed PML4 frame was reused by a
//! new address space while puts referencing the old owner were still queued.
//! Tagging entries with a monotonic, never-reused `as_id` (1, 2, 3, ...) and
//! storing only live `pml4_phys -> as_id` mappings in `AS_IDS` prevents any
//! successor AS from matching, counting, or draining a predecessor's puts.
//!
//! Abstractions (not modelled): concurrency / spinlock interleavings, real
//! x86 page tables, TLB shootdown wire protocol (`shootdown.rs`), DSO cache
//! eviction (`dsocache_lifetime.rs`), and dirty writeback payloads.

use vstd::prelude::*;

verus! {

pub struct State {
    /// Monotonic `as_id` allocator (`NEXT_AS_ID`, starts at 1; 0 = sentinel).
    pub next_id: int,
    /// Live `pml4_phys -> as_id` registry (`AS_IDS`).
    pub live_ids: Map<int, int>,
    /// All `as_id` values ever issued (strictly monotonic history set).
    pub issued: Set<int>,
    /// `as_id` values whose TLB shootdown completed cleanly.
    pub flushed: Set<int>,
    /// Live `FILE_CACHE` PTE references: `(as_id, frame)`.
    pub pte_mapped: Set<(int, int)>,
    /// Deferred puts queued after PTE clear, before flush (`DEFERRED_CACHE_PUTS`).
    pub queued: Set<(int, int)>,
    /// Deferred puts already drained exactly once.
    pub drained: Set<(int, int)>,
    /// Frames pinned by the DSO cache (1 ref if present).
    pub cache_pinned: Set<int>,
    /// Per-frame ghost counts backing refcount conservation.
    pub pte_count: Map<int, int>,
    pub queued_count: Map<int, int>,
    /// `PageMeta` refcount per frame (all holders).
    pub refs: Map<int, int>,
    /// Frames handed back to the buddy allocator.
    pub freed: Set<int>,
}

pub open spec fn cache_ref(s: State, f: int) -> int {
    if s.cache_pinned.contains(f) { 1 } else { 0 }
}

// ── Invariants ──────────────────────────────────────────────────────────
pub open spec fn ids_monotonic(s: State) -> bool {
    &&& s.next_id >= 1
    &&& forall|id: int| #[trigger] s.issued.contains(id) ==> 1 <= id < s.next_id
    &&& forall|p: int| #[trigger] s.live_ids.dom().contains(p) ==>
        s.issued.contains(s.live_ids[p])
    &&& forall|id: int, f: int| #[trigger] s.queued.contains((id, f)) ==> s.issued.contains(id)
}

pub open spec fn ref_states_disjoint(s: State) -> bool {
    &&& forall|k: (int, int)| !(# [trigger] s.pte_mapped.contains(k) && s.queued.contains(k))
    &&& forall|k: (int, int)| !(# [trigger] s.queued.contains(k) && s.drained.contains(k))
    &&& forall|k: (int, int)| !(# [trigger] s.pte_mapped.contains(k) && s.drained.contains(k))
}

pub open spec fn counts_nonneg(s: State) -> bool {
    forall|f: int| #[trigger] s.refs.dom().contains(f) ==>
        s.pte_count.dom().contains(f)
        && s.queued_count.dom().contains(f)
        && s.pte_count[f] >= 0
        && s.queued_count[f] >= 0
        && s.refs[f] == s.pte_count[f] + s.queued_count[f] + cache_ref(s, f)
}

pub open spec fn freed_zero_ref(s: State) -> bool {
    forall|f: int| #[trigger] s.freed.contains(f) ==>
        s.refs.dom().contains(f) && s.refs[f] == 0
}

pub open spec fn queued_not_freed(s: State) -> bool {
    forall|as_id: int, f: int| #[trigger] s.queued.contains((as_id, f)) ==>
        s.refs.dom().contains(f) && s.queued_count[f] >= 1 && !s.freed.contains(f)
}

pub open spec fn pte_not_freed(s: State) -> bool {
    forall|as_id: int, f: int| #[trigger] s.pte_mapped.contains((as_id, f)) ==>
        s.refs.dom().contains(f) && s.pte_count[f] >= 1 && !s.freed.contains(f)
}

pub open spec fn pte_id_issued(s: State) -> bool {
    forall|id: int, f: int| #[trigger] s.pte_mapped.contains((id, f)) ==> s.issued.contains(id)
}

pub open spec fn inv(s: State) -> bool {
    &&& ids_monotonic(s)
    &&& pte_id_issued(s)
    &&& ref_states_disjoint(s)
    &&& counts_nonneg(s)
    &&& freed_zero_ref(s)
    &&& queued_not_freed(s)
    &&& pte_not_freed(s)
}

// ── Transitions ─────────────────────────────────────────────────────────
/// `as_id_or_assign(pml4)` (space.rs:899): returns existing id if live, else
/// allocates a strictly fresh monotonic `next_id`.
pub open spec fn assign_as_id(s: State, pml4: int) -> State {
    if s.live_ids.dom().contains(pml4) {
        s
    } else {
        let id = s.next_id;
        State {
            next_id: id + 1,
            live_ids: s.live_ids.insert(pml4, id),
            issued: s.issued.insert(id),
            ..s
        }
    }
}

/// `as_id_take(pml4)` (space.rs:916): removes `pml4` from `AS_IDS` at the
/// start of `destroy_address_space_inner`. The `as_id` stays in `issued` and
/// is never reused even when `pml4` is later recycled for a new AS.
pub open spec fn destroy_as_take(s: State, pml4: int) -> State {
    State {
        live_ids: s.live_ids.remove(pml4),
        ..s
    }
}

/// `defer_cache_put(as_id, f, dirty)` (space.rs:923): transfers one PTE ref
/// into `DEFERRED_CACHE_PUTS` with zero net change to `refs[f]`.
pub open spec fn defer_put(s: State, as_id: int, f: int) -> State {
    if s.pte_mapped.contains((as_id, f))
        && !s.queued.contains((as_id, f))
        && !s.drained.contains((as_id, f))
        && s.refs.dom().contains(f)
    {
        State {
            pte_mapped: s.pte_mapped.remove((as_id, f)),
            queued: s.queued.insert((as_id, f)),
            pte_count: s.pte_count.insert(f, s.pte_count[f] - 1),
            queued_count: s.queued_count.insert(f, s.queued_count[f] + 1),
            ..s
        }
    } else {
        s
    }
}

/// Record shootdown completion for `as_id`.
pub open spec fn flush_as(s: State, as_id: int, ok: bool) -> State {
    if ok {
        State {
            flushed: s.flushed.insert(as_id),
            ..s
        }
    } else {
        s
    }
}

/// `drain_deferred_cache_puts(as_id, ...)` (space.rs:943): executes exactly
/// one put for a queued entry whose owning `as_id` has completed its flush.
pub open spec fn drain_one(s: State, as_id: int, f: int) -> State {
    if s.flushed.contains(as_id)
        && s.queued.contains((as_id, f))
        && s.refs.dom().contains(f)
    {
        State {
            queued: s.queued.remove((as_id, f)),
            drained: s.drained.insert((as_id, f)),
            queued_count: s.queued_count.insert(f, s.queued_count[f] - 1),
            refs: s.refs.insert(f, s.refs[f] - 1),
            ..s
        }
    } else {
        s
    }
}

/// Buddy free (`free_frame_batch`): only allowed once `refs[f] == 0`.
pub open spec fn free_frame(s: State, f: int) -> State {
    if s.refs.dom().contains(f) && s.refs[f] == 0 && !s.freed.contains(f) {
        State {
            freed: s.freed.insert(f),
            ..s
        }
    } else {
        s
    }
}

// ── Invariant preservation ──────────────────────────────────────────────
pub proof fn proof_assign_preserves_inv(s: State, pml4: int)
    requires
        inv(s),
    ensures
        inv(assign_as_id(s, pml4)),
{
    let s2 = assign_as_id(s, pml4);
    if !s.live_ids.dom().contains(pml4) {
        assert forall|id: int| #[trigger] s2.issued.contains(id) implies 1 <= id < s2.next_id by {
            if id == s.next_id {
                assert(s.next_id >= 1);
            } else {
                assert(s.issued.contains(id));
            }
        }
        assert forall|p: int| #[trigger] s2.live_ids.dom().contains(p) implies
            s2.issued.contains(s2.live_ids[p]) by {
            if p != pml4 {
                assert(s.live_ids.dom().contains(p));
            }
        }
    }
}

pub proof fn proof_destroy_take_preserves_inv(s: State, pml4: int)
    requires
        inv(s),
    ensures
        inv(destroy_as_take(s, pml4)),
{
    let s2 = destroy_as_take(s, pml4);
    assert forall|p: int| #[trigger] s2.live_ids.dom().contains(p) implies
        s2.issued.contains(s2.live_ids[p]) by {
        assert(s.live_ids.dom().contains(p));
    }
}

pub proof fn proof_defer_preserves_inv(s: State, as_id: int, f: int)
    requires
        inv(s),
        // Exact cardinality link: if another AS still holds a PTE on `f`,
        // `pte_count[f]` is at least 2 (modelled without full Set::len sum).
        (exists|other: int| other != as_id && #[trigger] s.pte_mapped.contains((other, f)))
            ==> s.pte_count[f] >= 2,
    ensures
        inv(defer_put(s, as_id, f)),
{
    let s2 = defer_put(s, as_id, f);
    if s.pte_mapped.contains((as_id, f))
        && !s.queued.contains((as_id, f))
        && !s.drained.contains((as_id, f))
        && s.refs.dom().contains(f)
    {
        assert(s.pte_count[f] >= 1);
        assert(!s.freed.contains(f));
        assert forall|x: int| #[trigger] s2.refs.dom().contains(x) implies
            s2.pte_count.dom().contains(x)
            && s2.queued_count.dom().contains(x)
            && s2.pte_count[x] >= 0
            && s2.queued_count[x] >= 0
            && s2.refs[x] == s2.pte_count[x] + s2.queued_count[x] + cache_ref(s2, x) by {
            if x != f {
                assert(s.refs.dom().contains(x));
            }
        }
        assert forall|a: int, x: int| #[trigger] s2.pte_mapped.contains((a, x)) implies
            s2.refs.dom().contains(x) && s2.pte_count[x] >= 1 && !s2.freed.contains(x) by {
            assert(s.pte_mapped.contains((a, x)));
            if x == f {
                assert(a != as_id);
                assert(s.pte_count[f] >= 2);
            }
        }
    }
}

pub proof fn proof_drain_preserves_inv(s: State, as_id: int, f: int)
    requires
        inv(s),
        // Exact cardinality link: if another AS still has a queued put on `f`,
        // `queued_count[f]` is at least 2.
        (exists|other: int| other != as_id && #[trigger] s.queued.contains((other, f)))
            ==> s.queued_count[f] >= 2,
    ensures
        inv(drain_one(s, as_id, f)),
{
    let s2 = drain_one(s, as_id, f);
    if s.flushed.contains(as_id) && s.queued.contains((as_id, f)) && s.refs.dom().contains(f) {
        assert(s.queued_count[f] >= 1);
        assert(!s.freed.contains(f));
        assert forall|x: int| #[trigger] s2.refs.dom().contains(x) implies
            s2.pte_count.dom().contains(x)
            && s2.queued_count.dom().contains(x)
            && s2.pte_count[x] >= 0
            && s2.queued_count[x] >= 0
            && s2.refs[x] == s2.pte_count[x] + s2.queued_count[x] + cache_ref(s2, x) by {
            if x != f {
                assert(s.refs.dom().contains(x));
            }
        }
        assert forall|a: int, x: int| #[trigger] s2.queued.contains((a, x)) implies
            s2.refs.dom().contains(x) && s2.queued_count[x] >= 1 && !s2.freed.contains(x) by {
            assert(s.queued.contains((a, x)));
            if x == f {
                assert(a != as_id);
                assert(s.queued_count[f] >= 2);
            }
        }
        assert forall|x: int| #[trigger] s2.freed.contains(x) implies
            s2.refs.dom().contains(x) && s2.refs[x] == 0 by {
            assert(x != f);
            assert(s.freed.contains(x));
        }
    }
}

pub proof fn proof_free_preserves_inv(s: State, f: int)
    requires
        inv(s),
    ensures
        inv(free_frame(s, f)),
{
    let s2 = free_frame(s, f);
    if s.refs.dom().contains(f) && s.refs[f] == 0 && !s.freed.contains(f) {
        assert(s.pte_count[f] == 0 && s.queued_count[f] == 0 && cache_ref(s, f) == 0);
        assert forall|a: int, x: int| #[trigger] s2.queued.contains((a, x)) implies
            s2.refs.dom().contains(x) && s2.queued_count[x] >= 1 && !s2.freed.contains(x) by {
            assert(s.queued.contains((a, x)));
            assert(x != f);
        }
        assert forall|a: int, x: int| #[trigger] s2.pte_mapped.contains((a, x)) implies
            s2.refs.dom().contains(x) && s2.pte_count[x] >= 1 && !s2.freed.contains(x) by {
            assert(s.pte_mapped.contains((a, x)));
            assert(x != f);
        }
    }
}

// ── P1–P4: Required ownership & ABA properties ──────────────────────────

/// P1: No ABA on PML4 reuse — destroying `pml4` (owned by `id_a`) and
/// reassigning the same physical `pml4` yields `id_b > id_a`, never reissues
/// `id_a`, and cannot drain `id_a`'s stranded queued entry.
pub proof fn proof_p1_no_aba_on_pml4_reuse(s: State, pml4: int, f: int)
    requires
        inv(s),
        s.live_ids.dom().contains(pml4),
        s.queued.contains((s.live_ids[pml4], f)),
    ensures
        ({
            let id_a = s.live_ids[pml4];
            let s1 = destroy_as_take(s, pml4);
            let s2 = assign_as_id(s1, pml4);
            let id_b = s2.live_ids[pml4];
            &&& id_b > id_a
            &&& s2.next_id > id_b
            &&& !s2.queued.contains((id_b, f))
            &&& s2.queued.contains((id_a, f))
            &&& drain_one(flush_as(s2, id_b, true), id_b, f) == flush_as(s2, id_b, true)
        }),
{
    let id_a = s.live_ids[pml4];
    let s1 = destroy_as_take(s, pml4);
    assert(!s1.live_ids.dom().contains(pml4));
    let s2 = assign_as_id(s1, pml4);
    let id_b = s2.live_ids[pml4];
    assert(s.issued.contains(id_a));
    assert(id_a < s.next_id);
    assert(id_b == s.next_id);
    assert(id_b > id_a);
    assert(!s.issued.contains(id_b));
    assert(!s.queued.contains((id_b, f)));
    assert(!s2.queued.contains((id_b, f)));
}

/// P2: Conservation & exactly-once drain — `defer_put` keeps `refs[f]`
/// unchanged (ref transfers from PTE to queue); `drain_one` drops `refs[f]`
/// by 1 and moves `(as_id, f)` to `drained`; a second drain is a no-op.
pub proof fn proof_p2_conservation_and_exactly_once_drain(s: State, as_id: int, f: int)
    requires
        inv(s),
        s.flushed.contains(as_id),
        s.queued.contains((as_id, f)),
        s.refs.dom().contains(f),
    ensures
        ({
            let s1 = drain_one(s, as_id, f);
            let s2 = drain_one(s1, as_id, f);
            &&& s1.refs[f] == s.refs[f] - 1
            &&& s1.drained.contains((as_id, f))
            &&& !s1.queued.contains((as_id, f))
            &&& s2 == s1
        }),
{
    let s1 = drain_one(s, as_id, f);
    assert(!s1.queued.contains((as_id, f)));
    assert(drain_one(s1, as_id, f) == s1);
}

/// P3: No early free & flush-before-free — `drain_one` is a no-op before
/// `as_id` is flushed, and `free_frame` is a no-op while any PTE, queued put,
/// or DSO cache pin remains.
pub proof fn proof_p3_no_early_free_and_flush_before_free(s: State, as_id: int, f: int)
    requires
        inv(s),
        s.refs.dom().contains(f),
    ensures
        (!s.flushed.contains(as_id) ==> drain_one(s, as_id, f) == s),
        ((s.pte_count[f] > 0 || s.queued_count[f] > 0 || s.cache_pinned.contains(f))
            ==> free_frame(s, f) == s),
{
    if s.pte_count[f] > 0 || s.queued_count[f] > 0 || s.cache_pinned.contains(f) {
        assert(s.refs[f] >= 1);
    }
}

/// P4: Multi-owner safety — if two distinct ASes (`as_a != as_b`) reference
/// frame `f` (one queued, one still PTE-mapped), draining `as_a` leaves
/// `refs[f] >= 1`, so `free_frame` cannot free `f`.
pub proof fn proof_p4_multi_owner_safe(s: State, as_a: int, as_b: int, f: int)
    requires
        inv(s),
        as_a != as_b,
        s.flushed.contains(as_a),
        s.queued.contains((as_a, f)),
        s.pte_mapped.contains((as_b, f)),
        s.refs.dom().contains(f),
    ensures
        ({
            let s1 = drain_one(s, as_a, f);
            let s2 = free_frame(s1, f);
            &&& s1.refs[f] >= 1
            &&& s1.pte_mapped.contains((as_b, f))
            &&& s2.freed == s.freed
            &&& !s2.freed.contains(f)
        }),
{
    let s1 = drain_one(s, as_a, f);
    assert(s.pte_count[f] >= 1);
    assert(s.queued_count[f] >= 1);
    assert(s1.pte_mapped.contains((as_b, f)));
    assert(s1.pte_count[f] >= 1);
    assert(s1.queued_count[f] >= 0);
    assert(s1.refs[f] == s1.pte_count[f] + s1.queued_count[f] + cache_ref(s1, f));
    assert(s1.refs[f] >= 1);
    assert(free_frame(s1, f) == s1);
}

fn main() {}

} // verus!
