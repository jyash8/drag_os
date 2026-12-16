//! Formal verification of per-CPU magazine slab invariants.
//!
//! Standalone abstract model (audit C1 style) of the sheaf slab in
//! `crates/kernel/src/memory/slab.rs` (`PerCpuSlab`: per-CPU
//! magazines over a global depot; depot free lists + fallback Heap
//! carve chunks). One size class is modelled (ids are ints); the
//! kernel repeats the same magazine/depot discipline per class.
//!
//! State abstraction (whole-sheaf exchange): the ghost `mag`
//! sequence is the UNION of the kernel's two per-class sheaves
//! (`main` ++ `spare`); the ghost `depot` sequence is the union
//! of the kernel's per-class barn sheaves and its overflow free
//! list. Sheaf order inside a sequence is ghost-only (the proved
//! invariants are order-insensitive). The `main <-> spare` swap
//! is therefore the identity on the ghost state and needs no
//! transition. Whole-sheaf exchanges are modelled as iterated
//! single moves under the magazine+depot locks (the induction is
//! over move steps): `take_sheaf` = refill_many with k up to
//! MAG_CAP=32, `put_sheaf` = drain_many of the full `main` sheaf.
//!
//! Modelled kernel behaviour:
//! - Alloc fast path: pop `main`; if empty, swap in `spare` and
//!   pop (identity here); if both empty, whole-sheaf exchange —
//!   `take_sheaf` from the depot (barn sheaf, else overflow-list
//!   sheaf, else a carve-seeded sheaf), then pop. Carve slices a
//!   fresh chunk: first block returned, rest pushed to the depot
//!   free list — modelled as fresh ids consed onto the depot from
//!   the frontier.
//! - Free: guarded by the FREE_MAGIC double-free check; guarded
//!   dealloc requires the block live-allocated exactly once
//!   (the `GlobalAlloc` contract). Modelled `dealloc_mag` rejects
//!   (no-ops) any ptr not in `allocd` — the kernel panics instead,
//!   which is stronger; the no-op model proves the state-side
//!   consequence (no duplicate free entry ever appears).
//! - Exchange on free: when BOTH sheaves are full, the FULL
//!   `main` sheaf goes back to the depot (`put_sheaf`: barn, or
//!   spilled onto the overflow list when the barn is full) and
//!   an empty sheaf is taken back; the freed block then pushes
//!   into the fresh `main` (`dealloc_mag` after `put_sheaf`).
//!
//! Proved: pairwise disjointness (mag/depot/allocd), nodup, and
//! the frontier bound are preserved by every transition; block
//! conservation holds across alloc/take_sheaf/put_sheaf/dealloc
//! (carve is the only total-increasing step, by exactly the
//! chunk); alloc freshness (handed-out block in no free set
//! afterwards); double-free is a no-op in the model (kernel:
//! panic).
//! Not modelled: cross-class sharing, fallback Heap internals,
//! lock discipline (per-CPU magazine locks + depot lock make each
//! single move atomic; magazine -> depot order is by kernel
//! construction), HEAP_USED accounting, try_alloc (magazine pop
//! only — a sub-case of the alloc fast path).

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;

verus! {

pub struct Slab {
    pub mag: Seq<int>,
    pub depot: Seq<int>,
    pub allocd: Seq<int>,
    pub frontier: int,
}

pub open spec fn mem_i(s: Seq<int>, x: int) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0] == x || mem_i(s.subrange(1, s.len() as int), x)
    }
}

