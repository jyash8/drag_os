//! Formal verification of the mm rwlock reader table (F0 fix): an abstract
//! miniature (audit C1 style) of `MmLockState { readers, readers_overflow,
//! reader_table }` in `crates/kernel/src/tasks/mm_lock.rs`, with `int`
//! counters and an unbounded `Seq<Entry { tid, count }>` for the 16-slot array.
//!
//! Proved: `acquire` preserves `inv`, adds exactly one reader and makes the
//! caller a holder (`holds`); `release(tid, count)` preserves `inv` and never
//! lets `readers` go negative -- its no-match arm touches NO counter (the
//! property the verifier's FAIL on the first F0 draft broke); `reclaim` of a
//! dead holder preserves `inv` and clears `holds`; `holds` implies
//! `readers >= 1`; `zero_readers_empty`: `readers == 0` means an empty table.
//!
//! Scope limits: the spinlock, `Arc<Thread>` identity (keyed here by tid),
//! the fault-stash normalization and the writer wait loop are not modelled;
//! `int` does not wrap (u32 counts only differ past 2^32 holds, excluded by
//! `readers == total + overflow`); `release` beyond an entry's remaining
//! count falls into the no-match arm, mirroring the kernel fallback.

use vstd::prelude::*;
use vstd::seq_lib::*;
use vstd::seq::*;

verus! {

pub struct Entry {
    pub tid: int,
    pub count: int,
}

pub struct State {
    pub readers: int,
    pub overflow: int,
    pub table: Seq<Entry>,
}

pub open spec fn total(s: Seq<Entry>) -> int
    decreases s.len()
{
    if s.len() == 0 {
        0
    } else {
        s[0].count + total(s.subrange(1, s.len() as int))
    }
}

pub open spec fn inv(st: State) -> bool {
    &&& st.table.len() <= 16
    &&& st.overflow >= 0
    &&& st.readers == total(st.table) + st.overflow
    &&& forall|i: int| 0 <= i < st.table.len() ==> #[trigger] st.table[i].count >= 1
    &&& forall|i: int, j: int|
        0 <= i < j < st.table.len()
            ==> #[trigger] st.table[i].tid != #[trigger] st.table[j].tid
}

pub open spec fn all_nonneg(s: Seq<Entry>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> #[trigger] s[i].count >= 0
}

// ── arithmetic lemmas over total() ──────────────────────────────────────

proof fn lemma_total_concat(a: Seq<Entry>, b: Seq<Entry>)
    ensures total(a + b) == total(a) + total(b)
    decreases a.len()
{
    if a.len() == 0 {
        assert(a + b =~= b);
    } else {
        assert((a + b)[0] == a[0]);
        assert((a + b).subrange(1, (a + b).len() as int) =~= a.subrange(1, a.len() as int) + b);
        lemma_total_concat(a.subrange(1, a.len() as int), b);
        assert(total(a) == a[0].count + total(a.subrange(1, a.len() as int)));
    }
}

proof fn lemma_total_split(s: Seq<Entry>, k: int)
    requires 0 <= k <= s.len()
    ensures total(s) == total(s.subrange(0, k)) + total(s.subrange(k, s.len() as int))
{
    assert(s =~= s.subrange(0, k) + s.subrange(k, s.len() as int));
    lemma_total_concat(s.subrange(0, k), s.subrange(k, s.len() as int));
}

proof fn lemma_total_nonneg(s: Seq<Entry>)
    requires all_nonneg(s)
    ensures total(s) >= 0
    decreases s.len()
{
    if s.len() == 0 {
    } else {
        assert forall|i: int| 0 <= i < s.len() - 1 implies #[trigger] s.subrange(1, s.len() as int)[i].count >= 0 by {
            assert(s.subrange(1, s.len() as int)[i] == s[i + 1]);
        };
        lemma_total_nonneg(s.subrange(1, s.len() as int));
    }
}

