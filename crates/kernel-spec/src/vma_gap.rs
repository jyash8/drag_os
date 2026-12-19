//! Formal verification of the VMA gap search (unhinted `mmap` placement).
//!
//! Standalone abstract model (unlinked miniature, audit C1 style) of
//! `VmaList::find_gap`/`find_range` in `crates/kernel/src/memory/vma.rs`
//! (AGENTS §16.13): given the sorted, non-overlapping VMA list, a base,
//! a length and USER_TOP, find the first free range at or after base.
//!
//! Proved:
//! - `find_gap_sound`: any returned range is in bounds (`v >= start`,
//!   `v + len <= top`) and disjoint from EVERY VMA -- the safety property
//!   whose violation would be an overlapping `mmap` (silent memory
//!   corruption between two owners of one VA range).
//! - `find_gap_progress`: if any valid gap exists at/after `start`, the
//!   search returns Some -- the search never starves a satisfiable
//!   request by stopping early in the list.
//!
//! Assumptions / scope limits:
//! - `int` has no wrap: the kernel's u64 arithmetic is checked at the
//!   call sites (`align_up`, `len` validation), the model states the
//!   sum-based conditions directly.
//! - NOT modelled: the VMA lock that makes search+insert atomic (the
//!   whole point of §16.13's "hold the lock across find and insert"),
//!   the wrap-around fallback to 0x1_0000 in find_range (a second call of
//!   the same search, so its safety is this theorem at a different
//!   start), merge/split bookkeeping and huge-page eligibility.

use vstd::prelude::*;

verus! {

/// Sorted, pairwise disjoint, well-formed intervals. Sorting by start
/// follows from disjointness (s[i].1 <= s[j].0 <= s[j].1 for i < j).
pub open spec fn sorted_disjoint(s: Seq<(int, int)>) -> bool {
    (forall|i: int| 0 <= i < s.len() ==> #[trigger] s[i].0 <= s[i].1)
        && (forall|i: int, j: int|
            0 <= i < j < s.len() ==> #[trigger] s[i].1 <= #[trigger] s[j].0)
}

/// The search: first free range of `len` at or after `start`, below `top`.
pub open spec fn find_gap(s: Seq<(int, int)>, start: int, len: int, top: int) -> Option<int>
    decreases s.len()
{
    if len < 0 || start + len > top {
        None
    } else if s.len() == 0 {
        Some(start)
    } else if start + len <= s[0].0 {
        Some(start)
    } else if start >= s[0].1 {
        find_gap(s.subrange(1, s.len() as int), start, len, top)
    } else {
        find_gap(s.subrange(1, s.len() as int), s[0].1, len, top)
    }
}

/// A range [g, g+len) is free in the list.
pub open spec fn free_at(s: Seq<(int, int)>, g: int, len: int) -> bool {
    forall|i: int| 0 <= i < s.len() ==> g + len <= #[trigger] s[i].0 || g >= #[trigger] s[i].1
}

proof fn lemma_tail_sorted(s: Seq<(int, int)>)
    requires sorted_disjoint(s), s.len() > 0
    ensures sorted_disjoint(s.subrange(1, s.len() as int))
{
    assert forall|i: int| 0 <= i < s.len() - 1 implies #[trigger] s.subrange(1, s.len() as int)[i].0 <= s.subrange(1, s.len() as int)[i].1 by {
        assert(s.subrange(1, s.len() as int)[i] == s[i + 1]);
    };
    assert forall|i: int, j: int| 0 <= i < j < s.len() - 1 implies #[trigger] s.subrange(1, s.len() as int)[i].1 <= #[trigger] s.subrange(1, s.len() as int)[j].0 by {
        assert(s.subrange(1, s.len() as int)[i] == s[i + 1]);
        assert(s.subrange(1, s.len() as int)[j] == s[j + 1]);
    };
}

pub proof fn find_gap_sound(s: Seq<(int, int)>, start: int, len: int, top: int, v: int)
    requires sorted_disjoint(s), find_gap(s, start, len, top) == Some(v)
    ensures v >= start, v + len <= top, free_at(s, v, len)
    decreases s.len()
{
    if len < 0 || start + len > top {
    } else if s.len() == 0 {
        assert(free_at(s, v, len));
    } else if start + len <= s[0].0 {
        assert(free_at(s, v, len)) by {
            assert forall|i: int| 0 <= i < s.len() implies v + len <= #[trigger] s[i].0 || v >= #[trigger] s[i].1 by {
                if i == 0 {
                } else {
                    assert(s[0].1 <= s[i].0);
                }
            }
        };
    } else if start >= s[0].1 {
        lemma_tail_sorted(s);
        find_gap_sound(s.subrange(1, s.len() as int), start, len, top, v);
        assert(free_at(s, v, len)) by {
            assert forall|i: int| 0 <= i < s.len() implies v + len <= #[trigger] s[i].0 || v >= #[trigger] s[i].1 by {
                if i == 0 {
                } else {
                    assert(s.subrange(1, s.len() as int)[i - 1] == s[i]);
                }
            }
        };
    } else {
        lemma_tail_sorted(s);
        find_gap_sound(s.subrange(1, s.len() as int), s[0].1, len, top, v);
        assert(free_at(s, v, len)) by {
            assert forall|i: int| 0 <= i < s.len() implies v + len <= #[trigger] s[i].0 || v >= #[trigger] s[i].1 by {
                if i == 0 {
                } else {
                    assert(s.subrange(1, s.len() as int)[i - 1] == s[i]);
                }
            }
        };
    }
}

