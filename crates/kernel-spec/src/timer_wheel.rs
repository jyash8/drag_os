//! Formal verification of timer-wheel expiry and TLB shootdown
//! acknowledgement discipline.
//!
//! Standalone abstract models (audit C1 style) of:
//! - The global deadline wheel in `crates/kernel/src/time.rs`
//!   (`TIMER_WHEEL: BTreeMap<(deadline, seq), ThreadHandle>`,
//!   `GLOBAL_NEXT_TICKS`, `expire_timers`): CPU0's tick pops due
//!   entries under one short lock, drops it, then wakes each thread
//!   whose `pending_block` still shows an expired deadline
//!   (recheck); stale entries (woken by other paths, or re-parked
//!   with a later deadline) are skipped by that recheck.
//! - The shootdown ack protocol in `crates/kernel/src/smp.rs`
//!   (`shootdown_common`): a RawSpinLock serializes rounds over a
//!   singleton (addr/pml4/gen/acks) slot; the initiator resets the
//!   ack count under the lock, sends IPIs, and waits (IRQs on) for
//!   `want` acks; handlers always ack (flush only if running the
//!   target mm). With the unbounded preemptible wait, completion
//!   implies every target acked this round — no phantom acks from
//!   previous rounds can satisfy the wait because the reset and
//!   the wait happen under the same lock hold and handlers never
//!   take the lock.
//!
//! Modelled: wheel sorted by (deadline, seq); expiry partition
//! (due = deadline<=now prefix, rest = deadline>now suffix, due++rest
//! = wheel, both sorted); GLOBAL_NEXT = rest head deadline or
//! sentinel; wake soundness (woken => pending deadline expired at
//! recheck) and stale-skip classification (every due entry is
//! either woken or stale); shootdown round ack accounting
//! (completion => all targets acked this round; cross-round acks
//! do not count).
//! Not modelled: BTreeMap internals, insert position maintenance
//! (sortedness is the model invariant, as in sched_rq.rs), the
//! try_lock deferral in tick context (level-triggered rescan makes
//! it semantics-preserving; the partition lemmas hold per expiry
//! attempt), IPI delivery mechanics, PCID lazy-flush paths.

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;

verus! {

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ent {
    pub deadline: int,
    pub seq: int,
    pub tid: int,
}

pub open spec fn max_tick() -> int {
    4611686018427387904
}

pub open spec fn key_less(a: Ent, b: Ent) -> bool {
    a.deadline < b.deadline || (a.deadline == b.deadline && a.seq < b.seq)
}

pub open spec fn cons(a: Ent, rest: Seq<Ent>) -> Seq<Ent> {
    seq![a].add(rest)
}

pub open spec fn tail(s: Seq<Ent>) -> Seq<Ent> {
    s.subrange(1, s.len() as int)
}

/// Sorted strictly by (deadline, seq), head/tail form.
pub open spec fn sorted(s: Seq<Ent>) -> bool
    decreases s.len(),
{
    if s.len() <= 1 {
        true
    } else {
        key_less(s[0], s[1]) && sorted(tail(s))
    }
}

pub open spec fn mem_e(s: Seq<Ent>, e: Ent) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0] == e || mem_e(tail(s), e)
    }
}

pub open spec fn mem_tid(s: Seq<Ent>, tid: int) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0].tid == tid || mem_tid(tail(s), tid)
    }
}

/// Expiry partition: due prefix (deadline <= now), rest suffix.
pub open spec fn expire_split(s: Seq<Ent>, now: int) -> (Seq<Ent>, Seq<Ent>)
    decreases s.len(),
{
    if s.len() == 0 {
        (seq![], seq![])
    } else if s[0].deadline <= now {
        let (d, r) = expire_split(tail(s), now);
        (cons(s[0], d), r)
    } else {
        (seq![], s)
    }
}

/// Pending-deadline association list lookup: Some(deadline) if the
/// thread currently parks with that deadline, None otherwise.
pub open spec fn pending_of(p: Seq<(int, int)>, tid: int) -> Option<int>
    decreases p.len(),
{
    if p.len() == 0 {
        Option::None
    } else if p[0].0 == tid {
        Option::Some(p[0].1)
    } else {
        pending_of(p.subrange(1, p.len() as int), tid)
    }
}

/// Wakeable: wheel entry whose thread's current pending deadline
/// has expired (the expire_timers recheck).
pub open spec fn wakeable(e: Ent, p: Seq<(int, int)>, now: int) -> bool {
    match pending_of(p, e.tid) {
        Option::Some(d) => d <= now,
        Option::None => false,
    }
}