proof fn lemma_total_positive(s: Seq<Entry>)
    requires s.len() > 0, forall|i: int| 0 <= i < s.len() ==> #[trigger] s[i].count >= 1
    ensures total(s) >= 1
    decreases s.len()
{
    assert(s[0].count >= 1);
    assert(total(s) == s[0].count + total(s.subrange(1, s.len() as int)));
    if s.len() == 1 {
        assert(s.subrange(1, s.len() as int) =~= Seq::<Entry>::empty());
    } else {
        assert forall|i: int| 0 <= i < s.len() - 1 implies #[trigger] s.subrange(1, s.len() as int)[i].count >= 1 by {
            assert(s.subrange(1, s.len() as int)[i] == s[i + 1]);
        };
        lemma_total_positive(s.subrange(1, s.len() as int));
    }
}

// ── find(): first attributed index of a tid, or -1 ───────────────────
pub open spec fn find_from(s: Seq<Entry>, tid: int, i: int) -> int
    decreases s.len() - i
{
    if i >= s.len() {
        -1
    } else if s[i].tid == tid {
        i
    } else {
        find_from(s, tid, i + 1)
    }
}
pub open spec fn find(s: Seq<Entry>, tid: int) -> int {
    find_from(s, tid, 0)
}
/// The tid is attributed an entry (kernel `find_reader` hit).
pub open spec fn holds(s: Seq<Entry>, tid: int) -> bool {
    find(s, tid) != -1
}
pub open spec fn no_match(s: Seq<Entry>, tid: int, i: int) -> bool {
    forall|j: int| i <= j < s.len() ==> #[trigger] s[j].tid != tid
}
/// Bounds, soundness, and absence: the result is -1 or a valid matching
/// index, and it is -1 exactly when nothing in [i, len) matches.
proof fn find_from_algebra(s: Seq<Entry>, tid: int, i: int)
    requires 0 <= i <= s.len()
    ensures
        -1 <= find_from(s, tid, i) < s.len(),
        find_from(s, tid, i) >= 0 ==> s[find_from(s, tid, i)].tid == tid,
        find_from(s, tid, i) == -1 ==> no_match(s, tid, i),
        no_match(s, tid, i) ==> find_from(s, tid, i) == -1,
    decreases s.len() - i
{
    if i == s.len() {
        assert(find_from(s, tid, i) == -1);
    } else if s[i].tid == tid {
        assert(find_from(s, tid, i) == i);
    } else {
        assert(find_from(s, tid, i) == find_from(s, tid, i + 1)); find_from_algebra(s, tid, i + 1);
    }
}
/// A matching entry at j >= i guarantees a hit.
proof fn find_from_hit(s: Seq<Entry>, tid: int, i: int, j: int)
    requires 0 <= i <= j < s.len(), s[j].tid == tid
    ensures find_from(s, tid, i) != -1
    decreases j - i
{
    if i == j {
        assert(find_from(s, tid, i) == i);
    } else if s[i].tid == tid {
        assert(find_from(s, tid, i) == i);
    } else {
        assert(find_from(s, tid, i) == find_from(s, tid, i + 1)); find_from_hit(s, tid, i + 1, j);
    }
}

