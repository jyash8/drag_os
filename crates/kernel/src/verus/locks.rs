//! Formal verification of advisory byte-range lock invariants.
//!
//! Standalone abstract model (unlinked miniature, audit C1 style) of the
//! lock core in `crates/kernel/src/arch/x86_64/syscalls/fsio.rs`:
//! `LockOwner { Pid, Ofd }`, `RangeLock { owner, pid, exclusive, start,
//! end }` with inclusive ranges and `end == u64::MAX` meaning to-EOF,
//! `lock_ranges_overlap` (:60-62), `remove_lock_range` (:66-92, split
//! remnants at `start - 1` / `end + 1`), and the conflict predicate shared
//! by `set_range_lock` (:142-146) and `get_range_lock_conflict`
//! (:185-203): other owner AND overlap AND (requested exclusive OR
//! existing exclusive).
//!
//! Assumptions / scope limits:
//! - Positions are abstract `int`s and EOF is `maxr()` (standing in for
//!   `u64::MAX`); every range is well-formed (`0 <= start <= end <=
//!   maxr()`, see `wf_range`) and every removal range `[s, e]` satisfies
//!   `0 <= s <= e <= maxr()`. In the kernel these hold by construction
//!   (`flock_range`'s checked arithmetic); the model makes them explicit
//!   preconditions. The removal-coverage theorems below need only
//!   `s <= x <= e` (resp. `x < s || e < x`) for the point `x`.
//! - The int model has no wrap: the kernel's `start - 1` is only taken
//!   when `l.start < start` (so `start >= 1`) and `end + 1` only when
//!   `l.end > end` (so `end < u64::MAX` given well-formedness); these are
//!   exactly the guards on the remnant branches below, and
//!   `eof_range_semantics` pins the EOF case.
//! - `pid` (the `F_GETLK`-reported field, 0 for OFD) is omitted: it plays
//!   no role in overlap, removal, or conflict decisions.
//! - NOT modelled: the per-inode `BTreeMap` keying, the spinlock, the
//!   blocking `F_SETLKW` park/re-test loop and signals, `flock(2)`
//!   entries, close/exit release paths, and `F_GETLK` result formatting
//!   (type/len/pid reporting).

use vstd::prelude::*;
use vstd::seq_lib::*;
use vstd::seq::*;

verus! {

/// Abstract EOF sentinel, standing in for the kernel's `u64::MAX`
/// inclusive end (`RangeLock.end`, fsio.rs:42). Any fixed value above
/// ordinary byte positions works: the proofs quantify over `int` points
/// and only use `end <= maxr()` for well-formed ranges. (A spec fn, not
/// a `const`: Verus `int` constants are not const-evaluable.)
pub open spec fn maxr() -> int {
    1_000_000_000_000
}

/// Lock ownership, mirroring `LockOwner` (fsio.rs:31-34): a POSIX lock
/// is owned by a pid, an OFD lock by an open file description. The
/// kernel discriminates by variant as well as by id, and so does this
/// enum: `Pid(7) != Ofd(7)`.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum LockOwner {
    Pid(int),
    Ofd(int),
}

/// One inclusive byte range, mirroring `RangeLock` (fsio.rs:37-43)
/// without the reporting-only `pid` field.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct RangeLock {
    pub owner: LockOwner,
    pub exclusive: bool,
    pub start: int,
    pub end: int,
}

/// Well-formedness the kernel maintains by construction: bounds are
/// non-negative, non-empty (`start <= end`), and within the EOF sentinel.
pub open spec fn wf_range(l: RangeLock) -> bool {
    0 <= l.start && l.start <= l.end && l.end <= maxr()
}

/// `lock_ranges_overlap` (fsio.rs:60-62), verbatim shape.
pub open spec fn overlaps(a_s: int, a_e: int, b_s: int, b_e: int) -> bool {
    a_s <= b_e && b_s <= a_e
}

/// Does lock `l` cover byte `x`? (Bounds inclusive, as in the kernel.)
pub open spec fn covers_point(l: RangeLock, x: int) -> bool {
    l.start <= x && x <= l.end
}

/// Coverage of byte `x` by `owner` in a lock list, defined by recursion
/// on the head/tail decomposition (the same decomposition
/// `remove_range` recurses on, mirroring the kernel's drain-and-rebuild
/// loop over the Vec).
pub open spec fn covers(list: Seq<RangeLock>, owner: LockOwner, x: int) -> bool
    decreases list.len(),
{
    if list.len() == 0 {
        false
    } else {
        (list[0].owner == owner && covers_point(list[0], x))
            || covers(list.subrange(1, list.len() as int), owner, x)
    }
}

