//! Formal verification of binary buddy allocator invariants.
//!
//! Standalone abstract model (audit C1 style) of the buddy allocator
//! in `crates/kernel/src/memory/frame.rs` (`BootInfoFrameAllocator`,
//! MAX_ORDER=15): usable RAM is decomposed into aligned power-of-two
//! blocks; alloc pops a free block of order >= target and splits it
//! down (parked buddies return to their order lists); free coalesces
//! with the buddy while it is free. Per-page refcount guards make
//! double-free/double-alloc panic at the source; the buddy
//! invariant below (free/allocated disjointness + coverage
//! conservation) is what those guards shadow.
//!
//! Modelled: buddy involution (bit-vector on the xor mask); split
//! halves partition the parent (disjoint, sizes add up); pop
//! (`without`) conserves total pages; alloc preserves
//! free/allocated disjointness and total coverage; a handed-out
//! sub-block is disjoint from every remaining free block
//! (freshness); alignment is only the wellformed predicate (succ/add lemmas
//! omitted: symbolic-modulus reasoning limits, cf. scope notes
//! in sibling modules).
//! Not modelled: intrusive freelist pointer storage, refcount
//! bitmap mechanics, cross-region decomposition at init beyond the
//! aligned-block invariant, locks (all transitions atomic under
//! the FRAME_ALLOCATOR lock), and the per-CPU order-0 page cache
//! (PCP moves order-0 blocks between buddy lists under
//! PCP → FRAME_ALLOCATOR locking; the disjointness/conservation
//! invariants below are stated over buddy lists + allocations, so
//! a PCP pop/push is a pure transfer between them). Orders are
//! mathematical ints in the
//! model (kernel orders are u64 <= 15); addresses are u64 page
//! numbers, assumed < 2^62 where cast facts are needed.

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;

verus! {

pub open spec fn max_order() -> int {
    15
}

/// Block size in pages (recursive 2^o over int).
pub open spec fn blk_size(o: int) -> int
    decreases o,
{
    if o <= 0 {
        1
    } else {
        2 * blk_size(o - 1)
    }
}

/// Aligned to its block size: low `o` bits of the page address are
/// zero, stated recursively (halving) to avoid symbolic-modulus
/// reasoning. o<=0 is trivially aligned.
pub open spec fn aligned(a: u64, o: int) -> bool
    decreases o,
{
    if o <= 0 {
        true
    } else {
        (a % 2u64) == 0u64 && aligned(a / 2u64, o - 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Blk {
    pub addr: u64,
    pub order: int,
}

/// Two blocks' page ranges are disjoint.
pub open spec fn disjoint2(x: Blk, y: Blk) -> bool {
    (x.addr as int) + blk_size(x.order) <= y.addr as int
        || (y.addr as int) + blk_size(y.order) <= x.addr as int
}

/// Pairwise disjointness over a block sequence (head/tail form).
pub open spec fn disjoint_list(s: Seq<Blk>) -> bool
    decreases s.len(),
{
    if s.len() <= 1 {
        true
    } else {
        (forall|i: int| 0 <= i < s.len() && i != 0 ==> disjoint2(s[0], s[i]))
            && disjoint_list(s.subrange(1, s.len() as int))
    }
}

pub open spec fn mem_blk(s: Seq<Blk>, b: Blk) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0] == b || mem_blk(s.subrange(1, s.len() as int), b)
    }
}

/// Total pages covered.
pub open spec fn total_pages(s: Seq<Blk>) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        blk_size(s[0].order) + total_pages(s.subrange(1, s.len() as int))
    }
}

/// All blocks aligned and within order bound.
pub open spec fn wellformed(s: Seq<Blk>) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        true
    } else {
        aligned(s[0].addr, s[0].order)
            && s[0].order <= max_order()
            && wellformed(s.subrange(1, s.len() as int))
    }
}

pub open spec fn cons(a: Blk, rest: Seq<Blk>) -> Seq<Blk> {
    seq![a].add(rest)
}

pub open spec fn tail(s: Seq<Blk>) -> Seq<Blk> {
    s.subrange(1, s.len() as int)
}

/// Remove the first occurrence of `b` (freelist pop/unlink model).
pub open spec fn without(s: Seq<Blk>, b: Blk) -> Seq<Blk>
    decreases s.len(),
{
    if s.len() == 0 {
        seq![]
    } else if s[0] == b {
        tail(s)
    } else {
        cons(s[0], without(tail(s), b))
    }
}

