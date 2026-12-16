//! Formal verification of per-CPU run-queue dispatch invariants.
//!
//! Models the abstract behaviour of
//! `crates/kernel/src/sched_rq.rs` (`PerCpuRunQueue::pick_next` /
//! `enqueue`) and the key order of `crates/kernel/src/sched_rb.rs`
//! (key = (vruntime, tid); leftmost = minimum).
//!
//! Scope (audit C1 — standalone hand-copied model, like every module in
//! this directory):
//! - The queue is an abstract sorted sequence. The intrusive RB-tree
//!   pointer surgery in sched_rb.rs is NOT modelled; sortedness is an
//!   assumption on the sequence (the kernel maintains it by descent
//!   insert and checks it with `debug_validate`).
//! - `insert_sorted` models the enqueue position only through
//!   membership/uniqueness; that the result stays sorted is NOT proved
//!   here (stated as a scope limit, cf. epoll.rs).
//! - Modelled: key order totality/transitivity; pick returns a
//!   non-stopped entry and every smaller-key entry is stopped
//!   (stopped-skip rule), or None iff all stopped; enqueue of an
//!   already-linked tid is a no-op (single-owner guard); enqueue of a
//!   fresh tid adds exactly that entry and preserves tid uniqueness.
//! - Not modelled: vruntime accounting, stealing, wake boosts, locks.

use vstd::prelude::*;
use vstd::seq_lib::*;
use vstd::seq::*;

verus! {

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ent {
    pub dl: u64,
    pub vr: u64,
    pub tid: u64,
    pub stopped: bool,
}

pub open spec fn key_less(a: Ent, b: Ent) -> bool {
    // EEVDF earliest-deadline-first: (deadline, vruntime, tid).
    a.dl < b.dl || (a.dl == b.dl && (a.vr < b.vr || (a.vr == b.vr && a.tid < b.tid)))
}

pub open spec fn key_eq(a: Ent, b: Ent) -> bool {
    a.dl == b.dl && a.vr == b.vr && a.tid == b.tid
}

/// cons = prepend (kernel insertion at the sorted position).
pub open spec fn cons(a: Ent, rest: Seq<Ent>) -> Seq<Ent> {
    seq![a].add(rest)
}

pub open spec fn tail(s: Seq<Ent>) -> Seq<Ent> {
    s.subrange(1, s.len() as int)
}

/// Membership, by recursion on head/tail.
pub open spec fn mem(s: Seq<Ent>, x: Ent) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0] == x || mem(tail(s), x)
    }
}

/// Sorted strictly by key, adjacent formulation (head < next, then tail).
pub open spec fn sorted(s: Seq<Ent>) -> bool
    decreases s.len(),
{
    if s.len() <= 1 {
        true
    } else {
        key_less(s[0], s[1]) && sorted(tail(s))
    }
}

/// No entry has tid `tid`.
pub open spec fn no_tid(s: Seq<Ent>, tid: u64) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        true
    } else {
        s[0].tid != tid && no_tid(tail(s), tid)
    }
}

/// Tid uniqueness, head/tail formulation.
pub open spec fn tids_unique(s: Seq<Ent>) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        true
    } else {
        no_tid(tail(s), s[0].tid) && tids_unique(tail(s))
    }
}

pub open spec fn any_tid(s: Seq<Ent>, tid: u64) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0].tid == tid || any_tid(tail(s), tid)
    }
}

// ---------------------------------------------------------- unfolding lemmas

pub proof fn cons_facts(a: Ent, rest: Seq<Ent>)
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
            implies #[trigger] c.subrange(1, c.len() as int)[i] == rest[i] by {
            assert(c.subrange(1, c.len() as int)[i] == c[1 + i]);
            assert(c[1 + i] == rest[i]);
        }
        assert(c.subrange(1, c.len() as int) =~= rest);
    }
}

pub proof fn mem_cons(a: Ent, rest: Seq<Ent>, x: Ent)
    ensures mem(cons(a, rest), x) == (a == x || mem(rest, x)),
{
    cons_facts(a, rest);
    assert(mem(cons(a, rest), x) == (a == x || mem(rest, x)));
}

pub proof fn mem_unfold(s: Seq<Ent>, x: Ent)
    requires s.len() > 0,
    ensures mem(s, x) == (s[0] == x || mem(tail(s), x)),
{
    assert(mem(s, x) == (s[0] == x || mem(tail(s), x)));
}