pub open spec fn nodup_i(s: Seq<int>) -> bool
    decreases s.len(),
{
    if s.len() <= 1 {
        true
    } else {
        (forall|i: int| 0 <= i < s.len() && i != 0 ==> s[0] != #[trigger] s[i])
            && nodup_i(s.subrange(1, s.len() as int))
    }
}

pub open spec fn tail_i(s: Seq<int>) -> Seq<int> {
    s.subrange(1, s.len() as int)
}

pub open spec fn cons_i(a: int, rest: Seq<int>) -> Seq<int> {
    seq![a].add(rest)
}

/// Remove first occurrence.
pub open spec fn without_i(s: Seq<int>, x: int) -> Seq<int>
    decreases s.len(),
{
    if s.len() == 0 {
        seq![]
    } else if s[0] == x {
        tail_i(s)
    } else {
        cons_i(s[0], without_i(tail_i(s), x))
    }
}

pub open spec fn disjoint_sets(a: Seq<int>, b: Seq<int>) -> bool {
    forall|x: int| mem_i(a, x) ==> !mem_i(b, x)
}

pub open spec fn all_below(s: Seq<int>, n: int) -> bool {
    forall|i: int| 0 <= i < s.len() ==> s[i] < n
}

pub open spec fn inv(s: Slab) -> bool {
    nodup_i(s.mag) && nodup_i(s.depot) && nodup_i(s.allocd)
        && disjoint_sets(s.mag, s.depot)
        && disjoint_sets(s.mag, s.allocd)
        && disjoint_sets(s.depot, s.allocd)
        && all_below(s.mag, s.frontier)
        && all_below(s.depot, s.frontier)
        && all_below(s.allocd, s.frontier)
}

pub open spec fn total(s: Slab) -> int {
    (s.mag.len() as int) + (s.depot.len() as int) + (s.allocd.len() as int)
}

// ---- transitions ----

/// Alloc fast path: pop magazine head into allocd.
pub open spec fn alloc_mag(s: Slab) -> Slab {
    Slab {
        mag: tail_i(s.mag),
        depot: s.depot,
        allocd: cons_i(s.mag[0], s.allocd),
        frontier: s.frontier,
    }
}

/// One refill step: move depot head onto the magazine.
pub open spec fn refill_one(s: Slab) -> Slab {
    if s.depot.len() == 0 {
        s
    } else {
        Slab {
            mag: cons_i(s.depot[0], s.mag),
            depot: tail_i(s.depot),
            allocd: s.allocd,
            frontier: s.frontier,
        }
    }
}

/// Iterated refill (the single-move steps a whole-sheaf take is
/// built from; kernel takes up to MAG_CAP=32 at once).
pub open spec fn refill_many(s: Slab, k: int) -> Slab
    decreases k,
{
    if k <= 0 {
        s
    } else {
        refill_many(refill_one(s), k - 1)
    }
}

/// Dealloc to magazine (guarded): live ptr moves allocd -> mag;
/// anything else no-ops (kernel panics on double-free).
pub open spec fn dealloc_mag(s: Slab, ptr: int) -> Slab {
    if mem_i(s.allocd, ptr) {
        Slab {
            mag: cons_i(ptr, s.mag),
            depot: s.depot,
            allocd: without_i(s.allocd, ptr),
            frontier: s.frontier,
        }
    } else {
        s
    }
}

/// One drain step: move magazine head back to the depot.
pub open spec fn drain_one(s: Slab) -> Slab {
    if s.mag.len() == 0 {
        s
    } else {
        Slab {
            mag: tail_i(s.mag),
            depot: cons_i(s.mag[0], s.depot),
            allocd: s.allocd,
            frontier: s.frontier,
        }
    }
}

/// Iterated drain (the single-move steps of a whole-sheaf put).
pub open spec fn drain_many(s: Slab, k: int) -> Slab
    decreases k,
{
    if k <= 0 {
        s
    } else {
        drain_many(drain_one(s), k - 1)
    }
}

/// Push fresh ids [lo,hi) onto a sequence (carve rest-blocks).
pub open spec fn push_range(base: Seq<int>, lo: int, hi: int) -> Seq<int>
    decreases hi - lo,
{
    if hi <= lo {
        base
    } else {
        push_range(cons_i(lo, base), lo + 1, hi)
    }
}

/// Carve a chunk: first fresh id to allocd, the rest to depot.
pub open spec fn carve_alloc(s: Slab, n: int) -> Slab {
    Slab {
        mag: s.mag,
        depot: push_range(s.depot, s.frontier + 1, s.frontier + n),
        allocd: cons_i(s.frontier, s.allocd),
        frontier: s.frontier + n,
    }
}

// ---- helpers ----

pub proof fn mem_tail_i(s: Seq<int>, x: int)
    requires
        s.len() > 0,
    ensures
        mem_i(s, x) == (s[0] == x || mem_i(tail_i(s), x)),
{
    assert(mem_i(s, x) == (s[0] == x || mem_i(tail_i(s), x)));
}

pub proof fn mem_cons_i(a: int, rest: Seq<int>, x: int)
    ensures
        mem_i(cons_i(a, rest), x) == (a == x || mem_i(rest, x)),
{
    broadcast use group_seq_lemmas;
    assert(cons_i(a, rest).subrange(1, cons_i(a, rest).len() as int) == rest) by {
        assert(cons_i(a, rest).subrange(1, cons_i(a, rest).len() as int).len() == rest.len());
        assert forall|i: int| 0 <= i < cons_i(a, rest).subrange(1, cons_i(a, rest).len() as int).len()
            implies cons_i(a, rest).subrange(1, cons_i(a, rest).len() as int)[i] == rest[i] by {
            assert(cons_i(a, rest).subrange(1, cons_i(a, rest).len() as int)[i] == cons_i(a, rest)[1 + i]);
            assert(cons_i(a, rest)[1 + i] == rest[i]);
        }
        assert(cons_i(a, rest).subrange(1, cons_i(a, rest).len() as int) =~= rest);
    }
    assert(cons_i(a, rest).len() == rest.len() + 1);
    assert(cons_i(a, rest)[0] == a);
    assert(mem_i(cons_i(a, rest), x) == (a == x || mem_i(rest, x)));
}

pub proof fn nodup_tail_i(s: Seq<int>)
    requires
        nodup_i(s),
        s.len() >= 1,
    ensures
        nodup_i(tail_i(s)),
    decreases s.len(),
{
    if s.len() == 1 {
        assert(tail_i(s).len() == 0);
        assert(nodup_i(tail_i(s)));
    } else {
        assert(nodup_i(s)
            == ((forall|i: int| 0 <= i < s.len() && i != 0 ==> s[0] != #[trigger] s[i])
                && nodup_i(tail_i(s))));
    }
}

pub proof fn cons_facts_t(a: int, rest: Seq<int>)
    ensures
        cons_i(a, rest).len() == rest.len() + 1,
        cons_i(a, rest)[0] == a,
        tail_i(cons_i(a, rest)) == rest,
{
    broadcast use group_seq_lemmas;
    let c = cons_i(a, rest);
    assert(seq![a].len() == 1) by (compute);
    assert(c.len() == rest.len() + 1);
    assert(c[0] == a);
    assert(c.subrange(1, c.len() as int) == rest) by {
        assert(c.subrange(1, c.len() as int).len() == rest.len());
        assert forall|i: int| 0 <= i < c.subrange(1, c.len() as int).len()
            implies c.subrange(1, c.len() as int)[i] == rest[i] by {
            assert(c.subrange(1, c.len() as int)[i] == c[1 + i]);
            assert(c[1 + i] == rest[i]);
        }
        assert(c.subrange(1, c.len() as int) =~= rest);
    }
}

pub proof fn nodup_cons_i(a: int, rest: Seq<int>)
    requires
        nodup_i(rest),
        !mem_i(rest, a),
    ensures
        nodup_i(cons_i(a, rest)),
    decreases rest.len(),
{
    broadcast use group_seq_lemmas;
    cons_facts_t(a, rest);
    if rest.len() == 0 {
        assert(cons_i(a, rest).len() == 1);
        assert(nodup_i(cons_i(a, rest)));
    } else {
        assert(nodup_i(cons_i(a, rest))
            == ((forall|i: int| 0 <= i < cons_i(a, rest).len() && i != 0 ==> cons_i(a, rest)[0] != #[trigger] cons_i(a, rest)[i])
                && nodup_i(tail_i(cons_i(a, rest)))));
        assert forall|i: int| 0 <= i < cons_i(a, rest).len() && i != 0
            implies cons_i(a, rest)[0] != #[trigger] cons_i(a, rest)[i] by {
            assert(cons_i(a, rest)[i] == rest[i - 1]);
            mem_at_i(rest, i - 1);
            assert(rest[i - 1] != a);
        }
        assert(nodup_i(cons_i(a, rest)));
    }
}

pub proof fn mem_without_i(s: Seq<int>, b: int, x: int)
    requires
        mem_i(without_i(s, b), x),
    ensures
        mem_i(s, x),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(without_i(s, b) == seq![]);
        assert(mem_i(without_i(s, b), x) == false);
    } else if s[0] == b {
        assert(without_i(s, b) == tail_i(s));
        mem_tail_i(s, x);
        assert(mem_i(s, x));
    } else {
        assert(without_i(s, b) == cons_i(s[0], without_i(tail_i(s), b)));
        mem_cons_i(s[0], without_i(tail_i(s), b), x);
        if s[0] == x {
            mem_tail_i(s, x);
            assert(mem_i(s, x));
        } else {
            mem_without_i(tail_i(s), b, x);
            mem_tail_i(s, x);
            assert(mem_i(s, x));
        }
    }
}