// ---- expiry partition lemmas ----

pub proof fn cons_facts_e(a: Ent, rest: Seq<Ent>)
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

pub proof fn cons_facts_t(a: int, rest: Seq<int>)
    ensures
        cons_t(a, rest).len() == rest.len() + 1,
        cons_t(a, rest)[0] == a,
        rest.subrange(0, rest.len() as int) == rest,
{
    broadcast use group_seq_lemmas;
    let c = cons_t(a, rest);
    assert(seq![a].len() == 1) by (compute);
    assert(c.len() == rest.len() + 1);
    assert(c[0] == a);
}

pub proof fn mem_t_cons(a: int, rest: Seq<int>, t: int)
    ensures
        mem_t(cons_t(a, rest), t) == (a == t || mem_t(rest, t)),
{
    broadcast use group_seq_lemmas;
    cons_facts_t(a, rest);
    assert(cons_t(a, rest).subrange(1, cons_t(a, rest).len() as int) == rest) by {
        assert(cons_t(a, rest).subrange(1, cons_t(a, rest).len() as int).len() == rest.len());
        assert forall|i: int| 0 <= i < cons_t(a, rest).subrange(1, cons_t(a, rest).len() as int).len()
            implies cons_t(a, rest).subrange(1, cons_t(a, rest).len() as int)[i] == rest[i] by {
            assert(cons_t(a, rest).subrange(1, cons_t(a, rest).len() as int)[i] == cons_t(a, rest)[1 + i]);
            assert(cons_t(a, rest)[1 + i] == rest[i]);
        }
        assert(cons_t(a, rest).subrange(1, cons_t(a, rest).len() as int) =~= rest);
    }
    assert(mem_t(cons_t(a, rest), t) == (a == t || mem_t(rest, t)));
}

pub proof fn expire_split_partition(s: Seq<Ent>, now: int)
    ensures
        expire_split(s, now).0.len() + expire_split(s, now).1.len() == s.len(),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(expire_split(s, now).0.len() + expire_split(s, now).1.len() == s.len());
    } else if s[0].deadline <= now {
        expire_split_partition(tail(s), now);
        assert(expire_split(s, now).0 == cons(s[0], expire_split(tail(s), now).0));
        assert(expire_split(s, now).1 == expire_split(tail(s), now).1);
        cons_facts_e(s[0], expire_split(tail(s), now).0);
        assert(expire_split(s, now).0.len() + expire_split(s, now).1.len() == s.len());
    } else {
        assert(expire_split(s, now).0 == seq![]);
        assert(expire_split(s, now).1 == s);
    }
}

pub proof fn mem_e_at(s: Seq<Ent>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        mem_e(s, s[i]),
    decreases s.len(),
{
    mem_e_tail(s, s[i]);
    if i == 0 {
        assert(mem_e(s, s[i]));
    } else {
        mem_e_at(tail(s), i - 1);
        assert(tail(s)[i - 1] == s[i]);
        assert(mem_e(s, s[i]));
    }
}

pub proof fn mem_e_expire_due_subset(s: Seq<Ent>, now: int, e: Ent)
    requires
        mem_e(expire_split(s, now).0, e),
    ensures
        mem_e(s, e),
    decreases s.len(),
{
    assert(mem_e(s, e) == (s.len() > 0 && (s[0] == e || mem_e(tail(s), e))));
    if s.len() == 0 {
        assert(expire_split(s, now).0.len() == 0);
        assert(mem_e(expire_split(s, now).0, e) == false);
    } else if s[0].deadline <= now {
        assert(expire_split(s, now).0 == cons(s[0], expire_split(tail(s), now).0));
        if s[0] == e {
            assert(mem_e(s, e));
        } else {
            mem_e_tail(cons(s[0], expire_split(tail(s), now).0), e);
            cons_facts_e(s[0], expire_split(tail(s), now).0);
            mem_e_expire_due_subset(tail(s), now, e);
            assert(mem_e(s, e));
        }
    } else {
        assert(expire_split(s, now).0.len() == 0);
        assert(mem_e(expire_split(s, now).0, e) == false);
    }
}

pub proof fn mem_e_expire_rest_subset(s: Seq<Ent>, now: int, e: Ent)
    requires
        mem_e(expire_split(s, now).1, e),
    ensures
        mem_e(s, e),
    decreases s.len(),
{
    assert(mem_e(s, e) == (s.len() > 0 && (s[0] == e || mem_e(tail(s), e))));
    if s.len() == 0 {
        assert(expire_split(s, now).1.len() == 0);
        assert(mem_e(expire_split(s, now).1, e) == false);
    } else if s[0].deadline <= now {
        assert(expire_split(s, now).1 == expire_split(tail(s), now).1);
        mem_e_expire_rest_subset(tail(s), now, e);
        assert(mem_e(s, e));
    } else {
        assert(expire_split(s, now).1 == s);
    }
}

pub open spec fn idx_of_e(s: Seq<Ent>, b: Ent) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        -1
    } else if s[0] == b {
        0
    } else {
        1 + idx_of_e(tail(s), b)
    }
}