// ── total() under push / update / remove ─────────────────────────────
proof fn lemma_total_singleton(e: Entry)
    ensures total(seq![e]) == e.count
{
    let s = seq![e];
    assert(s.len() == 1);
    assert(s[0] == e);
    assert(s.subrange(1, s.len() as int) =~= Seq::<Entry>::empty());
    assert(total(s) == s[0].count + total(s.subrange(1, s.len() as int)));
    assert(total(Seq::<Entry>::empty()) == 0);
}
proof fn lemma_total_push(s: Seq<Entry>, e: Entry)
    ensures total(s.push(e)) == total(s) + e.count
{
    assert(s.push(e) =~= s + seq![e]);
    lemma_total_concat(s, seq![e]); lemma_total_singleton(e);
}
proof fn lemma_total_tail(s: Seq<Entry>, i: int)
    requires 0 <= i < s.len()
    ensures total(s.subrange(i, s.len() as int)) == s[i].count + total(s.subrange(i + 1, s.len() as int))
{
    assert(s.subrange(i, s.len() as int) =~= seq![s[i]] + s.subrange(i + 1, s.len() as int));
    lemma_total_concat(seq![s[i]], s.subrange(i + 1, s.len() as int)); lemma_total_singleton(s[i]);
}
proof fn lemma_total_remove(s: Seq<Entry>, i: int)
    requires 0 <= i < s.len()
    ensures total(s.subrange(0, i) + s.subrange(i + 1, s.len() as int)) == total(s) - s[i].count
{
    lemma_total_split(s, i); lemma_total_tail(s, i);
    lemma_total_concat(s.subrange(0, i), s.subrange(i + 1, s.len() as int));
}
proof fn lemma_total_update(s: Seq<Entry>, i: int, e: Entry)
    requires 0 <= i < s.len()
    ensures total(s.update(i, e)) == total(s) - s[i].count + e.count
{
    assert(s.update(i, e) =~= s.subrange(0, i) + seq![e] + s.subrange(i + 1, s.len() as int));
    lemma_total_split(s, i); lemma_total_tail(s, i);
    lemma_total_concat(s.subrange(0, i), seq![e]);
    lemma_total_concat(s.subrange(0, i) + seq![e], s.subrange(i + 1, s.len() as int)); lemma_total_singleton(e);
}
proof fn lemma_total_at(s: Seq<Entry>, i: int)
    requires 0 <= i < s.len(), forall|j: int| 0 <= j < s.len() ==> #[trigger] s[j].count >= 0
    ensures total(s) >= s[i].count
{
    lemma_total_split(s, i); lemma_total_tail(s, i);
    lemma_total_nonneg(s.subrange(0, i)); lemma_total_nonneg(s.subrange(i + 1, s.len() as int));
}

// ── main theorem ─────────────────────────────────────────────────────
/// A writer that observed `readers == 0` sees an empty attribution table:
/// no thread can be falsely accused of holding a read, and none holds one.
/// (No read hold exists without an entry -- holds is exactly "an entry for
/// the tid exists" -- and every entry counts >= 1.)
proof fn zero_readers_empty(st: State)
    requires inv(st), st.readers == 0
    ensures st.table.len() == 0, st.overflow == 0
{
    assert forall|i: int| 0 <= i < st.table.len() implies #[trigger] st.table[i].count >= 0 by {}
    lemma_total_nonneg(st.table);
    assert(total(st.table) == 0);
    if st.table.len() > 0 {
        lemma_total_positive(st.table);
    }
    assert(st.overflow == 0);
}