/// Prepend one lock (the kernel's `Vec::push` of a kept entry or a
/// remnant, in list order).
pub open spec fn cons(a: RangeLock, rest: Seq<RangeLock>) -> Seq<RangeLock> {
    seq![a].add(rest)
}

/// Left split remnant: the part of `h` strictly below the removal start
/// (kernel: `end: start - 1`, fsio.rs:78-83).
pub open spec fn left_remnant(h: RangeLock, s: int) -> RangeLock {
    RangeLock { owner: h.owner, exclusive: h.exclusive, start: h.start, end: s - 1 }
}

/// Right split remnant: the part of `h` strictly above the removal end
/// (kernel: `start: end + 1`, fsio.rs:84-89).
pub open spec fn right_remnant(h: RangeLock, e: int) -> RangeLock {
    RangeLock { owner: h.owner, exclusive: h.exclusive, start: e + 1, end: h.end }
}

/// `remove_lock_range` (fsio.rs:66-92) as a pure function on the list:
/// entries of other owners, and non-overlapping entries, are kept
/// verbatim; overlapping entries of `owner` are replaced by their
/// below-`s` and above-`e` remnants (either may be absent).
pub open spec fn remove_range(list: Seq<RangeLock>, owner: LockOwner, s: int, e: int) -> Seq<RangeLock>
    decreases list.len(),
{
    if list.len() == 0 {
        Seq::empty()
    } else {
        let h = list[0];
        let rest = remove_range(list.subrange(1, list.len() as int), owner, s, e);
        if h.owner != owner || !overlaps(s, e, h.start, h.end) {
            cons(h, rest)
        } else if h.start < s && h.end > e {
            cons(left_remnant(h, s), cons(right_remnant(h, e), rest))
        } else if h.start < s {
            cons(left_remnant(h, s), rest)
        } else if h.end > e {
            cons(right_remnant(h, e), rest)
        } else {
            rest
        }
    }
}

/// Conflict predicate of `set_range_lock` / `get_range_lock_conflict`
/// (fsio.rs:143-145 / :185-203) for one existing lock against a
/// prospective request.
pub open spec fn conflicts(existing: RangeLock, req_owner: LockOwner, req_exclusive: bool, s: int, e: int) -> bool {
    existing.owner != req_owner
        && overlaps(s, e, existing.start, existing.end)
        && (req_exclusive || existing.exclusive)
}

/// Does any lock in the list conflict with the prospective request?
/// (The `list.iter().any(...)` of `set_range_lock`, fsio.rs:142.)
pub open spec fn any_conflict(list: Seq<RangeLock>, req_owner: LockOwner, req_exclusive: bool, s: int, e: int) -> bool {
    exists|i: int| 0 <= i < list.len() && #[trigger] conflicts(list[i], req_owner, req_exclusive, s, e)
}

/// Helper: coverage of a cons cell is coverage by the head or by the
/// tail. (`covers` unfolds on the consed list: its head is `a` and its
/// tail subrange is `rest`, by the Seq add/subrange index lemmas.)
pub proof fn covers_cons(a: RangeLock, rest: Seq<RangeLock>, owner: LockOwner, x: int)
    ensures
        covers(cons(a, rest), owner, x)
            == ((a.owner == owner && covers_point(a, x)) || covers(rest, owner, x)),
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
    assert(covers(c, owner, x)
        == ((a.owner == owner && covers_point(a, x)) || covers(rest, owner, x)));
}

// -----------------------------------------------------------------------------
// Overlap basics (lock_ranges_overlap, fsio.rs:60-62)
// -----------------------------------------------------------------------------

/// INVARIANT: overlap is symmetric in the two ranges.
pub proof fn overlaps_symmetric(a_s: int, a_e: int, b_s: int, b_e: int)
    ensures
        overlaps(a_s, a_e, b_s, b_e) == overlaps(b_s, b_e, a_s, a_e),
{
    assert(overlaps(a_s, a_e, b_s, b_e) == overlaps(b_s, b_e, a_s, a_e));
}

/// INVARIANT: a non-empty range overlaps itself.
pub proof fn overlaps_reflexive(a_s: int, a_e: int)
    requires
        a_s <= a_e,
    ensures
        overlaps(a_s, a_e, a_s, a_e),
{
    assert(overlaps(a_s, a_e, a_s, a_e));
}