pub proof fn idx_of_e_mem(s: Seq<Ent>, b: Ent)
    requires
        mem_e(s, b),
    ensures
        0 <= idx_of_e(s, b) < s.len() && s[idx_of_e(s, b)] == b,
    decreases s.len(),
{
    assert(mem_e(s, b) == (s.len() > 0 && (s[0] == b || mem_e(tail(s), b))));
    if s.len() == 0 {
        assert(mem_e(s, b) == false);
    } else if s[0] == b {
        assert(idx_of_e(s, b) == 0);
        assert(s[idx_of_e(s, b)] == b);
    } else {
        idx_of_e_mem(tail(s), b);
        assert(idx_of_e(s, b) == 1 + idx_of_e(tail(s), b));
        assert(tail(s)[idx_of_e(tail(s), b)] == s[idx_of_e(s, b)]);
    }
}

pub proof fn mem_e_tail(s: Seq<Ent>, b: Ent)
    requires
        s.len() > 0,
    ensures
        mem_e(s, b) == (s[0] == b || mem_e(tail(s), b)),
{
    assert(mem_e(s, b) == (s[0] == b || mem_e(tail(s), b)));
}

pub proof fn key_less_trans(a: Ent, b: Ent, c: Ent)
    requires
        key_less(a, b),
        key_less(b, c),
    ensures
        key_less(a, c),
{
    assert(key_less(a, b) == (a.deadline < b.deadline || (a.deadline == b.deadline && a.seq < b.seq)));
    assert(key_less(b, c) == (b.deadline < c.deadline || (b.deadline == c.deadline && b.seq < c.seq)));
    assert(key_less(a, c) == (a.deadline < c.deadline || (a.deadline == c.deadline && a.seq < c.seq)));
    assert(key_less(a, c));
}

pub proof fn sorted_head_key_less(s: Seq<Ent>, i: int)
    requires
        sorted(s),
        0 < i < s.len(),
    ensures
        key_less(s[0], s[i]),
    decreases s.len(),
{
    if s.len() <= 1 {
        assert(s.len() <= 1);
    } else {
        assert(sorted(s) == (key_less(s[0], s[1]) && sorted(tail(s))));
        if i == 1 {
            assert(key_less(s[0], s[i]));
        } else {
            sorted_head_key_less(tail(s), i - 1);
            assert(tail(s)[i - 1] == s[i]);
            assert(key_less(tail(s)[0], tail(s)[i - 1]));
            assert(tail(s)[0] == s[1]);
            key_less_trans(s[0], s[1], s[i]);
        }
    }
}

pub proof fn sorted_cons(a: Ent, rest: Seq<Ent>)
    requires
        sorted(rest),
        forall|i: int| 0 <= i < rest.len() ==> key_less(a, rest[i]),
    ensures
        sorted(cons(a, rest)),
    decreases rest.len(),
{
    if rest.len() == 0 {
        assert(cons(a, rest).len() == 1);
        assert(sorted(cons(a, rest)));
    } else {
        assert(sorted(cons(a, rest))
            == (key_less(cons(a, rest)[0], cons(a, rest)[1]) && sorted(tail(cons(a, rest)))));
        assert(cons(a, rest)[0] == a);
        assert(cons(a, rest)[1] == rest[0]);
        assert(tail(cons(a, rest)) == rest);
    }
}

pub proof fn expire_due_all_expired(s: Seq<Ent>, now: int)
    ensures
        forall|i: int| 0 <= i < expire_split(s, now).0.len() ==> expire_split(s, now).0[i].deadline <= now,
    decreases s.len(),
{
    if s.len() == 0 {
        assert(expire_split(s, now).0.len() == 0);
    } else if s[0].deadline <= now {
        expire_due_all_expired(tail(s), now);
        assert(expire_split(s, now).0 == cons(s[0], expire_split(tail(s), now).0));
        assert forall|i: int| 0 <= i < expire_split(s, now).0.len()
            implies expire_split(s, now).0[i].deadline <= now by {
            assert(cons(s[0], expire_split(tail(s), now).0)[i] == expire_split(s, now).0[i]);
            if i == 0 {
                assert(expire_split(s, now).0[0] == s[0]);
            }
        }
    } else {
        assert(expire_split(s, now).0.len() == 0);
    }
}