pub proof fn not_mem_without_i(s: Seq<int>, b: int, x: int)
    requires
        !mem_i(s, x),
    ensures
        !mem_i(without_i(s, b), x),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(without_i(s, b) == seq![]);
        assert(!mem_i(without_i(s, b), x));
    } else if s[0] == b {
        assert(without_i(s, b) == tail_i(s));
        mem_tail_i(s, x);
        not_mem_without_i(tail_i(s), b, x);
        assert(!mem_i(without_i(s, b), x));
    } else {
        assert(without_i(s, b) == cons_i(s[0], without_i(tail_i(s), b)));
        mem_cons_i(s[0], without_i(tail_i(s), b), x);
        if s[0] == x {
            assert(mem_i(s, x));
        } else {
            not_mem_without_i(tail_i(s), b, x);
            assert(!mem_i(without_i(s, b), x));
        }
    }
}

pub proof fn nodup_without_i(s: Seq<int>, b: int)
    requires
        nodup_i(s),
    ensures
        nodup_i(without_i(s, b)),
    decreases s.len(),
{
    broadcast use group_seq_lemmas;
    if s.len() == 0 {
        assert(without_i(s, b) == seq![]);
        assert(nodup_i(without_i(s, b)));
    } else if s[0] == b {
        assert(without_i(s, b) == tail_i(s));
        nodup_tail_i(s);
    } else if s.len() == 1 {
        assert(tail_i(s).len() == 0);
        assert(without_i(s, b) == cons_i(s[0], without_i(tail_i(s), b)));
        assert(without_i(tail_i(s), b) == seq![]);
        assert(nodup_i(without_i(s, b)));
    } else {
        assert(without_i(s, b) == cons_i(s[0], without_i(tail_i(s), b)));
        nodup_without_i(tail_i(s), b);
        nodup_tail_i(s);
        nodup_head_not_in_tail(s);
        not_mem_without_i(tail_i(s), b, s[0]);
        nodup_cons_i(s[0], without_i(tail_i(s), b));
        assert(nodup_i(without_i(s, b)));
    }
}

pub proof fn not_mem_of_all_below(s: Seq<int>, n: int, x: int)
    requires
        all_below(s, n),
        x == n,
    ensures
        !mem_i(s, x),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(!mem_i(s, x));
    } else {
        mem_tail_i(s, x);
        all_below_tail_i(s, n);
        not_mem_of_all_below(tail_i(s), n, x);
        assert(!mem_i(s, x));
    }
}

pub proof fn disjoint_sym(a: Seq<int>, b: Seq<int>)
    requires
        disjoint_sets(a, b),
    ensures
        disjoint_sets(b, a),
{
    assert forall|x: int| mem_i(b, x) implies !mem_i(a, x) by {
        assert(!mem_i(a, x));
    }
}

pub proof fn len_without_i_mem(s: Seq<int>, b: int)
    requires
        nodup_i(s),
        mem_i(s, b),
    ensures
        without_i(s, b).len() == s.len() - 1,
    decreases s.len(),
{
    broadcast use group_seq_lemmas;
    mem_tail_i(s, b);
    if s.len() == 0 {
        assert(mem_i(s, b) == false);
    } else if s[0] == b {
        assert(without_i(s, b) == tail_i(s));
        assert(tail_i(s).len() == s.len() - 1);
    } else {
        assert(without_i(s, b) == cons_i(s[0], without_i(tail_i(s), b)));
        cons_facts_t(s[0], without_i(tail_i(s), b));
        nodup_tail_i(s);
        len_without_i_mem(tail_i(s), b);
        assert(without_i(s, b).len() == s.len() - 1);
    }
}