/// INVARIANT: strictly separated ranges do not overlap.
pub proof fn disjoint_ranges_no_overlap(a_s: int, a_e: int, b_s: int, b_e: int)
    requires
        a_e < b_s || b_e < a_s,
    ensures
        !overlaps(a_s, a_e, b_s, b_e),
{
    assert(!overlaps(a_s, a_e, b_s, b_e));
}

// -----------------------------------------------------------------------------
// Split remnants (remove_lock_range, fsio.rs:78-89)
// -----------------------------------------------------------------------------

/// INVARIANT: the left remnant of a well-formed overlapping lock stays
/// well-formed and within the original lock's bounds, keeping owner and
/// exclusivity (kernel `..l` spread, fsio.rs:79-82). The overlap
/// hypothesis is what the kernel's branch guarantees: remnants are only
/// built for entries that overlap `[s, e]`.
pub proof fn left_remnant_within_bounds(h: RangeLock, s: int, e: int)
    requires
        wf_range(h),
        overlaps(s, e, h.start, h.end),
        h.start < s,
    ensures
        wf_range(left_remnant(h, s)) &&
        left_remnant(h, s).owner == h.owner &&
        left_remnant(h, s).exclusive == h.exclusive &&
        left_remnant(h, s).start == h.start &&
        left_remnant(h, s).end == s - 1 &&
        left_remnant(h, s).end <= h.end,
{
    assert(0 <= h.start && h.start <= h.end && h.end <= maxr());
    assert(s <= h.end);
    assert(left_remnant(h, s).start == h.start && left_remnant(h, s).end == s - 1);
    assert(wf_range(left_remnant(h, s)));
}

/// INVARIANT: symmetric bound for the right remnant (`start: end + 1`,
/// fsio.rs:85-88).
pub proof fn right_remnant_within_bounds(h: RangeLock, s: int, e: int)
    requires
        wf_range(h),
        overlaps(s, e, h.start, h.end),
        h.end > e,
    ensures
        wf_range(right_remnant(h, e)) &&
        right_remnant(h, e).owner == h.owner &&
        right_remnant(h, e).exclusive == h.exclusive &&
        right_remnant(h, e).start == e + 1 &&
        right_remnant(h, e).end == h.end &&
        h.start <= right_remnant(h, e).start,
{
    assert(0 <= h.start && h.start <= h.end && h.end <= maxr());
    assert(h.start <= e);
    assert(right_remnant(h, e).start == e + 1 && right_remnant(h, e).end == h.end);
    assert(wf_range(right_remnant(h, e)));
}

/// INVARIANT: a remnant covers exactly the part of the original lock
/// outside the removed interval -- left remnant: covered points of `h`
/// below `s`; right remnant: covered points of `h` above `e`. (Under
/// the overlap hypothesis the other bound is automatic: e.g. `x < s`
/// and `s <= h.end` give `x <= h.end`.) This is the per-entry fact the
/// list-level preservation theorem (b) iterates.
pub proof fn remnant_coverage_characterization(h: RangeLock, s: int, e: int, x: int)
    requires
        overlaps(s, e, h.start, h.end),
    ensures
        covers_point(left_remnant(h, s), x) == (covers_point(h, x) && x < s) &&
        covers_point(right_remnant(h, e), x) == (covers_point(h, x) && e < x),
{
    assert(covers_point(left_remnant(h, s), x) == (covers_point(h, x) && x < s));
    assert(covers_point(right_remnant(h, e), x) == (covers_point(h, x) && e < x));
}

/// INVARIANT (EOF sentinel): no well-formed lock extends past `maxr()`,
/// so a removal `end` at EOF never takes the right-remnant branch (in
/// the kernel: `l.end > end` is false when `end == u64::MAX`, which is
/// what keeps `end + 1` from wrapping). And a to-EOF range `[s, maxr()]`
/// overlaps a well-formed lock iff `s <= h.end` -- the `h.start <= e`
/// conjunct is automatic at EOF.
pub proof fn eof_range_semantics(h: RangeLock, s: int)
    requires
        wf_range(h),
        s <= maxr(),
    ensures
        !(h.end > maxr()) &&
        (overlaps(s, maxr(), h.start, h.end) == (s <= h.end)),
{
    assert(0 <= h.start && h.start <= h.end && h.end <= maxr());
    assert(!(h.end > maxr()));
    assert(overlaps(s, maxr(), h.start, h.end) == (s <= h.end));
}