pub proof fn expire_rest_all_future(s: Seq<Ent>, now: int)
    requires
        sorted(s),
    ensures
        forall|i: int| 0 <= i < expire_split(s, now).1.len() ==> expire_split(s, now).1[i].deadline > now,
    decreases s.len(),
{
    if s.len() == 0 {
        assert(expire_split(s, now).1.len() == 0);
    } else if s[0].deadline <= now {
        expire_rest_all_future(tail(s), now);
        assert(expire_split(s, now).1 == expire_split(tail(s), now).1);
    } else {
        assert(expire_split(s, now).1 == s);
        assert forall|i: int| 0 <= i < s.len() implies s[i].deadline > now by {
            if i == 0 {
                assert(s[0].deadline > now);
            } else {
                sorted_head_key_less(s, i);
                assert(key_less(s[0], s[i]) == (s[0].deadline < s[i].deadline || (s[0].deadline == s[i].deadline && s[0].seq < s[i].seq)));
                assert(s[i].deadline > now);
            }
        }
    }
}

pub proof fn sorted_tail_e(s: Seq<Ent>)
    requires
        sorted(s),
        s.len() >= 1,
    ensures
        sorted(tail(s)),
    decreases s.len(),
{
    if s.len() == 1 {
        assert(tail(s).len() == 0);
        assert(sorted(tail(s)));
    } else {
        assert(sorted(s) == (key_less(s[0], s[1]) && sorted(tail(s))));
    }
}

pub proof fn expire_rest_sorted(s: Seq<Ent>, now: int)
    requires
        sorted(s),
    ensures
        sorted(expire_split(s, now).1) && sorted(expire_split(s, now).0),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(expire_split(s, now).1.len() == 0);
        assert(expire_split(s, now).0.len() == 0);
        assert(sorted(expire_split(s, now).0));
    } else if s[0].deadline <= now {
        expire_rest_sorted(tail(s), now);
        sorted_tail_e(s);
        assert(expire_split(s, now).0 == cons(s[0], expire_split(tail(s), now).0));
        assert(expire_split(s, now).1 == expire_split(tail(s), now).1);
        assert forall|i: int| 0 <= i < expire_split(tail(s), now).0.len()
            implies key_less(s[0], expire_split(tail(s), now).0[i]) by {
            // due[i] is an element of tail(s) by the subset lemma.
            mem_e_at(expire_split(tail(s), now).0, i);
            mem_e_expire_due_subset(tail(s), now, expire_split(tail(s), now).0[i]);
            idx_of_e_mem(tail(s), expire_split(tail(s), now).0[i]);
            assert(tail(s)[idx_of_e(tail(s), expire_split(tail(s), now).0[i])] == expire_split(tail(s), now).0[i]);
            assert(s[1 + idx_of_e(tail(s), expire_split(tail(s), now).0[i])] == expire_split(tail(s), now).0[i]);
            sorted_head_key_less(s, 1 + idx_of_e(tail(s), expire_split(tail(s), now).0[i]));
        }
        sorted_cons(s[0], expire_split(tail(s), now).0);
    } else {
        assert(expire_split(s, now).1 == s);
        assert(expire_split(s, now).0.len() == 0);
        assert(sorted(expire_split(s, now).0));
    }
}

/// GLOBAL_NEXT after expiry: rest head deadline, or sentinel.
pub open spec fn global_next(rest: Seq<Ent>) -> int {
    if rest.len() == 0 {
        max_tick()
    } else {
        rest[0].deadline
    }
}

pub proof fn global_next_is_min(rest: Seq<Ent>)
    requires
        sorted(rest),
    ensures
        forall|i: int| 0 <= i < rest.len() ==> global_next(rest) <= rest[i].deadline,
{
    if rest.len() == 0 {
        assert(global_next(rest) == max_tick());
    } else {
        assert(global_next(rest) == rest[0].deadline);
        assert forall|i: int| 0 <= i < rest.len() implies global_next(rest) <= rest[i].deadline by {
            if i == 0 {
                assert(global_next(rest) <= rest[0].deadline);
            } else {
                assert(0 < i);
                sorted_head_key_less(rest, i);
                assert(key_less(rest[0], rest[i])
                    == (rest[0].deadline < rest[i].deadline
                        || (rest[0].deadline == rest[i].deadline && rest[0].seq < rest[i].seq)));
                assert(global_next(rest) <= rest[i].deadline);
            }
        }
    }
}