pub proof fn not_mem_without_self(s: Seq<int>, x: int)
    requires
        nodup_i(s),
    ensures
        !mem_i(without_i(s, x), x),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(without_i(s, x) == seq![]);
        assert(!mem_i(without_i(s, x), x));
    } else if s[0] == x {
        assert(without_i(s, x) == tail_i(s));
        nodup_head_not_in_tail(s);
    } else {
        assert(without_i(s, x) == cons_i(s[0], without_i(tail_i(s), x)));
        mem_cons_i(s[0], without_i(tail_i(s), x), x);
        nodup_tail_i(s);
        not_mem_without_self(tail_i(s), x);
        assert(!mem_i(without_i(s, x), x));
    }
}

pub open spec fn idx_of_i(s: Seq<int>, x: int) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        -1
    } else if s[0] == x {
        0
    } else {
        1 + idx_of_i(tail_i(s), x)
    }
}

pub proof fn idx_of_i_mem(s: Seq<int>, x: int)
    requires
        mem_i(s, x),
    ensures
        0 <= idx_of_i(s, x) < s.len() && s[idx_of_i(s, x)] == x,
    decreases s.len(),
{
    mem_tail_i(s, x);
    if s.len() == 0 {
        assert(mem_i(s, x) == false);
    } else if s[0] == x {
        assert(idx_of_i(s, x) == 0);
        assert(s[idx_of_i(s, x)] == x);
    } else {
        idx_of_i_mem(tail_i(s), x);
        assert(idx_of_i(s, x) == 1 + idx_of_i(tail_i(s), x));
        assert(tail_i(s)[idx_of_i(tail_i(s), x)] == s[idx_of_i(s, x)]);
    }
}

/// Nodup lists: head is not in the tail.
pub proof fn nodup_head_not_in_tail(s: Seq<int>)
    requires
        nodup_i(s),
        s.len() >= 1,
    ensures
        !mem_i(tail_i(s), s[0]),
    decreases s.len(),
{
    broadcast use group_seq_lemmas;
    if s.len() == 1 {
        assert(tail_i(s).len() == 0);
        assert(!mem_i(tail_i(s), s[0]));
    } else {
        assert(nodup_i(s)
            == ((forall|i: int| 0 <= i < s.len() && i != 0 ==> s[0] != #[trigger] s[i])
                && nodup_i(tail_i(s))));
        assert forall|x: int| mem_i(tail_i(s), x) implies x != s[0] by {
            idx_of_i_mem(tail_i(s), x);
            assert(tail_i(s)[idx_of_i(tail_i(s), x)] == s[1 + idx_of_i(tail_i(s), x)]);
            assert(x != s[0]);
        }
        assert(!mem_i(tail_i(s), s[0]));
    }
}

pub proof fn mem_at_i(s: Seq<int>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        mem_i(s, s[i]),
    decreases s.len(),
{
    mem_tail_i(s, s[i]);
    if i == 0 {
        assert(mem_i(s, s[i]));
    } else {
        mem_at_i(tail_i(s), i - 1);
        assert(tail_i(s)[i - 1] == s[i]);
        assert(mem_i(s, s[i]));
    }
}

pub proof fn all_below_tail_i(s: Seq<int>, n: int)
    requires
        all_below(s, n),
        s.len() >= 1,
    ensures
        all_below(tail_i(s), n),
{
    assert forall|i: int| 0 <= i < tail_i(s).len() implies tail_i(s)[i] < n by {
        assert(tail_i(s)[i] == s[i + 1]);
    }
}

pub proof fn all_below_mem_i(s: Seq<int>, n: int, x: int)
    requires
        all_below(s, n),
        mem_i(s, x),
    ensures
        x < n,
    decreases s.len(),
{
    if s.len() == 0 {
        assert(mem_i(s, x) == false);
    } else if s[0] == x {
        assert(s[0] < n);
    } else {
        mem_tail_i(s, x);
        all_below_tail_i(s, n);
        all_below_mem_i(tail_i(s), n, x);
    }
}

pub proof fn not_mem_of_all_below_ge(s: Seq<int>, n: int, x: int)
    requires
        all_below(s, n),
        x >= n,
    ensures
        !mem_i(s, x),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(!mem_i(s, x));
    } else {
        mem_tail_i(s, x);
        all_below_tail_i(s, n);
        not_mem_of_all_below_ge(tail_i(s), n, x);
        assert(!mem_i(s, x));
    }
}

pub proof fn disjoint_tail_left(a: Seq<int>, b: Seq<int>)
    requires
        disjoint_sets(a, b),
        a.len() >= 1,
    ensures
        disjoint_sets(tail_i(a), b),
{
    assert forall|x: int| mem_i(tail_i(a), x) implies !mem_i(b, x) by {
        mem_tail_i(a, x);
        assert(mem_i(a, x));
    }
}

// ---- transitions ----

pub proof fn disjoint_cons_left(x0: int, a: Seq<int>, b: Seq<int>)
    requires
        disjoint_sets(a, b),
        !mem_i(b, x0),
    ensures
        disjoint_sets(cons_i(x0, a), b),
{
    assert forall|x: int| mem_i(cons_i(x0, a), x) implies !mem_i(b, x) by {
        mem_cons_i(x0, a, x);
        if x0 == x {
            assert(!mem_i(b, x));
        }
    }
}

pub proof fn disjoint_cons_right(a: Seq<int>, x0: int, b: Seq<int>)
    requires
        disjoint_sets(a, b),
        !mem_i(a, x0),
    ensures
        disjoint_sets(a, cons_i(x0, b)),
{
    assert forall|x: int| mem_i(a, x) implies !mem_i(cons_i(x0, b), x) by {
        mem_cons_i(x0, b, x);
        if x0 == x {
            assert(!mem_i(a, x));
        }
    }
}