// -----------------------------------------------------------------------------
// remove_range coverage (fsio.rs:66-92)
// -----------------------------------------------------------------------------

/// INVARIANT (a): after removing `[s, e]` for `owner`, no lock of that
/// owner covers any point inside `[s, e]`.
pub proof fn remove_clears_inside(list: Seq<RangeLock>, owner: LockOwner, s: int, e: int, x: int)
    requires
        s <= x && x <= e,
    ensures
        !covers(remove_range(list, owner, s, e), owner, x),
    decreases list.len(),
{
    if list.len() == 0 {
        assert(remove_range(list, owner, s, e) == Seq::empty());
        assert(covers(Seq::empty(), owner, x) == false);
    } else {
        let h = list[0];
        let tail = list.subrange(1, list.len() as int);
        remove_clears_inside(tail, owner, s, e, x);
        if h.owner != owner || !overlaps(s, e, h.start, h.end) {
            assert(remove_range(list, owner, s, e) == cons(h, remove_range(tail, owner, s, e)));
            covers_cons(h, remove_range(tail, owner, s, e), owner, x);
            if h.owner != owner {
                assert(!(h.owner == owner && covers_point(h, x)));
            } else {
                assert(!overlaps(s, e, h.start, h.end));
                assert(!(h.owner == owner && covers_point(h, x)));
            }
            assert(!covers(cons(h, remove_range(tail, owner, s, e)), owner, x));
        } else if h.start < s && h.end > e {
            assert(h.owner == owner && overlaps(s, e, h.start, h.end));
            assert(remove_range(list, owner, s, e)
                == cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))));
            covers_cons(right_remnant(h, e), remove_range(tail, owner, s, e), owner, x);
            covers_cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x);
            assert(left_remnant(h, s).owner == owner && right_remnant(h, e).owner == owner);
            assert(!covers_point(left_remnant(h, s), x));
            assert(!covers_point(right_remnant(h, e), x));
            assert(!covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x));
            assert(!covers(cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))), owner, x));
        } else if h.start < s {
            assert(h.owner == owner && overlaps(s, e, h.start, h.end));
            assert(remove_range(list, owner, s, e) == cons(left_remnant(h, s), remove_range(tail, owner, s, e)));
            covers_cons(left_remnant(h, s), remove_range(tail, owner, s, e), owner, x);
            assert(left_remnant(h, s).owner == owner);
            assert(!covers_point(left_remnant(h, s), x));
            assert(!covers(cons(left_remnant(h, s), remove_range(tail, owner, s, e)), owner, x));
        } else if h.end > e {
            assert(h.owner == owner && overlaps(s, e, h.start, h.end));
            assert(remove_range(list, owner, s, e) == cons(right_remnant(h, e), remove_range(tail, owner, s, e)));
            covers_cons(right_remnant(h, e), remove_range(tail, owner, s, e), owner, x);
            assert(right_remnant(h, e).owner == owner);
            assert(!covers_point(right_remnant(h, e), x));
            assert(!covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x));
        } else {
            assert(remove_range(list, owner, s, e) == remove_range(tail, owner, s, e));
        }
    }
}