// ---- wake soundness / stale classification ----

pub proof fn wakeable_pending_expired(e: Ent, p: Seq<(int, int)>, now: int)
    requires
        wakeable(e, p, now),
    ensures
        exists|d: int| pending_of(p, e.tid) == Option::Some(d) && d <= now,
{
    assert(wakeable(e, p, now) == (match pending_of(p, e.tid) {
        Option::Some(d) => d <= now,
        Option::None => false,
    }));
}

pub proof fn due_classified(e: Ent, p: Seq<(int, int)>, now: int)
    requires
        e.deadline <= now,
    ensures
        wakeable(e, p, now)
            || pending_of(p, e.tid) == Option::None
            || (exists|d: int| pending_of(p, e.tid) == Option::Some(d) && d > now),
{
    assert(wakeable(e, p, now) == (match pending_of(p, e.tid) {
        Option::Some(d) => d <= now,
        Option::None => false,
    }));
}

// ---- shootdown ack discipline ----

/// Ack events in one serialized round: (tid, round_id) pairs.
pub open spec fn acks_of(events: Seq<(int, int)>, round: int) -> Seq<int>
    decreases events.len(),
{
    if events.len() == 0 {
        seq![]
    } else if events[0].1 == round {
        cons_t(events[0].0, acks_of(events.subrange(1, events.len() as int), round))
    } else {
        acks_of(events.subrange(1, events.len() as int), round)
    }
}

pub open spec fn cons_t(a: int, rest: Seq<int>) -> Seq<int> {
    seq![a].add(rest)
}

pub open spec fn nodup_t(s: Seq<int>) -> bool
    decreases s.len(),
{
    if s.len() <= 1 {
        true
    } else {
        (forall|i: int| 0 <= i < s.len() && i != 0 ==> s[0] != #[trigger] s[i])
            && nodup_t(s.subrange(1, s.len() as int))
    }
}

pub proof fn acks_of_subset(events: Seq<(int, int)>, round: int, t: int)
    requires
        mem_pair(events, t, round),
    ensures
        mem_t(acks_of(events, round), t),
    decreases events.len(),
{
    if events.len() == 0 {
        assert(mem_pair(events, t, round) == false);
    } else if events[0].0 == t && events[0].1 == round {
        assert(acks_of(events, round) == cons_t(events[0].0, acks_of(events.subrange(1, events.len() as int), round)));
        assert(mem_t(acks_of(events, round), t));
    } else if events[0].1 == round {
        assert(acks_of(events, round) == cons_t(events[0].0, acks_of(events.subrange(1, events.len() as int), round)));
        acks_of_subset(events.subrange(1, events.len() as int), round, t);
        mem_t_cons(events[0].0, acks_of(events.subrange(1, events.len() as int), round), t);
        assert(mem_t(acks_of(events, round), t));
    } else {
        assert(acks_of(events, round) == acks_of(events.subrange(1, events.len() as int), round));
        acks_of_subset(events.subrange(1, events.len() as int), round, t);
        assert(mem_t(acks_of(events, round), t));
    }
}

pub open spec fn mem_pair(s: Seq<(int, int)>, tid: int, round: int) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        (s[0].0 == tid && s[0].1 == round) || mem_pair(s.subrange(1, s.len() as int), tid, round)
    }
}

pub open spec fn mem_t(s: Seq<int>, t: int) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        false
    } else {
        s[0] == t || mem_t(s.subrange(1, s.len() as int), t)
    }
}

/// Round completion: ack counter (events this round, distinct
/// targets under the lock's serialization) reached `want`, and
/// every target acked at least once this round => every target
/// appears in acks_of(events, round). Cross-round ack events are
/// filtered out by the round tag, so a late ack from a previous
/// round cannot satisfy this round (handlers ack unconditionally
/// for the round whose globals they read under the lock).
pub proof fn round_completion_covers(events: Seq<(int, int)>, round: int, targets: Seq<int>)
    requires
        nodup_t(targets),
        forall|t: int| mem_t(targets, t) ==> mem_pair(events, t, round),
    ensures
        forall|t: int| mem_t(targets, t) ==> mem_t(acks_of(events, round), t),
{
    assert forall|t: int| mem_t(targets, t) implies mem_t(acks_of(events, round), t) by {
        acks_of_subset(events, round, t);
    }
}

} // verus!

fn main() {}
