//! Per-CPU page cache (PCP) frame ownership and the claim-first double-free
//! protocol -- the invariant class behind the ffh_v15 double handout (one
//! frame aliased into BOTH the buddy freelist and a PCP list) and the
//! AGENTS.md §16.10 claim-first CAS in `dealloc_pages` / `pcp_free_one` /
//! `pcp_free_huge`.
//!
//! Standalone abstract model (AGENTS.md §13: not compiled or linked against
//! the kernel) of `PageMeta { state, refcount, in_pcp }` ownership in
//! `crates/kernel/src/memory/frame.rs`. A frame is in exactly one of three
//! committed states: live (allocated, `refs >= 1`, `in_pcp = 0`), resident in
//! one CPU's PCP list (`in_pcp = 1`, refs 0, state stays ALLOC --
//! frame.rs:554-559), or free in the buddy (`state = RESERVED`, refs 0,
//! `in_pcp = 0`). The PCP list is `holder: frame -> CPU` (a function, so two
//! lists can never hold one frame); the buddy list is a frame set.
//!
//! Proved: `pcp_free` (CAS 0->1, then validate, refs := 0, push) preserves
//! `inv`; `buddy_fixed` (CAS 0->1, validate, state := RESERVED, refs := 0,
//! release the claim, push) preserves `inv`; after either claim the other
//! path's claim cannot win and its operation is the identity -- the two free
//! paths are single-winner (frame.rs:1915-1943, :2261-2280); `pcp_alloc`
//! (refs := 1 BEFORE in_pcp := 0, frame.rs:2062-2070) and `pcp_drain`
//! (frame.rs:1794-1801) preserve `inv`; `put_page` on a resident frame is a
//! no-op (it would wrap refs 0 -> u32::MAX, frame.rs:346-350); and the
//! pre-fix validate-first buddy ordering aliases one frame into BOTH lists --
//! `inv` is refuted on that trace (the ffh_v15 witness).
//!
//! Not modelled: list array storage and per-CPU indexing, the 512-page
//! order-9 claim loop (`block_claimed` is a hypothesis in the cross-path
//! exclusion lemma; huge-block alignment/disjointness is not proved), the
//! two-phase PCP/FRAME lock discipline (operations are atomic), the initrd
//! adopt range, the diag quarantine, refcount overflow (u32 wrap), and real
//! concurrency (interleavings are explicit traces, one op at a time).

use vstd::prelude::*;