/// INVARIANT (b): every point outside `[s, e]` covered by `owner`
/// before the removal is still covered after it (split remnants keep
/// the outside parts; kept entries are untouched).
pub proof fn remove_preserves_outside(list: Seq<RangeLock>, owner: LockOwner, s: int, e: int, x: int)
    requires
        (x < s || e < x) && covers(list, owner, x),
    ensures
        covers(remove_range(list, owner, s, e), owner, x),
    decreases list.len(),
{
    if list.len() == 0 {
        assert(covers(list, owner, x) == false);
    } else {
        let h = list[0];
        let tail = list.subrange(1, list.len() as int);
        assert(covers(list, owner, x)
            == ((h.owner == owner && covers_point(h, x)) || covers(tail, owner, x)));
        if h.owner != owner || !overlaps(s, e, h.start, h.end) {
            assert(remove_range(list, owner, s, e) == cons(h, remove_range(tail, owner, s, e)));
            covers_cons(h, remove_range(tail, owner, s, e), owner, x);
            if h.owner == owner && covers_point(h, x) {
                assert(covers(cons(h, remove_range(tail, owner, s, e)), owner, x));
            } else {
                assert(covers(tail, owner, x));
                remove_preserves_outside(tail, owner, s, e, x);
                assert(covers(cons(h, remove_range(tail, owner, s, e)), owner, x));
            }
        } else if h.start < s && h.end > e {
            assert(h.owner == owner && overlaps(s, e, h.start, h.end));
            assert(remove_range(list, owner, s, e)
                == cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))));
            covers_cons(right_remnant(h, e), remove_range(tail, owner, s, e), owner, x);
            covers_cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x);
            if h.owner == owner && covers_point(h, x) {
                assert(left_remnant(h, s).owner == owner && right_remnant(h, e).owner == owner);
                if x < s {
                    assert(covers_point(left_remnant(h, s), x));
                    assert(covers(cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))), owner, x));
                } else {
                    assert(e < x);
                    assert(covers_point(right_remnant(h, e), x));
                    assert(covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x));
                    assert(covers(cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))), owner, x));
                }
            } else {
                assert(covers(tail, owner, x));
                remove_preserves_outside(tail, owner, s, e, x);
                assert(covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x));
                assert(covers(cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))), owner, x));
            }
        } else if h.start < s {
            assert(h.owner == owner && overlaps(s, e, h.start, h.end));
            assert(!(h.end > e));
            assert(remove_range(list, owner, s, e) == cons(left_remnant(h, s), remove_range(tail, owner, s, e)));
            covers_cons(left_remnant(h, s), remove_range(tail, owner, s, e), owner, x);
            if h.owner == owner && covers_point(h, x) {
                assert(left_remnant(h, s).owner == owner);
                if x < s {
                    assert(covers_point(left_remnant(h, s), x));
                } else {
                    assert(e < x);
                    assert(x <= h.end);
                    assert(false);
                }
                assert(covers(cons(left_remnant(h, s), remove_range(tail, owner, s, e)), owner, x));
            } else {
                assert(covers(tail, owner, x));
                remove_preserves_outside(tail, owner, s, e, x);
                assert(covers(cons(left_remnant(h, s), remove_range(tail, owner, s, e)), owner, x));
            }
        } else if h.end > e {
            assert(h.owner == owner && overlaps(s, e, h.start, h.end));
            assert(!(h.start < s));
            assert(remove_range(list, owner, s, e) == cons(right_remnant(h, e), remove_range(tail, owner, s, e)));
            covers_cons(right_remnant(h, e), remove_range(tail, owner, s, e), owner, x);
            if h.owner == owner && covers_point(h, x) {
                assert(right_remnant(h, e).owner == owner);
                if e < x {
                    assert(covers_point(right_remnant(h, e), x));
                } else {
                    assert(x < s);
                    assert(h.start <= x);
                    assert(false);
                }
                assert(covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x));
            } else {
                assert(covers(tail, owner, x));
                remove_preserves_outside(tail, owner, s, e, x);
                assert(covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), owner, x));
            }
        } else {
            assert(remove_range(list, owner, s, e) == remove_range(tail, owner, s, e));
            assert(!(h.start < s) && !(h.end > e));
            if h.owner == owner && covers_point(h, x) {
                assert(h.start <= x && x <= h.end);
                assert(false);
            } else {
                assert(covers(tail, owner, x));
                remove_preserves_outside(tail, owner, s, e, x);
            }
        }
    }
}