pub proof fn no_tid_cons(a: Ent, rest: Seq<Ent>, tid: u64)
    ensures no_tid(cons(a, rest), tid) == (a.tid != tid && no_tid(rest, tid)),
{
    cons_facts(a, rest);
    assert(no_tid(cons(a, rest), tid) == (a.tid != tid && no_tid(rest, tid)));
}

pub proof fn tids_unique_cons(a: Ent, rest: Seq<Ent>)
    ensures tids_unique(cons(a, rest)) == (no_tid(rest, a.tid) && tids_unique(rest)),
{
    cons_facts(a, rest);
    assert(tids_unique(cons(a, rest)) == (no_tid(rest, a.tid) && tids_unique(rest)));
}

pub proof fn sorted_tail(s: Seq<Ent>)
    requires sorted(s), s.len() >= 1,
    ensures sorted(tail(s)),
    decreases s.len(),
{
    broadcast use group_seq_lemmas;
    if s.len() == 1 {
        assert(tail(s).len() == 0);
        assert(sorted(tail(s)));
    } else {
        assert(sorted(s) == (key_less(s[0], s[1]) && sorted(tail(s))));
    }
}

pub proof fn sorted_head_next(s: Seq<Ent>)
    requires sorted(s), s.len() >= 2,
    ensures key_less(s[0], s[1]) && sorted(tail(s)),
{
    assert(sorted(s));
}

// ------------------------------------------------------------- key order

pub proof fn key_less_asym(a: Ent, b: Ent)
    ensures !(key_less(a, b) && key_less(b, a)),
{
    let (adl, avr, atid, bdl, bvr, btid) = (a.dl, a.vr, a.tid, b.dl, b.vr, b.tid);
    assert(key_less(a, b) == (adl < bdl || (adl == bdl && (avr < bvr || (avr == bvr && atid < btid)))));
    assert(key_less(b, a) == (bdl < adl || (bdl == adl && (bvr < avr || (bvr == avr && btid < atid)))));
    assert(!((adl < bdl || (adl == bdl && (avr < bvr || (avr == bvr && atid < btid))))
        && (bdl < adl || (bdl == adl && (bvr < avr || (bvr == avr && btid < atid)))))) by (bit_vector);
}

pub proof fn key_less_trans(a: Ent, b: Ent, c: Ent)
    requires key_less(a, b), key_less(b, c),
    ensures key_less(a, c),
{
    let (adl, avr, atid, bdl, bvr, btid, cdl, cvr, ctid) =
        (a.dl, a.vr, a.tid, b.dl, b.vr, b.tid, c.dl, c.vr, c.tid);
    assert(key_less(a, b) == (adl < bdl || (adl == bdl && (avr < bvr || (avr == bvr && atid < btid)))));
    assert(key_less(b, c) == (bdl < cdl || (bdl == cdl && (bvr < cvr || (bvr == cvr && btid < ctid)))));
    assert(key_less(a, c) == (adl < cdl || (adl == cdl && (avr < cvr || (avr == cvr && atid < ctid)))));
    if adl < bdl && bdl < cdl {
        assert(adl < cdl);
    } else if adl < bdl && bdl == cdl {
        assert(adl < cdl);
    } else if adl == bdl && bdl < cdl {
        assert(adl < cdl);
    } else {
        // adl == bdl == cdl: reduce to (vr, tid) lexicographic transitivity.
        assert(adl == cdl);
        if avr < bvr && bvr < cvr {
            assert(avr < cvr);
        } else if avr < bvr && bvr == cvr {
            assert(avr < cvr);
        } else if avr == bvr && bvr < cvr {
            assert(avr < cvr);
        } else {
            assert(avr == cvr);
            assert(atid < ctid);
        }
    }
}