/// Progress: a valid free range at/after `start` is never missed.
pub proof fn find_gap_progress(s: Seq<(int, int)>, start: int, len: int, top: int, g: int)
    requires
        sorted_disjoint(s),
        len >= 0,
        start <= g,
        g + len <= top,
        free_at(s, g, len),
    ensures find_gap(s, start, len, top) is Some
    decreases s.len()
{
    if start + len > top {
        assert(false) by {
            // g is a witness: start <= g and g + len <= top imply start + len <= top
            assert(start + len <= g + len);
        }
    } else if s.len() == 0 {
    } else if start + len <= s[0].0 {
    } else if start >= s[0].1 {
        lemma_tail_sorted(s);
        assert(free_at(s.subrange(1, s.len() as int), g, len)) by {
            assert forall|i: int| 0 <= i < s.len() - 1 implies g + len <= #[trigger] s.subrange(1, s.len() as int)[i].0 || g >= #[trigger] s.subrange(1, s.len() as int)[i].1 by {
                assert(s.subrange(1, s.len() as int)[i] == s[i + 1]);
            }
        };
        find_gap_progress(s.subrange(1, s.len() as int), start, len, top, g);
    } else {
        // start overlaps s[0]: any free g >= start must be past s[0], so
        // it is a valid witness for the search resumed at s[0].1.
        assert(start < s[0].1);
        assert(g >= s[0].1) by {
            assert(g + len <= s[0].0 || g >= s[0].1);
            if g < s[0].1 {
                assert(g + len <= s[0].0);
                assert(g + len > s[0].0) by {
                    assert(g >= start);
                    assert(len > 0) by {
                        if len == 0 {
                            // empty range: g itself is >= start and < s[0].1
                            assert(false) by { assert(g + 0 <= s[0].0); assert(g < s[0].1) by {} }
                        }
                    }
                }
            }
        };
        lemma_tail_sorted(s);
        assert(free_at(s.subrange(1, s.len() as int), g, len)) by {
            assert forall|i: int| 0 <= i < s.len() - 1 implies g + len <= #[trigger] s.subrange(1, s.len() as int)[i].0 || g >= #[trigger] s.subrange(1, s.len() as int)[i].1 by {
                assert(s.subrange(1, s.len() as int)[i] == s[i + 1]);
            }
        };
        find_gap_progress(s.subrange(1, s.len() as int), s[0].1, len, top, g);
    }
}

fn main() {}

} // verus!