/// INVARIANT (c): removing `owner`'s range does not change any other
/// owner's coverage, point for point.
pub proof fn remove_preserves_other_owner(list: Seq<RangeLock>, owner: LockOwner, other: LockOwner, s: int, e: int, x: int)
    requires
        other != owner,
    ensures
        covers(list, other, x) == covers(remove_range(list, owner, s, e), other, x),
    decreases list.len(),
{
    if list.len() == 0 {
        assert(remove_range(list, owner, s, e) == Seq::empty());
        assert(covers(list, other, x) == false);
        assert(covers(Seq::empty(), other, x) == false);
    } else {
        let h = list[0];
        let tail = list.subrange(1, list.len() as int);
        remove_preserves_other_owner(tail, owner, other, s, e, x);
        assert(covers(list, other, x)
            == ((h.owner == other && covers_point(h, x)) || covers(tail, other, x)));
        if h.owner != owner || !overlaps(s, e, h.start, h.end) {
            assert(remove_range(list, owner, s, e) == cons(h, remove_range(tail, owner, s, e)));
            covers_cons(h, remove_range(tail, owner, s, e), other, x);
        } else if h.start < s && h.end > e {
            assert(h.owner == owner);
            assert(h.owner != other);
            assert(left_remnant(h, s).owner != other && right_remnant(h, e).owner != other);
            assert(remove_range(list, owner, s, e)
                == cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e))));
            covers_cons(right_remnant(h, e), remove_range(tail, owner, s, e), other, x);
            covers_cons(left_remnant(h, s), cons(right_remnant(h, e), remove_range(tail, owner, s, e)), other, x);
            assert(!(h.owner == other && covers_point(h, x)));
            assert(!covers(cons(right_remnant(h, e), remove_range(tail, owner, s, e)), other, x)
                == !covers(remove_range(tail, owner, s, e), other, x));
        } else if h.start < s {
            assert(h.owner == owner && h.owner != other);
            assert(left_remnant(h, s).owner != other);
            assert(remove_range(list, owner, s, e) == cons(left_remnant(h, s), remove_range(tail, owner, s, e)));
            covers_cons(left_remnant(h, s), remove_range(tail, owner, s, e), other, x);
            assert(!(h.owner == other && covers_point(h, x)));
        } else if h.end > e {
            assert(h.owner == owner && h.owner != other);
            assert(right_remnant(h, e).owner != other);
            assert(remove_range(list, owner, s, e) == cons(right_remnant(h, e), remove_range(tail, owner, s, e)));
            covers_cons(right_remnant(h, e), remove_range(tail, owner, s, e), other, x);
            assert(!(h.owner == other && covers_point(h, x)));
        } else {
            assert(h.owner == owner && h.owner != other);
            assert(remove_range(list, owner, s, e) == remove_range(tail, owner, s, e));
            assert(!(h.owner == other && covers_point(h, x)));
        }
    }
}

// -----------------------------------------------------------------------------
// Conflict predicate (set_range_lock / get_range_lock_conflict)
// -----------------------------------------------------------------------------

/// INVARIANT: a lock never conflicts with a request from its own owner
/// (the `l.owner != owner` conjunct, fsio.rs:143/:185) -- re-locking or
/// upgrading one's own range is always grantable on this axis.
pub proof fn conflict_same_owner_false(existing: RangeLock, req_owner: LockOwner, req_exclusive: bool, s: int, e: int)
    requires
        existing.owner == req_owner,
    ensures
        !conflicts(existing, req_owner, req_exclusive, s, e),
{
    assert(!conflicts(existing, req_owner, req_exclusive, s, e));
}

/// INVARIANT: two shared (read) locks from different owners never
/// conflict, even when they overlap.
pub proof fn conflict_shared_shared_false(existing: RangeLock, req_owner: LockOwner, s: int, e: int)
    requires
        !existing.exclusive,
    ensures
        !conflicts(existing, req_owner, false, s, e),
{
    assert(!conflicts(existing, req_owner, false, s, e));
}

/// INVARIANT: an exclusive request conflicts with EVERY overlapping
/// lock of another owner, shared or exclusive alike (the
/// `exclusive || l.exclusive` short-circuit, fsio.rs:145).
pub proof fn conflict_exclusive_request_conflicts(existing: RangeLock, req_owner: LockOwner, s: int, e: int)
    requires
        existing.owner != req_owner && overlaps(s, e, existing.start, existing.end),
    ensures
        conflicts(existing, req_owner, true, s, e),
{
    assert(conflicts(existing, req_owner, true, s, e));
}

/// INVARIANT: a shared request conflicts with an overlapping
/// other-owner lock iff that lock is exclusive. (Shared-vs-shared is
/// the `false` case of `conflict_shared_shared_false`.)
pub proof fn conflict_shared_request_iff_existing_exclusive(existing: RangeLock, req_owner: LockOwner, s: int, e: int)
    requires
        existing.owner != req_owner && overlaps(s, e, existing.start, existing.end),
    ensures
        conflicts(existing, req_owner, false, s, e) == existing.exclusive,
{
    assert(conflicts(existing, req_owner, false, s, e) == existing.exclusive);
}

/// INVARIANT (list level): a conflicting witness entry makes the whole
/// list conflict -- the entry `get_range_lock_conflict` would report
/// (fsio.rs:184-203) is found by the `any()` scan of `set_range_lock`
/// (:142-146).
pub proof fn any_conflict_of_witness(list: Seq<RangeLock>, i: int, req_owner: LockOwner, req_exclusive: bool, s: int, e: int)
    requires
        0 <= i < list.len() && conflicts(list[i], req_owner, req_exclusive, s, e),
    ensures
        any_conflict(list, req_owner, req_exclusive, s, e),
{
    assert(any_conflict(list, req_owner, req_exclusive, s, e));
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