pub proof fn key_less_total(a: Ent, b: Ent)
    ensures key_less(a, b) || key_less(b, a) || key_eq(a, b),
{
    let (adl, avr, atid, bdl, bvr, btid) = (a.dl, a.vr, a.tid, b.dl, b.vr, b.tid);
    assert(key_less(a, b) == (adl < bdl || (adl == bdl && (avr < bvr || (avr == bvr && atid < btid)))));
    assert(key_less(b, a) == (bdl < adl || (bdl == adl && (bvr < avr || (bvr == avr && btid < atid)))));
    assert(key_eq(a, b) == (adl == bdl && avr == bvr && atid == btid));
    if adl < bdl {
        assert(key_less(a, b));
    } else if bdl < adl {
        assert(key_less(b, a));
    } else if avr < bvr {
        assert(adl == bdl);
        assert(key_less(a, b));
    } else if bvr < avr {
        assert(adl == bdl);
        assert(key_less(b, a));
    } else if atid < btid {
        assert(adl == bdl);
        assert(avr == bvr);
        assert(key_less(a, b));
    } else if btid < atid {
        assert(adl == bdl);
        assert(avr == bvr);
        assert(key_less(b, a));
    } else {
        assert(adl == bdl);
        assert(avr == bvr);
        assert(atid == btid);
        assert(key_eq(a, b));
    }
}

/// Sortedness consequence: the head's key is below every tail member.
pub proof fn sorted_head_lt_mem(s: Seq<Ent>, e: Ent)
    requires sorted(s), s.len() >= 2, mem(tail(s), e),
    ensures key_less(s[0], e),
    decreases s.len(),
{
    sorted_head_next(s);
    if e == s[1] {
        // adjacent pair from sortedness
    } else {
        assert(tail(s).len() >= 1);
        mem_unfold(tail(s), e);
        assert(mem(tail(tail(s)), e));
        assert(tail(s).len() >= 2); // else tail(tail)=empty, mem false
        sorted_tail(s);
        sorted_head_lt_mem(tail(s), e);
        key_less_trans(s[0], s[1], e);
    }
}

// ----------------------------------------------------------------- pick

/// First non-stopped entry in sequence order (the stopped-skip pick).
pub open spec fn first_nonstopped(s: Seq<Ent>) -> Option<Ent>
    decreases s.len(),
{
    if s.len() == 0 {
        None
    } else if !s[0].stopped {
        Some(s[0])
    } else {
        first_nonstopped(tail(s))
    }
}

pub proof fn first_nonstopped_none_all_stopped(s: Seq<Ent>, e: Ent)
    requires first_nonstopped(s) == None, mem(s, e),
    ensures e.stopped,
    decreases s.len(),
{
    mem_unfold(s, e);
    assert(s[0].stopped);
    if !(s[0] == e) {
        first_nonstopped_none_all_stopped(tail(s), e);
    }
}

pub proof fn first_nonstopped_some_min(s: Seq<Ent>, x: Ent)
    requires sorted(s), first_nonstopped(s) == Some(x),
    ensures
        !x.stopped,
        mem(s, x),
        forall|e: Ent| mem(s, e) && key_less(e, x) ==> e.stopped,
    decreases s.len(),
{
    if !s[0].stopped {
        assert(x == s[0]);
        assert forall|e: Ent| mem(s, e) && key_less(e, x) implies e.stopped
        by {
            if e == x {
                assert(!(key_less(e, x)));
                key_less_asym(e, x);
            } else {
                mem_unfold(s, e);
                assert(mem(tail(s), e));
                assert(s.len() >= 2);
                sorted_head_lt_mem(s, e);
                assert(key_less(x, e));
                key_less_asym(e, x);
            }
        }
    } else {
        assert(sorted(tail(s)));
        first_nonstopped_some_min(tail(s), x);
        assert forall|e: Ent| mem(s, e) && key_less(e, x) implies e.stopped
        by {
            if e == s[0] {
                assert(s[0].stopped);
            } else {
                mem_unfold(s, e);
                assert(mem(tail(s), e));
            }
        }
    }
}

// ------------------------------------------------------------- enqueue

/// Sorted-position insert (position modelled; see scope note).
pub open spec fn insert_sorted(s: Seq<Ent>, e: Ent) -> Seq<Ent>
    decreases s.len(),
{
    if s.len() == 0 {
        seq![e]
    } else if key_less(e, s[0]) {
        cons(e, s)
    } else {
        cons(s[0], insert_sorted(tail(s), e))
    }
}

/// Enqueue with the single-owner guard: linked tid => no-op.
pub open spec fn enqueue(s: Seq<Ent>, e: Ent) -> Seq<Ent> {
    if any_tid(s, e.tid) {
        s
    } else {
        insert_sorted(s, e)
    }
}