pub proof fn all_below_cons_i(x0: int, rest: Seq<int>, n: int)
    requires
        x0 < n,
        all_below(rest, n),
    ensures
        all_below(cons_i(x0, rest), n),
{
    broadcast use group_seq_lemmas;
    cons_facts_t(x0, rest);
    assert forall|i: int| 0 <= i < cons_i(x0, rest).len() implies cons_i(x0, rest)[i] < n by {
        if i == 0 {
            assert(cons_i(x0, rest)[0] == x0);
            assert(cons_i(x0, rest)[0] < n);
        } else {
            assert(cons_i(x0, rest)[i] == rest[i - 1]);
        }
    }
}

pub proof fn all_below_without_i(s: Seq<int>, b: int, n: int)
    requires
        all_below(s, n),
    ensures
        all_below(without_i(s, b), n),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(without_i(s, b) == seq![]);
        assert(all_below(without_i(s, b), n));
    } else if s[0] == b {
        assert(without_i(s, b) == tail_i(s));
        all_below_tail_i(s, n);
    } else {
        assert(without_i(s, b) == cons_i(s[0], without_i(tail_i(s), b)));
        all_below_without_i(tail_i(s), b, n);
        all_below_tail_i(s, n);
        all_below_cons_i(s[0], without_i(tail_i(s), b), n);
        assert(all_below(without_i(s, b), n));
    }
}

pub proof fn len_tail_i(s: Seq<int>)
    requires
        s.len() >= 1,
    ensures
        tail_i(s).len() == s.len() - 1,
{
    assert(tail_i(s).len() == s.len() - 1);
}

pub proof fn alloc_mag_preserves(s: Slab)
    requires
        inv(s),
        s.mag.len() > 0,
    ensures
        inv(alloc_mag(s)) && total(alloc_mag(s)) == total(s),
{
    broadcast use group_seq_lemmas;
    assert(alloc_mag(s).mag == tail_i(s.mag));
    assert(alloc_mag(s).allocd == cons_i(s.mag[0], s.allocd));
    nodup_tail_i(s.mag);
    mem_at_i(s.mag, 0);
    assert(!mem_i(s.allocd, s.mag[0]));
    nodup_cons_i(s.mag[0], s.allocd);
    assert(total(alloc_mag(s)) == total(s));
    assert(nodup_i(s.mag));
    assert(nodup_i(s.depot));
    assert(nodup_i(s.allocd));
    assert(disjoint_sets(s.mag, s.depot));
    assert(disjoint_sets(s.mag, s.allocd));
    assert(disjoint_sets(s.depot, s.allocd));
    disjoint_tail_left(s.mag, s.depot);
    disjoint_tail_left(s.mag, s.allocd);
    assert(disjoint_sets(tail_i(s.mag), s.allocd));
    assert(!mem_i(s.depot, s.mag[0]));
    disjoint_cons_right(s.depot, s.mag[0], s.allocd);
    nodup_head_not_in_tail(s.mag);
    assert(disjoint_sets(tail_i(s.mag), cons_i(s.mag[0], s.allocd))) by {
        assert forall|x: int| mem_i(tail_i(s.mag), x) implies !mem_i(cons_i(s.mag[0], s.allocd), x) by {
            mem_tail_i(s.mag, x);
            mem_cons_i(s.mag[0], s.allocd, x);
        }
    }
    all_below_tail_i(s.mag, s.frontier);
    all_below_mem_i(s.mag, s.frontier, s.mag[0]);
    all_below_cons_i(s.mag[0], s.allocd, s.frontier);
    assert(inv(alloc_mag(s)));
}

pub proof fn alloc_mag_fresh(s: Slab)
    requires
        inv(s),
        s.mag.len() > 0,
    ensures
        !mem_i(alloc_mag(s).mag, s.mag[0]) && !mem_i(alloc_mag(s).depot, s.mag[0]),
{
    mem_at_i(s.mag, 0);
    assert(!mem_i(s.allocd, s.mag[0]));
    assert(!mem_i(s.depot, s.mag[0]));
    nodup_head_not_in_tail(s.mag);
}

pub proof fn refill_one_preserves(s: Slab)
    requires
        inv(s),
    ensures
        inv(refill_one(s)) && total(refill_one(s)) == total(s),
{
    broadcast use group_seq_lemmas;
    if s.depot.len() == 0 {
        assert(refill_one(s) == s);
    } else {
        assert(refill_one(s).mag == cons_i(s.depot[0], s.mag));
        assert(refill_one(s).depot == tail_i(s.depot));
        mem_at_i(s.depot, 0);
        assert(!mem_i(s.mag, s.depot[0]));
        nodup_cons_i(s.depot[0], s.mag);
        nodup_tail_i(s.depot);
        cons_facts_t(s.depot[0], s.mag);
        assert(s.mag.len() + 1 == refill_one(s).mag.len());
        assert(tail_i(s.depot).len() == s.depot.len() - 1);
        assert(total(refill_one(s)) == total(s));
        assert(disjoint_sets(s.mag, s.depot));
        assert(disjoint_sets(s.mag, s.allocd));
        assert(disjoint_sets(s.depot, s.allocd));
        disjoint_sym(s.mag, s.depot);
        disjoint_tail_left(s.depot, s.mag);
        disjoint_sym(tail_i(s.depot), s.mag);
        nodup_head_not_in_tail(s.depot);
        disjoint_cons_left(s.depot[0], s.mag, tail_i(s.depot));
        assert(!mem_i(s.allocd, s.depot[0]));
        disjoint_cons_left(s.depot[0], s.mag, s.allocd);
        disjoint_tail_left(s.depot, s.allocd);
        all_below_tail_i(s.depot, s.frontier);
        all_below_mem_i(s.depot, s.frontier, s.depot[0]);
        all_below_cons_i(s.depot[0], s.mag, s.frontier);
        assert(inv(refill_one(s)));
    }
}