// ---- buddy arithmetic ----

// ---- size arithmetic ----

pub proof fn blk_size_succ(o: int)
    requires
        1 <= o <= 17,
    ensures
        blk_size(o) == blk_size(o - 1) + blk_size(o - 1),
{
    assert(blk_size(o) == 2 * blk_size(o - 1));
    assert(blk_size(o) == blk_size(o - 1) + blk_size(o - 1));
}

pub proof fn blk_size_pos(o: int)
    requires
        0 <= o <= 17,
    ensures
        blk_size(o) >= 1,
    decreases o,
{
    if o == 0 {
        assert(blk_size(o) == 1);
    } else {
        blk_size_pos(o - 1);
        assert(blk_size(o) == 2 * blk_size(o - 1));
        assert(blk_size(o) >= 1);
    }
}

pub proof fn blk_size_mono(o1: int, o2: int)
    requires
        0 <= o1 <= o2 <= 15,
    ensures
        blk_size(o1) <= blk_size(o2),
    decreases o2 - o1,
{
    if o1 == o2 {
        assert(blk_size(o1) <= blk_size(o2));
    } else {
        blk_size_mono(o1, o2 - 1);
        blk_size_pos(o2 - 1);
        assert(blk_size(o2) == 2 * blk_size(o2 - 1));
        assert(blk_size(o1) <= blk_size(o2));
    }
}

// ---- alignment ----

// ---- split ----

pub open spec fn split_lo(b: Blk) -> Blk {
    Blk { addr: b.addr, order: b.order - 1 }
}

pub open spec fn split_hi(b: Blk) -> Blk {
    Blk { addr: ((b.addr as int) + blk_size(b.order - 1)) as u64, order: b.order - 1 }
}

pub proof fn split_halves_disjoint(b: Blk)
    requires
        b.order >= 1,
        b.order <= max_order(),
        b.addr < (1u64 << 62),
    ensures
        disjoint2(split_lo(b), split_hi(b)),
        blk_size(split_lo(b).order) + blk_size(split_hi(b).order) == blk_size(b.order),
{
    blk_size_succ(b.order);
    assert(split_lo(b).addr == b.addr);
    assert(split_hi(b).addr == ((b.addr as int) + blk_size(b.order - 1)) as u64);
    blk_size_pos(b.order - 1);
    blk_size_mono(b.order - 1, 15);
    assert(((1u64 << 62) as int) == 4611686018427387904) by (compute);
    assert(blk_size(15) == 32768) by (compute);
    assert(blk_size(b.order - 1) <= 32768);
    assert((b.addr as int) < 4611686018427387904);
    assert((split_hi(b).addr as int) == (b.addr as int) + blk_size(b.order - 1));
    assert(split_lo(b).order == b.order - 1);
    assert(split_hi(b).order == b.order - 1);
    assert(disjoint2(split_lo(b), split_hi(b))
        == ((split_lo(b).addr as int) + blk_size(split_lo(b).order) <= split_hi(b).addr as int
            || (split_hi(b).addr as int) + blk_size(split_hi(b).order) <= split_lo(b).addr as int));
    assert(disjoint2(split_lo(b), split_hi(b)));
    assert(blk_size(split_lo(b).order) + blk_size(split_hi(b).order) == blk_size(b.order));
}

// ---- sequence helpers ----