pub proof fn enqueue_present_noop(s: Seq<Ent>, e: Ent)
    requires any_tid(s, e.tid),
    ensures enqueue(s, e) == s,
{
    assert(enqueue(s, e) == s);
}

pub proof fn mem_insert_sorted(s: Seq<Ent>, e: Ent, x: Ent)
    ensures mem(insert_sorted(s, e), x) == (mem(s, x) || x == e),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(mem(Seq::<Ent>::empty(), x) == false);
        assert(seq![e] == cons(e, Seq::<Ent>::empty()));
        mem_cons(e, Seq::<Ent>::empty(), x);
        assert(mem(seq![e], x) == (e == x));
    } else if key_less(e, s[0]) {
        mem_cons(e, s, x);
        assert(insert_sorted(s, e) == cons(e, s));
    } else {
        mem_insert_sorted(tail(s), e, x);
        mem_cons(s[0], insert_sorted(tail(s), e), x);
        mem_unfold(s, x);
        assert(insert_sorted(s, e) == cons(s[0], insert_sorted(tail(s), e)));
    }
}

pub proof fn enqueue_absent_mem(s: Seq<Ent>, e: Ent, x: Ent)
    requires !any_tid(s, e.tid),
    ensures mem(enqueue(s, e), x) == (mem(s, x) || x == e),
{
    assert(enqueue(s, e) == insert_sorted(s, e));
    mem_insert_sorted(s, e, x);
}

pub proof fn any_tid_iff_not_no_tid(s: Seq<Ent>, tid: u64)
    ensures any_tid(s, tid) == !no_tid(s, tid),
    decreases s.len(),
{
    if s.len() > 0 {
        any_tid_iff_not_no_tid(tail(s), tid);
    }
}

pub proof fn no_tid_insert_sorted(s: Seq<Ent>, e: Ent, tid: u64)
    requires no_tid(s, tid), e.tid != tid,
    ensures no_tid(insert_sorted(s, e), tid),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(seq![e] == cons(e, Seq::<Ent>::empty()));
        no_tid_cons(e, Seq::<Ent>::empty(), tid);
        assert(no_tid(Seq::<Ent>::empty(), tid));
        assert(no_tid(seq![e], tid));
    } else if key_less(e, s[0]) {
        assert(insert_sorted(s, e) == cons(e, s));
        no_tid_cons(e, s, tid);
        assert(no_tid(s, tid));
    } else {
        no_tid_insert_sorted(tail(s), e, tid);
        assert(insert_sorted(s, e) == cons(s[0], insert_sorted(tail(s), e)));
        no_tid_cons(s[0], insert_sorted(tail(s), e), tid);
        // head tid != tid from no_tid(s, tid) unfolding
        assert(s[0].tid != tid);
    }
}

pub proof fn tids_unique_insert_sorted(s: Seq<Ent>, e: Ent)
    requires tids_unique(s), no_tid(s, e.tid),
    ensures tids_unique(insert_sorted(s, e)),
    decreases s.len(),
{
    if s.len() == 0 {
        tids_unique_cons(e, Seq::<Ent>::empty());
        assert(no_tid(Seq::<Ent>::empty(), e.tid));
        assert(tids_unique(Seq::<Ent>::empty()));
    } else if key_less(e, s[0]) {
        assert(insert_sorted(s, e) == cons(e, s));
        tids_unique_cons(e, s);
        assert(no_tid(s, e.tid));
    } else {
        tids_unique_insert_sorted(tail(s), e);
        assert(insert_sorted(s, e) == cons(s[0], insert_sorted(tail(s), e)));
        tids_unique_cons(s[0], insert_sorted(tail(s), e));
        // head tid absent from insert(tail): absent from tail (unique)
        // and != e.tid (no_tid s).
        assert(no_tid(tail(s), s[0].tid));
        assert(s[0].tid != e.tid);
        no_tid_insert_sorted(tail(s), e, s[0].tid);
    }
}

pub proof fn tids_unique_enqueue(s: Seq<Ent>, e: Ent)
    requires tids_unique(s),
    ensures tids_unique(enqueue(s, e)),
{
    if any_tid(s, e.tid) {
        assert(enqueue(s, e) == s);
    } else {
        assert(enqueue(s, e) == insert_sorted(s, e));
        any_tid_iff_not_no_tid(s, e.tid);
        assert(no_tid(s, e.tid));
        tids_unique_insert_sorted(s, e);
    }
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