pub proof fn refill_many_preserves(s: Slab, k: int)
    requires
        inv(s),
        k >= 0,
    ensures
        inv(refill_many(s, k)) && total(refill_many(s, k)) == total(s),
    decreases k,
{
    if k <= 0 {
        assert(refill_many(s, k) == s);
    } else {
        refill_one_preserves(s);
        refill_many_preserves(refill_one(s), k - 1);
    }
}

pub proof fn dealloc_mag_preserves(s: Slab, ptr: int)
    requires
        inv(s),
        mem_i(s.allocd, ptr),
    ensures
        inv(dealloc_mag(s, ptr)) && total(dealloc_mag(s, ptr)) == total(s),
{
    broadcast use group_seq_lemmas;
    assert(dealloc_mag(s, ptr).mag == cons_i(ptr, s.mag));
    assert(dealloc_mag(s, ptr).allocd == without_i(s.allocd, ptr));
    nodup_without_i(s.allocd, ptr);
    assert(!mem_i(s.mag, ptr));
    nodup_cons_i(ptr, s.mag);
    cons_facts_t(ptr, s.mag);
    len_without_i_mem(s.allocd, ptr);
    assert(total(dealloc_mag(s, ptr)) == total(s));
    assert(disjoint_sets(s.mag, s.depot));
    assert(disjoint_sets(s.mag, s.allocd));
    assert(disjoint_sets(s.depot, s.allocd));
    assert(!mem_i(s.depot, ptr));
    disjoint_cons_left(ptr, s.mag, s.depot);
    assert(disjoint_sets(s.mag, without_i(s.allocd, ptr))) by {
        assert forall|x: int| mem_i(s.mag, x) implies !mem_i(without_i(s.allocd, ptr), x) by {
            assert(!mem_i(s.allocd, x));
            not_mem_without_i(s.allocd, ptr, x);
        }
    }
    not_mem_without_self(s.allocd, ptr);
    disjoint_cons_left(ptr, s.mag, without_i(s.allocd, ptr));
    disjoint_sym(s.depot, s.allocd);
    assert(disjoint_sets(s.depot, without_i(s.allocd, ptr))) by {
        assert forall|x: int| mem_i(s.depot, x) implies !mem_i(without_i(s.allocd, ptr), x) by {
            assert(!mem_i(s.allocd, x));
            not_mem_without_i(s.allocd, ptr, x);
        }
    }
    all_below_mem_i(s.allocd, s.frontier, ptr);
    all_below_without_i(s.allocd, ptr, s.frontier);
    all_below_cons_i(ptr, s.mag, s.frontier);
    assert(inv(dealloc_mag(s, ptr)));
}

pub proof fn dealloc_double_free_noop(s: Slab, ptr: int)
    requires
        inv(s),
        mem_i(s.allocd, ptr),
    ensures
        dealloc_mag(dealloc_mag(s, ptr), ptr).mag == dealloc_mag(s, ptr).mag
            && dealloc_mag(dealloc_mag(s, ptr), ptr).depot == dealloc_mag(s, ptr).depot
            && dealloc_mag(dealloc_mag(s, ptr), ptr).allocd == dealloc_mag(s, ptr).allocd
            && dealloc_mag(dealloc_mag(s, ptr), ptr).frontier == dealloc_mag(s, ptr).frontier,
{
    assert(dealloc_mag(s, ptr).allocd == without_i(s.allocd, ptr));
    not_mem_without_self(s.allocd, ptr);
    assert(!mem_i(without_i(s.allocd, ptr), ptr));
    assert(dealloc_mag(dealloc_mag(s, ptr), ptr).mag == dealloc_mag(s, ptr).mag);
    assert(dealloc_mag(dealloc_mag(s, ptr), ptr).allocd == dealloc_mag(s, ptr).allocd);
}

pub proof fn drain_one_preserves(s: Slab)
    requires
        inv(s),
    ensures
        inv(drain_one(s)) && total(drain_one(s)) == total(s),
{
    broadcast use group_seq_lemmas;
    if s.mag.len() == 0 {
        assert(drain_one(s) == s);
    } else {
        assert(drain_one(s).mag == tail_i(s.mag));
        assert(drain_one(s).depot == cons_i(s.mag[0], s.depot));
        mem_at_i(s.mag, 0);
        assert(!mem_i(s.depot, s.mag[0]));
        nodup_tail_i(s.mag);
        nodup_cons_i(s.mag[0], s.depot);
        cons_facts_t(s.mag[0], s.depot);
        assert(tail_i(s.mag).len() == s.mag.len() - 1);
        assert(total(drain_one(s)) == total(s));
        assert(disjoint_sets(s.mag, s.depot));
        assert(disjoint_sets(s.mag, s.allocd));
        assert(disjoint_sets(s.depot, s.allocd));
        disjoint_tail_left(s.mag, s.depot);
        disjoint_tail_left(s.mag, s.allocd);
        assert(!mem_i(s.depot, s.mag[0]));
        nodup_head_not_in_tail(s.mag);
        disjoint_cons_left(s.mag[0], s.depot, tail_i(s.mag));
        disjoint_cons_left(s.mag[0], s.depot, s.allocd);
        all_below_tail_i(s.mag, s.frontier);
        all_below_mem_i(s.mag, s.frontier, s.mag[0]);
        all_below_cons_i(s.mag[0], s.depot, s.frontier);
        assert(inv(drain_one(s)));
    }
}