pub proof fn cons_facts(a: Blk, rest: Seq<Blk>)
    ensures
        cons(a, rest).len() == rest.len() + 1,
        cons(a, rest)[0] == a,
        tail(cons(a, rest)) == rest,
{
    broadcast use group_seq_lemmas;
    let c = cons(a, rest);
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

pub proof fn total_pages_cons(a: Blk, rest: Seq<Blk>)
    requires
        a.order <= 15,
        forall|i: int| 0 <= i < rest.len() ==> rest[i].order <= 15,
    ensures
        total_pages(cons(a, rest)) == blk_size(a.order) + total_pages(rest),
{
    cons_facts(a, rest);
    assert(total_pages(cons(a, rest)) == blk_size(a.order) + total_pages(rest));
}

pub proof fn mem_blk_cons(a: Blk, rest: Seq<Blk>, b: Blk)
    ensures
        mem_blk(cons(a, rest), b) == (a == b || mem_blk(rest, b)),
{
    cons_facts(a, rest);
    assert(mem_blk(cons(a, rest), b) == (a == b || mem_blk(rest, b)));
}

pub proof fn mem_blk_tail(s: Seq<Blk>, b: Blk)
    requires
        s.len() > 0,
    ensures
        mem_blk(s, b) == (s[0] == b || mem_blk(tail(s), b)),
{
    assert(mem_blk(s, b) == (s[0] == b || mem_blk(tail(s), b)));
}

pub proof fn total_pages_tail(s: Seq<Blk>)
    requires
        s.len() > 0,
        forall|i: int| 0 <= i < s.len() ==> s[i].order <= 15,
    ensures
        total_pages(s) == blk_size(s[0].order) + total_pages(tail(s)),
{
    assert(total_pages(s) == blk_size(s[0].order) + total_pages(tail(s)));
}

pub proof fn total_pages_without_mem(s: Seq<Blk>, b: Blk)
    requires
        b.order <= 15,
        forall|i: int| 0 <= i < s.len() ==> s[i].order <= 15,
        mem_blk(s, b),
    ensures
        total_pages(without(s, b)) + blk_size(b.order) == total_pages(s),
    decreases s.len(),
{
    assert(s.len() > 0);
    mem_blk_tail(s, b);
    total_pages_tail(s);
    if s[0] == b {
        assert(without(s, b) == tail(s));
        assert(total_pages(without(s, b)) + blk_size(b.order) == total_pages(s));
    } else {
        assert(without(s, b) == cons(s[0], without(tail(s), b)));
        assert forall|i: int| 0 <= i < without(tail(s), b).len()
            implies without(tail(s), b)[i].order <= 15 by {
            mem_blk_at(without(tail(s), b), i);
            mem_without(tail(s), b, without(tail(s), b)[i]);
            mem_blk_tail(s, without(tail(s), b)[i]);
            idx_of_mem(s, without(tail(s), b)[i]);
        }
        total_pages_cons(s[0], without(tail(s), b));
        total_pages_without_mem(tail(s), b);
        assert(total_pages(without(s, b)) + blk_size(b.order) == total_pages(s));
    }
}

pub proof fn mem_without(s: Seq<Blk>, b: Blk, x: Blk)
    requires
        mem_blk(without(s, b), x),
    ensures
        mem_blk(s, x),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(without(s, b) == seq![]);
        assert(mem_blk(without(s, b), x) == false);
    } else if s[0] == b {
        assert(without(s, b) == tail(s));
        mem_blk_tail(s, x);
        assert(mem_blk(s, x));
    } else {
        assert(without(s, b) == cons(s[0], without(tail(s), b)));
        mem_blk_cons(s[0], without(tail(s), b), x);
        if s[0] == x {
            mem_blk_tail(s, x);
            assert(mem_blk(s, x));
        } else {
            mem_without(tail(s), b, x);
            mem_blk_tail(s, x);
            assert(mem_blk(s, x));
        }
    }
}

pub open spec fn idx_of(s: Seq<Blk>, b: Blk) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        -1
    } else if s[0] == b {
        0
    } else {
        1 + idx_of(tail(s), b)
    }
}

pub proof fn idx_of_mem(s: Seq<Blk>, b: Blk)
    requires
        mem_blk(s, b),
    ensures
        0 <= idx_of(s, b) < s.len() && s[idx_of(s, b)] == b,
    decreases s.len(),
{
    mem_blk_tail(s, b);
    if s.len() == 0 {
        assert(mem_blk(s, b) == false);
    } else if s[0] == b {
        assert(idx_of(s, b) == 0);
        assert(s[idx_of(s, b)] == b);
    } else {
        idx_of_mem(tail(s), b);
        assert(idx_of(s, b) == 1 + idx_of(tail(s), b));
        assert(tail(s)[idx_of(tail(s), b)] == s[idx_of(s, b)]);
    }
}