// ── acquire / release / reclaim ─────────────────────────────────────
/// One read acquire: bump the caller's entry, create it, or overflow.
pub open spec fn acquire(st: State, tid: int) -> State {
    let i = find(st.table, tid);
    if i >= 0 {
        State { readers: st.readers + 1, overflow: st.overflow, table: st.table.update(i, Entry { tid: st.table[i].tid, count: st.table[i].count + 1 }) }
    } else if st.table.len() < 16 {
        State { readers: st.readers + 1, overflow: st.overflow, table: st.table.push(Entry { tid: tid, count: 1 }) }
    } else {
        State { readers: st.readers + 1, overflow: st.overflow + 1, table: st.table }
    }
}
/// One read release of `count` holds. No matching entry (or a count the
/// entry cannot cover): touch NO counter -- the leak arm.
pub open spec fn release(st: State, tid: int, count: int) -> State {
    let i = find(st.table, tid);
    if i == -1 || count <= 0 || st.table[i].count < count {
        st
    } else if st.table[i].count == count {
        State { readers: st.readers - count, overflow: st.overflow, table: st.table.subrange(0, i) + st.table.subrange(i + 1, st.table.len() as int) }
    } else {
        State { readers: st.readers - count, overflow: st.overflow, table: st.table.update(i, Entry { tid: st.table[i].tid, count: st.table[i].count - count }) }
    }
}
/// Reclaim a provably dead holder's whole count: exactly a release of the
/// entry's full count (kernel `reclaim_if_dead` takes the entry).
pub open spec fn reclaim(st: State, tid: int) -> State {
    let i = find(st.table, tid);
    if i == -1 {
        st
    } else {
        release(st, tid, st.table[i].count)
    }
}
proof fn acquire_preserves(st: State, tid: int)
    requires inv(st)
    ensures inv(acquire(st, tid)), acquire(st, tid).readers == st.readers + 1,
        st.table.len() < 16 ==> holds(acquire(st, tid).table, tid)
{
    let t = st.table; let i = find(t, tid);
    if i >= 0 {
        find_from_algebra(t, tid, 0);
        let e = Entry { tid: t[i].tid, count: t[i].count + 1 }; let t2 = t.update(i, e);
        assert(acquire(st, tid) == State { readers: st.readers + 1, overflow: st.overflow, table: t2 });
        lemma_total_update(t, i, e);
        assert(total(t2) == total(t) + 1);
        assert forall|j: int| 0 <= j < t2.len() implies #[trigger] t2[j].count >= 1 by {
            if j == i { assert(t2[j] == e); } else { assert(t2[j] == t[j]); } }
        assert forall|j: int, k: int| 0 <= j < k < t2.len() implies #[trigger] t2[j].tid != #[trigger] t2[k].tid by {
            if j == i { assert(t2[j] == e); assert(t2[k] == t[k]); }
            else if k == i { assert(t2[j] == t[j]); assert(t2[k] == e); }
            else { assert(t2[j] == t[j]); assert(t2[k] == t[k]); } }
        find_from_hit(t2, tid, 0, i);
        assert(holds(t2, tid));
        assert(inv(acquire(st, tid)));
    } else if t.len() < 16 {
        let e = Entry { tid: tid, count: 1 }; let t2 = t.push(e);
        assert(acquire(st, tid) == State { readers: st.readers + 1, overflow: st.overflow, table: t2 });
        lemma_total_push(t, e);
        assert(total(t2) == total(t) + 1);
        find_from_algebra(t, tid, 0);
        assert(find_from(t, tid, 0) == -1);
        assert forall|j: int| 0 <= j < t.len() implies #[trigger] t[j].tid != tid by {}
        assert forall|j: int| 0 <= j < t2.len() implies #[trigger] t2[j].count >= 1 by {
            if j < t.len() { assert(t2[j] == t[j]); } else { assert(j == t.len()); assert(t2[j] == e); } }
        assert forall|j: int, k: int| 0 <= j < k < t2.len() implies #[trigger] t2[j].tid != #[trigger] t2[k].tid by {
            if k < t.len() { assert(t2[j] == t[j]); assert(t2[k] == t[k]); }
            else { assert(k == t.len()); assert(t2[k] == e); assert(t2[j] == t[j]); } }
        find_from_hit(t2, tid, 0, t.len() as int);
        assert(holds(t2, tid));
        assert(inv(acquire(st, tid)));
    } else {
        assert(acquire(st, tid) == State { readers: st.readers + 1, overflow: st.overflow + 1, table: t });
        assert(inv(acquire(st, tid)));
    }
}
proof fn release_preserves(st: State, tid: int, count: int)
    requires inv(st)
    ensures inv(release(st, tid, count)), release(st, tid, count).readers >= 0,
        find(st.table, tid) == -1 ==> release(st, tid, count).readers == st.readers
{
    let t = st.table; let i = find(t, tid); find_from_algebra(t, tid, 0);
    if i == -1 || count <= 0 || t[i].count < count {
        // Leak arm: no counter is touched.
        assert(release(st, tid, count) == st);
        lemma_total_nonneg(t);
        assert(st.readers >= 0);
    } else if t[i].count == count {
        let r = t.subrange(0, i) + t.subrange(i + 1, t.len() as int);
        assert(release(st, tid, count) == State { readers: st.readers - count, overflow: st.overflow, table: r });
        lemma_total_remove(t, i);
        lemma_total_at(t, i);
        assert(st.readers - count >= 0);
        assert forall|j: int| 0 <= j < r.len() implies #[trigger] r[j].count >= 1 by {
            if j < i { assert(r[j] == t[j]); } else { assert(r[j] == t[j + 1]); } }
        assert forall|j: int, k: int| 0 <= j < k < r.len() implies #[trigger] r[j].tid != #[trigger] r[k].tid by {
            if k < i { assert(r[j] == t[j]); assert(r[k] == t[k]); }
            else if j < i { assert(r[j] == t[j]); assert(r[k] == t[k + 1]); }
            else { assert(r[j] == t[j + 1]); assert(r[k] == t[k + 1]); } }
        assert(inv(release(st, tid, count)));
    } else {
        let e = Entry { tid: t[i].tid, count: t[i].count - count }; let t2 = t.update(i, e);
        assert(release(st, tid, count) == State { readers: st.readers - count, overflow: st.overflow, table: t2 });
        lemma_total_update(t, i, e);
        lemma_total_at(t, i);
        assert(e.count >= 1);
        assert(st.readers - count >= 0);
        assert forall|j: int| 0 <= j < t2.len() implies #[trigger] t2[j].count >= 1 by {
            if j == i { assert(t2[j] == e); } else { assert(t2[j] == t[j]); } }
        assert forall|j: int, k: int| 0 <= j < k < t2.len() implies #[trigger] t2[j].tid != #[trigger] t2[k].tid by {
            if j == i { assert(t2[j] == e); assert(t2[k] == t[k]); }
            else if k == i { assert(t2[j] == t[j]); assert(t2[k] == e); }
            else { assert(t2[j] == t[j]); assert(t2[k] == t[k]); } }
        assert(inv(release(st, tid, count)));
    }
}
proof fn subrange_before(s: Seq<Entry>, i: int, j: int)
    requires 0 <= j < i <= s.len()
    ensures s.subrange(0, i)[j] == s[j]
{}
proof fn distinct_at(s: Seq<Entry>, a: int, b: int)
    requires 0 <= a < b < s.len(),
        forall|i: int, j: int| 0 <= i < j < s.len() ==> #[trigger] s[i].tid != #[trigger] s[j].tid
    ensures s[a].tid != s[b].tid
{
}
proof fn reclaim_preserves(st: State, tid: int)
    requires inv(st)
    ensures inv(reclaim(st, tid)), !holds(reclaim(st, tid).table, tid), reclaim(st, tid).readers >= 0
{
    let t = st.table; let i = find(t, tid);
    if i == -1 {
        assert(reclaim(st, tid) == st); lemma_total_nonneg(t); assert(st.readers >= 0);
    } else {
        find_from_algebra(t, tid, 0); assert(i < t.len());
        assert(t[i].count >= 1); assert(t[i].tid == tid); assert(release(st, tid, t[i].count) == reclaim(st, tid));
        release_preserves(st, tid, t[i].count);
        let r = t.subrange(0, i) + t.subrange(i + 1, t.len() as int); assert(r.len() == t.len() - 1);
        assert(release(st, tid, t[i].count).table == r);
        assert forall|j: int| 0 <= j < r.len() implies #[trigger] r[j].tid != tid by {
            if j < i {
                subrange_before(t, i, j); assert(r[j] == t[j]); assert(0 <= j < i < t.len()); distinct_at(t, j, i);
            } else {
                assert(r[j] == t[j + 1]); assert(0 <= i < j + 1 < t.len()); distinct_at(t, i, j + 1);
            }
        }
        find_from_algebra(r, tid, 0);
        assert(find_from(r, tid, 0) == -1); assert(!holds(r, tid));
        assert(!holds(reclaim(st, tid).table, tid));
    }
}
proof fn holds_readers_positive(st: State, tid: int)
    requires inv(st), holds(st.table, tid)
    ensures st.readers >= 1
{
    let i = find(st.table, tid);
    find_from_algebra(st.table, tid, 0);
    assert(i >= 0); assert(st.table[i].tid == tid); assert(st.table[i].count >= 1);
    lemma_total_at(st.table, i);
    assert(st.readers == total(st.table) + st.overflow); assert(st.overflow >= 0);
}
fn main() {}
} // verus!