pub proof fn drain_many_preserves(s: Slab, k: int)
    requires
        inv(s),
        k >= 0,
    ensures
        inv(drain_many(s, k)) && total(drain_many(s, k)) == total(s),
    decreases k,
{
    if k <= 0 {
        assert(drain_many(s, k) == s);
    } else {
        drain_one_preserves(s);
        drain_many_preserves(drain_one(s), k - 1);
    }
}

/// Whole-sheaf exchange, depot -> magazine (kernel:
/// `Depot::take_sheaf`): move up to k blocks (k <= MAG_CAP=32 in
/// the kernel) from the depot union into the magazine union, as
/// one locked batch of single moves.
pub open spec fn take_sheaf(s: Slab, k: int) -> Slab {
    refill_many(s, k)
}

/// Whole-sheaf exchange, magazine -> depot (kernel: full `main`
/// sheaf via `Depot::put_sheaf`): move k blocks (k = the full
/// sheaf's length in the kernel) from the magazine union back
/// onto the depot union, as one locked batch of single moves.
pub open spec fn put_sheaf(s: Slab, k: int) -> Slab {
    drain_many(s, k)
}

pub proof fn take_sheaf_preserves(s: Slab, k: int)
    requires
        inv(s),
        k >= 0,
    ensures
        inv(take_sheaf(s, k)) && total(take_sheaf(s, k)) == total(s),
{
    refill_many_preserves(s, k);
    assert(take_sheaf(s, k) == refill_many(s, k));
}

pub proof fn put_sheaf_preserves(s: Slab, k: int)
    requires
        inv(s),
        k >= 0,
    ensures
        inv(put_sheaf(s, k)) && total(put_sheaf(s, k)) == total(s),
{
    drain_many_preserves(s, k);
    assert(put_sheaf(s, k) == drain_many(s, k));
}

/// Drain steps touch neither `allocd` nor the frontier.
pub proof fn drain_many_allocd_frontier(s: Slab, k: int)
    ensures
        drain_many(s, k).allocd == s.allocd && drain_many(s, k).frontier == s.frontier,
    decreases k,
{
    if k <= 0 {
        assert(drain_many(s, k) == s);
    } else {
        if s.mag.len() == 0 {
            assert(drain_one(s) == s);
        } else {
            assert(drain_one(s).allocd == s.allocd);
            assert(drain_one(s).frontier == s.frontier);
        }
        drain_many_allocd_frontier(drain_one(s), k - 1);
        assert(drain_many(s, k) == drain_many(drain_one(s), k - 1));
    }
}

/// A take of >= 1 block from a state holding a free block leaves
/// the magazine non-empty (the kernel pops right after taking).
pub proof fn refill_many_mag_nonempty(s: Slab, k: int)
    requires
        k >= 1,
        s.mag.len() > 0 || s.depot.len() > 0,
    ensures
        refill_many(s, k).mag.len() > 0,
    decreases k,
{
    if k == 1 {
        assert(k - 1 <= 0);
        assert(refill_many(s, k) == refill_many(refill_one(s), k - 1));
        assert(refill_many(refill_one(s), k - 1) == refill_one(s));
        if s.depot.len() == 0 {
            assert(refill_one(s) == s);
        } else {
            assert(refill_one(s).mag == cons_i(s.depot[0], s.mag));
            cons_facts_t(s.depot[0], s.mag);
        }
    } else {
        if s.depot.len() == 0 {
            assert(refill_one(s) == s);
            refill_many_mag_nonempty(s, k - 1);
            assert(refill_many(s, k) == refill_many(refill_one(s), k - 1));
        } else {
            assert(refill_one(s).mag == cons_i(s.depot[0], s.mag));
            cons_facts_t(s.depot[0], s.mag);
            refill_many_mag_nonempty(refill_one(s), k - 1);
            assert(refill_many(s, k) == refill_many(refill_one(s), k - 1));
        }
    }
}

/// Exchange-on-alloc composition: whole-sheaf take, then pop the
/// magazine into `allocd` — invariants and conservation hold.
pub proof fn alloc_exchange_preserves(s: Slab, k: int)
    requires
        inv(s),
        k >= 1,
        s.mag.len() > 0 || s.depot.len() > 0,
    ensures
        inv(alloc_mag(take_sheaf(s, k))) && total(alloc_mag(take_sheaf(s, k))) == total(s),
{
    take_sheaf_preserves(s, k);
    assert(take_sheaf(s, k) == refill_many(s, k));
    refill_many_mag_nonempty(s, k);
    assert(take_sheaf(s, k).mag.len() > 0);
    alloc_mag_preserves(take_sheaf(s, k));
}

/// Exchange-on-free composition: whole-sheaf put of the full
/// magazine, then the guarded free pushes the block into the
/// fresh sheaf — invariants and conservation hold.
pub proof fn free_exchange_preserves(s: Slab, k: int, ptr: int)
    requires
        inv(s),
        mem_i(s.allocd, ptr),
        k >= 0,
    ensures
        inv(dealloc_mag(put_sheaf(s, k), ptr))
            && total(dealloc_mag(put_sheaf(s, k), ptr)) == total(s),
{
    put_sheaf_preserves(s, k);
    assert(put_sheaf(s, k) == drain_many(s, k));
    drain_many_allocd_frontier(s, k);
    assert(mem_i(put_sheaf(s, k).allocd, ptr));
    dealloc_mag_preserves(put_sheaf(s, k), ptr);
}