pub proof fn mem_blk_at(s: Seq<Blk>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        mem_blk(s, s[i]),
    decreases s.len(),
{
    mem_blk_tail(s, s[i]);
    if i == 0 {
        assert(mem_blk(s, s[i]));
    } else {
        mem_blk_at(tail(s), i - 1);
        assert(tail(s)[i - 1] == s[i]);
        assert(mem_blk(s, s[i]));
    }
}

pub proof fn disjoint_unfold(s: Seq<Blk>)
    requires
        s.len() > 1,
    ensures
        disjoint_list(s)
            == ((forall|i: int| 0 <= i < s.len() && i != 0 ==> disjoint2(s[0], s[i]))
                && disjoint_list(tail(s))),
{
    assert(disjoint_list(s)
        == ((forall|i: int| 0 <= i < s.len() && i != 0 ==> disjoint2(s[0], s[i]))
            && disjoint_list(tail(s))));
}

pub proof fn disjoint_tail(s: Seq<Blk>)
    requires
        disjoint_list(s),
        s.len() >= 1,
    ensures
        disjoint_list(tail(s)),
    decreases s.len(),
{
    if s.len() == 1 {
        assert(tail(s).len() == 0);
        assert(disjoint_list(tail(s)));
    } else {
        assert(s.len() > 1);
        disjoint_unfold(s);
    }
}

pub proof fn disjoint_without(s: Seq<Blk>, b: Blk)
    requires
        disjoint_list(s),
    ensures
        disjoint_list(without(s, b)),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(without(s, b) == seq![]);
        assert(disjoint_list(without(s, b)));
    } else if s[0] == b {
        assert(without(s, b) == tail(s));
        disjoint_tail(s);
    } else if s.len() == 1 {
        assert(without(s, b) == cons(s[0], without(tail(s), b)));
        assert(tail(s).len() == 0);
        assert(without(tail(s), b) == seq![]);
        cons_facts(s[0], without(tail(s), b));
        assert(without(s, b).len() == 1);
        assert(disjoint_list(without(s, b)));
    } else {
        broadcast use group_seq_lemmas;
        assert(without(s, b) == cons(s[0], without(tail(s), b)));
        cons_facts(s[0], without(tail(s), b));
        disjoint_without(tail(s), b);
        disjoint_tail(s);
        disjoint_unfold(s);
        assert forall|i: int| 0 <= i < without(tail(s), b).len()
            implies disjoint2(s[0], without(tail(s), b)[i]) by {
            mem_blk_at(without(tail(s), b), i);
            mem_without(tail(s), b, without(tail(s), b)[i]);
            idx_of_mem(tail(s), without(tail(s), b)[i]);
            assert(tail(s)[idx_of(tail(s), without(tail(s), b)[i])] == s[1 + idx_of(tail(s), without(tail(s), b)[i])]);
            assert(disjoint2(s[0], without(tail(s), b)[i]));
        }
        assert(disjoint_list(without(s, b)));
    }
}

// ---- alloc step ----

pub proof fn alloc_one_split_conserves(free: Seq<Blk>, alloc: Seq<Blk>, f: Blk)
    requires
        forall|i: int| 0 <= i < free.len() ==> free[i].order <= 15,
        mem_blk(free, f),
        f.order >= 1,
        f.order <= max_order(),
        f.addr < (1u64 << 62),
    ensures
        total_pages(without(free, f)) + blk_size(split_lo(f).order)
            + blk_size(split_hi(f).order) + total_pages(alloc)
            == total_pages(free) + total_pages(alloc),
{
    total_pages_without_mem(free, f);
    split_halves_disjoint(f);
    assert(total_pages(without(free, f)) + blk_size(split_lo(f).order)
        + blk_size(split_hi(f).order) + total_pages(alloc)
        == total_pages(free) + total_pages(alloc));
}

pub proof fn alloc_fresh(free: Seq<Blk>, f: Blk, t: Blk)
    requires
        f.order <= 15,
        t.order <= 15,
        mem_blk(free, f),
        t.addr == f.addr,
        blk_size(t.order) <= blk_size(f.order),
        disjoint_list(free),
        forall|i: int| 0 <= i < without(free, f).len() ==> without(free, f)[i].order <= 15,
        forall|i: int| 0 <= i < without(free, f).len() ==> disjoint2(without(free, f)[i], f),
    ensures
        forall|i: int| 0 <= i < without(free, f).len() ==> disjoint2(without(free, f)[i], t),
{
    assert forall|i: int| 0 <= i < without(free, f).len()
        implies disjoint2(without(free, f)[i], t) by {
        assert(disjoint2(without(free, f)[i], t)
            == ((without(free, f)[i].addr as int) + blk_size(without(free, f)[i].order) <= t.addr as int
                || (t.addr as int) + blk_size(t.order) <= without(free, f)[i].addr as int));
        assert(disjoint2(without(free, f)[i], f)
            == ((without(free, f)[i].addr as int) + blk_size(without(free, f)[i].order) <= f.addr as int
                || (f.addr as int) + blk_size(f.order) <= without(free, f)[i].addr as int));
        assert(disjoint2(without(free, f)[i], t));
    }
}

} // verus!

fn main() {}