verus! {

// ── PageMeta.state classes ─────────────────────────────────────────────
pub spec const ST_ALLOC: int = 0; // META_ALLOC: live, PCP-resident, or claimed
pub spec const ST_FREE: int = 1;  // META_RESERVED: on a buddy free list

/// PCP_HUGE_PAGES: pages of one order-9 (2 MiB) block.
pub spec const HUGE_PAGES: int = 512;

pub struct State {
    /// Order-0 PCP residency: frame -> owning CPU (absent = not resident).
    /// A function, so a frame is on at most one CPU's list by construction.
    pub holder: Map<int, int>,
    /// Buddy free-list contents (frame granular, any order).
    pub buddy: Set<int>,
    /// PageMeta.in_pcp: the atomic claimed byte.
    pub in_pcp: Map<int, int>,
    /// PageMeta.refcount: all holders (buddy owner + PTEs + cache + PCP).
    pub rc: Map<int, int>,
    /// PageMeta.state.
    pub st: Map<int, int>,
}

// ── Derived predicates ─────────────────────────────────────────────────
pub open spec fn resident(s: State, f: int) -> bool {
    s.holder.dom().contains(f)
}

// ── Invariants (hold in every reachable state) ──────────────────────────
/// A resident frame is claimed, at refs 0, still ALLOC, and not in the buddy.
pub open spec fn pcp_owned(s: State) -> bool {
    forall|f: int| #[trigger] s.holder.dom().contains(f) ==>
        s.in_pcp.dom().contains(f) && s.in_pcp[f] == 1
        && s.rc.dom().contains(f) && s.rc[f] == 0
        && s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && !s.buddy.contains(f)
}

/// A buddy-free frame is unclaimed, at refs 0, RESERVED, and on no PCP list.
pub open spec fn buddy_owned(s: State) -> bool {
    forall|f: int| #[trigger] s.buddy.contains(f) ==>
        s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.rc.dom().contains(f) && s.rc[f] == 0
        && s.st.dom().contains(f) && s.st[f] == ST_FREE
        && !s.holder.dom().contains(f)
}

/// A frame with a live reference is unclaimed, ALLOC, and owned by nobody else.
pub open spec fn live_refs(s: State) -> bool {
    forall|f: int| #[trigger] s.rc.dom().contains(f) && s.rc[f] >= 1 ==>
        s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && !s.buddy.contains(f)
        && !s.holder.dom().contains(f)
}

pub open spec fn inv(s: State) -> bool {
    &&& pcp_owned(s)
    &&& buddy_owned(s)
    &&& live_refs(s)
}

/// The 512 pages of a huge-resident order-9 block: all claimed by the block,
/// refs 0, ALLOC, on no order-0 PCP list and not buddy-free. Established by
/// `pcp_free_huge`'s per-page claim loop (frame.rs:2479-2513); the loop is not
/// modelled, the predicate is the post-condition the later paths rely on.
pub open spec fn block_claimed(s: State, base: int) -> bool {
    forall|i: int| 0 <= i < HUGE_PAGES ==>
        #[trigger] s.in_pcp.dom().contains(base + i)
        && s.in_pcp[base + i] == 1
        && s.rc.dom().contains(base + i) && s.rc[base + i] == 0
        && s.st.dom().contains(base + i) && s.st[base + i] == ST_ALLOC
        && !s.buddy.contains(base + i)
        && !s.holder.dom().contains(base + i)
}

// ── Operations ─────────────────────────────────────────────────────────
/// `pcp_free_one` / `pcp_free_huge` per page (frame.rs:2272-2297): CAS
/// in_pcp 0->1 FIRST, then validate state/refs, then refs := 0 and push.
/// The validation failure arm panics in the kernel (terminal); it is modelled
/// as the identity.
pub open spec fn pcp_free(s: State, c: int, f: int) -> State {
    if s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.rc.dom().contains(f) && s.rc[f] <= 1
        && !s.buddy.contains(f)
    {
        State {
            holder: s.holder.insert(f, c),
            buddy: s.buddy,
            in_pcp: s.in_pcp.insert(f, 1),
            rc: s.rc.insert(f, 0),
            st: s.st,
        }
    } else {
        s
    }
}

/// `dealloc_pages` (frame.rs:1913-1997) with the claim-first protocol: CAS
/// in_pcp 0->1, validate, state := RESERVED, refs := 0, release the claim
/// (in_pcp := 0), push to the buddy. Net effect of the atomic section.
pub open spec fn buddy_fixed(s: State, f: int) -> State {
    if s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.rc.dom().contains(f) && s.rc[f] <= 1
        && !s.holder.dom().contains(f)
    {
        State {
            holder: s.holder,
            buddy: s.buddy.insert(f),
            in_pcp: s.in_pcp,
            rc: s.rc.insert(f, 0),
            st: s.st.insert(f, ST_FREE),
        }
    } else {
        s
    }
}

/// PRE-FIX shape (witness only): the buddy path checked `in_pcp` with a plain
/// read, then committed after the PCP side won its CAS. `snap_*` are the
/// values that read observed; the commit re-checks nothing current.
pub open spec fn buddy_stale(s: State, f: int, snap_in_pcp: int, snap_st: int, snap_rc: int) -> State {
    if snap_in_pcp == 0 && snap_st == ST_ALLOC && snap_rc <= 1 {
        State {
            holder: s.holder,
            buddy: s.buddy.insert(f),
            in_pcp: s.in_pcp,
            rc: s.rc.insert(f, 0),
            st: s.st.insert(f, ST_FREE),
        }
    } else {
        s
    }
}

/// `pcp_pop_one` / `pcp_pop_huge` (frame.rs:2033-2092): hand out the sole owner
/// reference. refs := 1 BEFORE in_pcp := 0 (no refs-0/in_pcp-0 window).
pub open spec fn pcp_alloc(s: State, f: int) -> State {
    if s.holder.dom().contains(f) {
        State {
            holder: s.holder.remove(f),
            in_pcp: s.in_pcp.insert(f, 0),
            rc: s.rc.insert(f, 1),
            ..s
        }
    } else {
        s
    }
}

/// `drain_order0_to_buddy` -> `buddy_drain_one` (frame.rs:1794-1801): clear
/// residency and hand the page to the buddy as a free block.
pub open spec fn pcp_drain(s: State, f: int) -> State {
    if s.holder.dom().contains(f) {
        State {
            holder: s.holder.remove(f),
            buddy: s.buddy.insert(f),
            in_pcp: s.in_pcp.insert(f, 0),
            rc: s.rc.insert(f, 0),
            st: s.st.insert(f, ST_FREE),
        }
    } else {
        s
    }
}

/// `put_page` (frame.rs:339-367): non-ALLOC and PCP-resident frames carry no
/// live reference to drop and are ignored; otherwise decrement-if-positive.
/// Frames without a PageMeta `in_pcp` entry are outside the model's coverage
/// (an untracked frame is ignored, exactly as a beyond-coverage kernel frame
/// has no PageMeta at all).
pub open spec fn put_page(s: State, f: int) -> State {
    if s.in_pcp.dom().contains(f) && s.in_pcp[f] != 0 {
        s
    } else if s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.rc.dom().contains(f) && s.rc[f] >= 1
    {
        State { rc: s.rc.insert(f, s.rc[f] - 1), ..s }
    } else {
        s
    }
}

// ── Lemmas ─────────────────────────────────────────────────────────────
proof fn lemma_resident_claimed(s: State, f: int)
    requires inv(s), s.holder.dom().contains(f)
    ensures s.in_pcp.dom().contains(f), s.in_pcp[f] == 1, s.rc[f] == 0,
        s.st[f] == ST_ALLOC, !s.buddy.contains(f)
{
    assert(pcp_owned(s));
}

proof fn lemma_unclaimed_not_resident(s: State, f: int)
    requires inv(s), !(s.in_pcp.dom().contains(f) && s.in_pcp[f] != 0)
    ensures !s.holder.dom().contains(f)
{
    if s.holder.dom().contains(f) {
        assert(pcp_owned(s));
        assert(s.in_pcp.dom().contains(f) && s.in_pcp[f] == 1);
    }
}

proof fn lemma_live_not_resident(s: State, f: int)
    requires inv(s), s.rc.dom().contains(f), s.rc[f] >= 1
    ensures !s.holder.dom().contains(f), !s.buddy.contains(f)
{
    assert(live_refs(s));
}

/// A resident frame cannot be handed to either free path a second time: the
/// claim byte blocks both (the double-free guard).
proof fn resident_blocks_free(s: State, c: int, f: int)
    requires inv(s), s.holder.dom().contains(f)
    ensures pcp_free(s, c, f) == s, buddy_fixed(s, f) == s
{
    lemma_resident_claimed(s, f);
    assert(!(s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0));
    assert(pcp_free(s, c, f) == s);
    assert(!(s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.rc.dom().contains(f) && s.rc[f] <= 1
        && !s.holder.dom().contains(f)));
    assert(buddy_fixed(s, f) == s);
}

// ── Preservation ──────────────────────────────────────────────────────
proof fn pcp_free_preserves(s: State, c: int, f: int)
    requires inv(s)
    ensures inv(pcp_free(s, c, f))
{
    if s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.rc.dom().contains(f) && s.rc[f] <= 1
        && !s.buddy.contains(f)
    {
        let s2 = pcp_free(s, c, f);
        assert(s2.holder == s.holder.insert(f, c));
        assert(s2.in_pcp == s.in_pcp.insert(f, 1));
        assert(s2.rc == s.rc.insert(f, 0));
        assert(s2.buddy == s.buddy && s2.st == s.st);
        // pcp_owned
        assert forall|g: int| #[trigger] s2.holder.dom().contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 1
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && !s2.buddy.contains(g) by {
            assert(s.holder.dom().contains(g) || g == f);
            if g == f {
            } else {
                assert(s.holder.dom().contains(g));
                assert(pcp_owned(s));
                assert(s2.in_pcp[g] == s.in_pcp[g]);
                assert(s2.rc[g] == s.rc[g]);
                assert(s2.st[g] == s.st[g]);
            }
        }
        // buddy_owned
        assert forall|g: int| #[trigger] s2.buddy.contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_FREE
            && !s2.holder.dom().contains(g) by {
            assert(s.buddy.contains(g));
            assert(g != f);
            assert(buddy_owned(s));
            assert(s2.in_pcp[g] == s.in_pcp[g]);
            assert(s2.rc[g] == s.rc[g]);
            assert(s2.holder.dom().contains(g) == s.holder.dom().contains(g));
        }
        // live_refs
        assert forall|g: int| #[trigger] s2.rc.dom().contains(g) && s2.rc[g] >= 1 implies
            s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && !s2.buddy.contains(g) && !s2.holder.dom().contains(g) by {
            assert(s2.rc[g] == (if g == f { 0 } else { s.rc[g] }));
            assert(s2.in_pcp.dom().contains(g) == s.in_pcp.dom().contains(g));
            assert(g != f);
            assert(s.rc.dom().contains(g) && s.rc[g] >= 1);
            assert(live_refs(s));
            assert(s2.in_pcp[g] == s.in_pcp[g]);
            assert(s2.buddy.contains(g) == s.buddy.contains(g));
            assert(s2.holder.dom().contains(g) == s.holder.dom().contains(g));
        }
    } else {
        assert(pcp_free(s, c, f) == s);
    }
}

proof fn buddy_fixed_preserves(s: State, f: int)
    requires inv(s)
    ensures inv(buddy_fixed(s, f))
{
    if s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.rc.dom().contains(f) && s.rc[f] <= 1
        && !s.holder.dom().contains(f)
    {
        let s2 = buddy_fixed(s, f);
        assert(s2.buddy == s.buddy.insert(f));
        assert(s2.rc == s.rc.insert(f, 0));
        assert(s2.st == s.st.insert(f, ST_FREE));
        assert(s2.in_pcp == s.in_pcp && s2.holder == s.holder);
        // pcp_owned: holder unchanged, and g != f for every resident g
        assert forall|g: int| #[trigger] s2.holder.dom().contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 1
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && !s2.buddy.contains(g) by {
            assert(s.holder.dom().contains(g));
            assert(g != f);
            assert(pcp_owned(s));
            assert(s2.in_pcp[g] == s.in_pcp[g]);
            assert(s2.rc[g] == s.rc[g]);
            assert(s2.st[g] == s.st[g]);
            assert(s2.buddy.contains(g) == s.buddy.contains(g));
        }
        // buddy_owned
        assert forall|g: int| #[trigger] s2.buddy.contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_FREE
            && !s2.holder.dom().contains(g) by {
            if g == f {
            } else {
                assert(s.buddy.contains(g));
                assert(buddy_owned(s));
                assert(s2.in_pcp[g] == s.in_pcp[g]);
                assert(s2.rc[g] == s.rc[g]);
                assert(s2.st[g] == s.st[g]);
                assert(s2.holder.dom().contains(g) == s.holder.dom().contains(g));
            }
        }
        // live_refs
        assert forall|g: int| #[trigger] s2.rc.dom().contains(g) && s2.rc[g] >= 1 implies
            s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && !s2.buddy.contains(g) && !s2.holder.dom().contains(g) by {
            assert(s2.rc[g] == (if g == f { 0 } else { s.rc[g] }));
            assert(s2.in_pcp.dom().contains(g) == s.in_pcp.dom().contains(g));
            assert(g != f);
            assert(s.rc.dom().contains(g) && s.rc[g] >= 1);
            assert(live_refs(s));
            assert(s2.in_pcp[g] == s.in_pcp[g]);
            assert(s2.buddy.contains(g) == s.buddy.contains(g));
        }
    } else {
        assert(buddy_fixed(s, f) == s);
    }
}

/// `pcp_alloc`: rc := 1 before in_pcp := 0. Leaves a live frame.
proof fn pcp_alloc_preserves(s: State, f: int)
    requires inv(s)
    ensures inv(pcp_alloc(s, f))
{
    if s.holder.dom().contains(f) {
        let s2 = pcp_alloc(s, f);
        assert(s2.holder == s.holder.remove(f));
        assert(s2.in_pcp == s.in_pcp.insert(f, 0));
        assert(s2.rc == s.rc.insert(f, 1));
        assert(s2.buddy == s.buddy && s2.st == s.st);
        lemma_resident_claimed(s, f);
        // pcp_owned
        assert forall|g: int| #[trigger] s2.holder.dom().contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 1
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && !s2.buddy.contains(g) by {
            assert(s.holder.dom().contains(g));
            assert(g != f);
            assert(pcp_owned(s));
        }
        // buddy_owned
        assert forall|g: int| #[trigger] s2.buddy.contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_FREE
            && !s2.holder.dom().contains(g) by {
            assert(s.buddy.contains(g));
            assert(buddy_owned(s));
            assert(g != f);
        }
        // live_refs
        assert forall|g: int| #[trigger] s2.rc.dom().contains(g) && s2.rc[g] >= 1 implies
            s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && !s2.buddy.contains(g) && !s2.holder.dom().contains(g) by {
            if g == f {
            } else {
                assert(s.rc.dom().contains(g) && s.rc[g] >= 1);
                assert(live_refs(s));
                assert(s2.in_pcp[g] == s.in_pcp[g]);
                assert(s2.holder.dom().contains(g) == s.holder.dom().contains(g));
            }
        }
    } else {
        assert(pcp_alloc(s, f) == s);
    }
}

/// `pcp_drain`: resident -> buddy free.
proof fn pcp_drain_preserves(s: State, f: int)
    requires inv(s)
    ensures inv(pcp_drain(s, f))
{
    if s.holder.dom().contains(f) {
        let s2 = pcp_drain(s, f);
        assert(s2.holder == s.holder.remove(f));
        assert(s2.buddy == s.buddy.insert(f));
        assert(s2.in_pcp == s.in_pcp.insert(f, 0));
        assert(s2.rc == s.rc.insert(f, 0));
        assert(s2.st == s.st.insert(f, ST_FREE));
        lemma_resident_claimed(s, f);
        // pcp_owned
        assert forall|g: int| #[trigger] s2.holder.dom().contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 1
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && !s2.buddy.contains(g) by {
            assert(s.holder.dom().contains(g));
            assert(g != f);
            assert(pcp_owned(s));
            assert(s2.in_pcp[g] == s.in_pcp[g]);
            assert(s2.rc[g] == s.rc[g]);
            assert(s2.st[g] == s.st[g]);
            assert(s2.buddy.contains(g) == s.buddy.contains(g));
        }
        // buddy_owned
        assert forall|g: int| #[trigger] s2.buddy.contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_FREE
            && !s2.holder.dom().contains(g) by {
            if g == f {
            } else {
                assert(s.buddy.contains(g));
                assert(buddy_owned(s));
                assert(s2.in_pcp[g] == s.in_pcp[g]);
                assert(s2.rc[g] == s.rc[g]);
                assert(s2.st[g] == s.st[g]);
                assert(s2.holder.dom().contains(g) == s.holder.dom().contains(g));
            }
        }
        // live_refs
        assert forall|g: int| #[trigger] s2.rc.dom().contains(g) && s2.rc[g] >= 1 implies
            s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && !s2.buddy.contains(g) && !s2.holder.dom().contains(g) by {
            assert(s2.rc[g] == (if g == f { 0 } else { s.rc[g] }));
            assert(s2.in_pcp.dom().contains(g) == s.in_pcp.dom().contains(g));
            assert(g != f);
            assert(s.rc.dom().contains(g) && s.rc[g] >= 1);
            assert(live_refs(s));
            assert(s2.in_pcp[g] == s.in_pcp[g]);
            assert(s2.buddy.contains(g) == s.buddy.contains(g));
        }
    } else {
        assert(pcp_drain(s, f) == s);
    }
}

/// `put_page` cannot wrap a resident frame's refcount (0 -> u32::MAX): the
/// in_pcp guard returns first (frame.rs:346-350).
proof fn put_preserves(s: State, f: int)
    requires inv(s)
    ensures inv(put_page(s, f))
{
    if s.in_pcp.dom().contains(f) && s.in_pcp[f] != 0 {
        assert(put_page(s, f) == s);
    } else if s.in_pcp.dom().contains(f) && s.in_pcp[f] == 0
        && s.st.dom().contains(f) && s.st[f] == ST_ALLOC
        && s.rc.dom().contains(f) && s.rc[f] >= 1
    {
        let s2 = put_page(s, f);
        assert(s2.rc == s.rc.insert(f, s.rc[f] - 1));
        assert(s2.in_pcp == s.in_pcp && s2.holder == s.holder
            && s2.buddy == s.buddy && s2.st == s.st);
        lemma_unclaimed_not_resident(s, f);
        // pcp_owned: g != f for residents (in_pcp[f] is 0 here)
        assert forall|g: int| #[trigger] s2.holder.dom().contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 1
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && !s2.buddy.contains(g) by {
            assert(s.holder.dom().contains(g));
            assert(g != f);
            assert(pcp_owned(s));
            assert(s2.rc[g] == s.rc[g]);
        }
        // buddy_owned
        assert forall|g: int| #[trigger] s2.buddy.contains(g) implies
            s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && s2.rc.dom().contains(g) && s2.rc[g] == 0
            && s2.st.dom().contains(g) && s2.st[g] == ST_FREE
            && !s2.holder.dom().contains(g) by {
            assert(s.buddy.contains(g));
            assert(buddy_owned(s));
            assert(g != f);
            assert(s2.rc[g] == s.rc[g]);
        }
        // live_refs
        assert forall|g: int| #[trigger] s2.rc.dom().contains(g) && s2.rc[g] >= 1 implies
            s2.st.dom().contains(g) && s2.st[g] == ST_ALLOC
            && s2.in_pcp.dom().contains(g) && s2.in_pcp[g] == 0
            && !s2.buddy.contains(g) && !s2.holder.dom().contains(g) by {
            assert(s2.rc[g] == (if g == f { s.rc[f] - 1 } else { s.rc[g] }));
            assert(s2.in_pcp.dom().contains(g) == s.in_pcp.dom().contains(g));
            assert(s.rc.dom().contains(g) && s.rc[g] >= 1);
            assert(live_refs(s));
        }
    } else {
        assert(put_page(s, f) == s);
    }
}

// ── Single-winner: the two free paths cannot both commit ────────────────
/// The PCP claim landed first: the buddy path's CAS loses, so its operation
/// is the identity.
proof fn pcp_wins_against_buddy(s: State, c: int, f: int)
    requires inv(s), s.st.dom().contains(f), s.st[f] == ST_ALLOC,
        s.in_pcp.dom().contains(f), s.in_pcp[f] == 0,
        s.rc.dom().contains(f), s.rc[f] <= 1, !s.buddy.contains(f)
    ensures buddy_fixed(pcp_free(s, c, f), f) == pcp_free(s, c, f)
{
    let s1 = pcp_free(s, c, f);
    assert(s1.in_pcp[f] == 1);
    assert(!(s1.in_pcp.dom().contains(f) && s1.in_pcp[f] == 0));
    assert(buddy_fixed(s1, f) == s1);
}

/// The buddy claim landed first: the page is RESERVED, so the PCP path's
/// validation fails and its operation is the identity.
proof fn buddy_wins_against_pcp(s: State, c: int, f: int)
    requires inv(s), s.st.dom().contains(f), s.st[f] == ST_ALLOC,
        s.in_pcp.dom().contains(f), s.in_pcp[f] == 0,
        s.rc.dom().contains(f), s.rc[f] <= 1, !s.holder.dom().contains(f)
    ensures pcp_free(buddy_fixed(s, f), c, f) == buddy_fixed(s, f)
{
    let s1 = buddy_fixed(s, f);
    assert(s1.st[f] == ST_FREE);
    assert(!(s1.st.dom().contains(f) && s1.st[f] == ST_ALLOC));
    assert(pcp_free(s1, c, f) == s1);
}

/// Order-9 cross-path exclusion: while a 512-page block is resident, neither
/// free path can claim ANY interior page (`block_claimed`), which is what the
/// per-page claim loop establishes (frame.rs:2479-2513).
proof fn huge_block_excludes_order0(s: State, base: int, c: int, i: int)
    requires inv(s), block_claimed(s, base), 0 <= i < HUGE_PAGES
    ensures pcp_free(s, c, base + i) == s, buddy_fixed(s, base + i) == s
{
    assert(s.in_pcp.dom().contains(base + i));
    assert(s.in_pcp[base + i] == 1);
    assert(!(s.in_pcp.dom().contains(base + i) && s.in_pcp[base + i] == 0));
    assert(pcp_free(s, c, base + i) == s);
    assert(!(s.st.dom().contains(base + i) && s.st[base + i] == ST_ALLOC
        && s.in_pcp.dom().contains(base + i) && s.in_pcp[base + i] == 0
        && s.rc.dom().contains(base + i) && s.rc[base + i] <= 1
        && !s.holder.dom().contains(base + i)));
    assert(buddy_fixed(s, base + i) == s);
}

// ── Witnesses ─────────────────────────────────────────────────────────
/// One live frame 7: sole owner reference, unclaimed, order-0, no lists.
pub open spec fn init_state() -> State {
    State {
        holder: Map::empty(),
        buddy: Set::empty(),
        in_pcp: Map::empty().insert(7, 0),
        rc: Map::empty().insert(7, 1),
        st: Map::empty().insert(7, ST_ALLOC),
    }
}

proof fn init_inv()
    ensures inv(init_state())
{
    let s = init_state();
    assert(pcp_owned(s));
    assert(buddy_owned(s));
    assert forall|g: int| #[trigger] s.rc.dom().contains(g) && s.rc[g] >= 1 implies
        s.st.dom().contains(g) && s.st[g] == ST_ALLOC
        && s.in_pcp.dom().contains(g) && s.in_pcp[g] == 0
        && !s.buddy.contains(g) && !s.holder.dom().contains(g) by {
        assert(g == 7);
    }
    assert(live_refs(s));
}

/// The concrete shape of frame 7 after `init_state()`: the preconditions both
/// single-winner lemmas ask for.
proof fn init_live()
    ensures
        init_state().st.dom().contains(7), init_state().st[7] == ST_ALLOC,
        init_state().in_pcp.dom().contains(7), init_state().in_pcp[7] == 0,
        init_state().rc.dom().contains(7), init_state().rc[7] <= 1,
        !init_state().buddy.contains(7), !init_state().holder.dom().contains(7)
{
}

/// PRE-FIX trace (ffh_v15): CPU 1 frees frame 7 into its PCP (CAS wins);
/// the buddy path, whose `in_pcp` read happened before that CAS, commits.
pub open spec fn prefix_trace() -> State {
    let s1 = pcp_free(init_state(), 1, 7);
    buddy_stale(s1, 7, 0, ST_ALLOC, 1)
}

/// The stale commit aliases frame 7 into both the PCP and the buddy.
proof fn prefix_aliases()
    ensures !inv(prefix_trace())
{
    let s = prefix_trace();
    assert(s.holder.dom().contains(7));
    assert(s.buddy.contains(7));
    if inv(s) {
        assert(pcp_owned(s));
        assert(!s.buddy.contains(7));
        assert(false);
    }
}

/// FIXED trace, PCP first: the buddy commit loses its CAS and changes nothing.
pub open spec fn fixed_pcp_first() -> State {
    let s1 = pcp_free(init_state(), 1, 7);
    buddy_fixed(s1, 7)
}

proof fn fixed_pcp_first_sound()
    ensures inv(fixed_pcp_first()), fixed_pcp_first() == pcp_free(init_state(), 1, 7)
{
    init_inv();
    init_live();
    pcp_free_preserves(init_state(), 1, 7);
    pcp_wins_against_buddy(init_state(), 1, 7);
    assert(fixed_pcp_first() == pcp_free(init_state(), 1, 7));
}

/// FIXED trace, buddy first: the PCP validation sees RESERVED and changes
/// nothing.
pub open spec fn fixed_buddy_first() -> State {
    let s1 = buddy_fixed(init_state(), 7);
    pcp_free(s1, 1, 7)
}

proof fn fixed_buddy_first_sound()
    ensures inv(fixed_buddy_first()), fixed_buddy_first() == buddy_fixed(init_state(), 7)
{
    init_inv();
    init_live();
    buddy_fixed_preserves(init_state(), 7);
    buddy_wins_against_pcp(init_state(), 1, 7);
    assert(fixed_buddy_first() == buddy_fixed(init_state(), 7));
}

} // verus!

fn main() {}