pub proof fn mem_push_range(base: Seq<int>, lo: int, hi: int, x: int)
    ensures
        mem_i(push_range(base, lo, hi), x) == (mem_i(base, x) || (lo <= x < hi)),
    decreases hi - lo,
{
    if hi <= lo {
        assert(push_range(base, lo, hi) == base);
        assert(mem_i(push_range(base, lo, hi), x) == mem_i(base, x));
    } else {
        mem_push_range(cons_i(lo, base), lo + 1, hi, x);
        mem_cons_i(lo, base, x);
        assert(push_range(base, lo, hi) == push_range(cons_i(lo, base), lo + 1, hi));
        assert(mem_i(push_range(base, lo, hi), x) == (mem_i(base, x) || (lo <= x < hi)));
    }
}

pub proof fn push_range_len(base: Seq<int>, lo: int, hi: int)
    requires
        lo <= hi,
    ensures
        push_range(base, lo, hi).len() == base.len() + (hi - lo),
    decreases hi - lo,
{
    broadcast use group_seq_lemmas;
    if hi <= lo {
        assert(push_range(base, lo, hi) == base);
        assert(push_range(base, lo, hi).len() == base.len() + (hi - lo));
    } else {
        cons_facts_t(lo, base);
        push_range_len(cons_i(lo, base), lo + 1, hi);
        assert(push_range(base, lo, hi) == push_range(cons_i(lo, base), lo + 1, hi));
        assert(push_range(base, lo, hi).len() == base.len() + (hi - lo));
    }
}

pub proof fn push_range_inv(mag: Seq<int>, depot: Seq<int>, allocd: Seq<int>, lo: int, hi: int)
    requires
        nodup_i(mag) && nodup_i(depot) && nodup_i(allocd),
        disjoint_sets(mag, depot) && disjoint_sets(mag, allocd) && disjoint_sets(depot, allocd),
        all_below(mag, lo) && all_below(depot, lo) && all_below(allocd, lo),
        lo <= hi,
    ensures
        nodup_i(mag) && nodup_i(push_range(depot, lo, hi)) && nodup_i(allocd)
            && disjoint_sets(mag, push_range(depot, lo, hi))
            && disjoint_sets(mag, allocd)
            && disjoint_sets(push_range(depot, lo, hi), allocd)
            && all_below(mag, hi) && all_below(push_range(depot, lo, hi), hi) && all_below(allocd, hi),
    decreases hi - lo,
{
    if hi <= lo {
        assert(push_range(depot, lo, hi) == depot);
        assert(all_below(mag, hi));
        assert(all_below(depot, hi));
        assert(all_below(allocd, hi));
    } else {
        assert(push_range(depot, lo, hi) == push_range(cons_i(lo, depot), lo + 1, hi));
        not_mem_of_all_below(depot, lo, lo);
        nodup_cons_i(lo, depot);
        not_mem_of_all_below(mag, lo, lo);
        not_mem_of_all_below(allocd, lo, lo);
        disjoint_cons_right(mag, lo, depot);
        disjoint_cons_left(lo, depot, allocd);
        assert(all_below(mag, lo + 1));
        assert(all_below(depot, lo + 1));
        assert(all_below(allocd, lo + 1));
        all_below_cons_i(lo, depot, lo + 1);
        push_range_inv(mag, cons_i(lo, depot), allocd, lo + 1, hi);
    }
}

pub proof fn carve_alloc_inv(s: Slab, n: int)
    requires
        inv(s),
        n >= 1,
    ensures
        inv(carve_alloc(s, n)) && total(carve_alloc(s, n)) == total(s) + n,
{
    broadcast use group_seq_lemmas;
    assert(carve_alloc(s, n).depot == push_range(s.depot, s.frontier + 1, s.frontier + n));
    assert(carve_alloc(s, n).allocd == cons_i(s.frontier, s.allocd));
    assert(carve_alloc(s, n).frontier == s.frontier + n);
    push_range_len(s.depot, s.frontier + 1, s.frontier + n);
    assert(disjoint_sets(s.mag, s.depot));
    assert(disjoint_sets(s.mag, s.allocd));
    assert(disjoint_sets(s.depot, s.allocd));
    assert(all_below(s.mag, s.frontier + 1));
    assert(all_below(s.depot, s.frontier + 1));
    assert(all_below(s.allocd, s.frontier + 1));
    push_range_inv(s.mag, s.depot, s.allocd, s.frontier + 1, s.frontier + n);
    not_mem_of_all_below(s.allocd, s.frontier, s.frontier);
    nodup_cons_i(s.frontier, s.allocd);
    not_mem_of_all_below(s.mag, s.frontier, s.frontier);
    disjoint_cons_right(s.mag, s.frontier, s.allocd);
    assert forall|x: int| mem_i(push_range(s.depot, s.frontier + 1, s.frontier + n), x)
        implies !mem_i(cons_i(s.frontier, s.allocd), x) by {
        mem_push_range(s.depot, s.frontier + 1, s.frontier + n, x);
        mem_cons_i(s.frontier, s.allocd, x);
        if mem_i(s.depot, x) {
            assert(!mem_i(s.allocd, x));
            all_below_mem_i(s.depot, s.frontier, x);
            assert(x != s.frontier);
        } else {
            assert(x >= s.frontier + 1);
            not_mem_of_all_below_ge(s.allocd, s.frontier, x);
            assert(x != s.frontier);
        }
        assert(!mem_i(cons_i(s.frontier, s.allocd), x));
    }
    assert(all_below(s.allocd, s.frontier + n));
    all_below_cons_i(s.frontier, s.allocd, s.frontier + n);
    assert(all_below(s.mag, s.frontier + n));
    assert(total(carve_alloc(s, n)) == total(s) + n);
    assert(inv(carve_alloc(s, n)));
}

} // verus!

fn main() {}
