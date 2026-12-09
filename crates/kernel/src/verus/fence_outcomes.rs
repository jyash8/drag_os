//! Formal verification of virtgpu fence-outcome and context-busy invariants.
//!
//! Standalone abstract model (audit C1: unlinked to the kernel binary) of
//! the fence bookkeeping in `crates/kernel/src/drivers/drm/virtgpu.rs`:
//!
//! - `PendingFence { id, .. }` (:1712) and `PENDING_FENCES` (:1733) are
//!   modelled as `pending: Seq<u64>`, the id projection only (`efd`,
//!   out-syncobjs and `res_ids` are not modelled).
//! - `FENCE_OUTCOMES: Vec<(u64, bool)>` (:1746) is `outcomes:
//!   Seq<(u64, bool)>`, exactly the kernel's shape.
//! - `record_fence_outcome` (:1748): id 0 is dropped; an id already
//!   present (either bool) is not re-inserted (first outcome wins);
//!   otherwise `(id, ok)` is pushed. Modelled verbatim by
//!   `record_outcome`.
//! - `take_fence_outcome` (:1758): the kernel removes the *first*
//!   matching position. The model filters out *every* entry with the
//!   id (`take_outcome`). The two coincide under the no-duplicate-id
//!   invariant on outcomes, which `record_outcome_preserves_no_dup`
//!   establishes as preserved by recording (the initial empty table
//!   trivially satisfies it). That equivalence is stated here, not
//!   proved as a separate lemma.
//! - `release_fence(signalled, own, ..)` (:2055): lazily inserts `own`
//!   if absent (:2058), then retains pending ids `> signalled` (:2081)
//!   and unsignalled ids `> signalled` (:2086), signalling the <= set.
//!   The cascade in this model is `retain_gt` on the pre-registered
//!   pending list (the execbuffer path pre-registers at :1524, and the
//!   reap path below relies on that). The lazy-insert-of-own case
//!   (synchronous fallback, where `own` may be absent and may itself
//!   be retained if `own > signalled`) is *not* modelled: the theorems
//!   are about the retain predicate on the input list.
//! - `reap_gpu_fences` (:1960): for each host-confirmed id, it collects
//!   the cascade set (pending ids `<= id`, :1997), records a `true`
//!   outcome for every cascade id *and* for the id itself (:2001-2004)
//!   **before** `release_fence` drops the pending entries (:2013).
//!   Modelled by `reap_step`. Unconfirmed ids record `true` then
//!   `note_fence_unsignalled` (:2022); failed ids record `false` then
//!   `note_fence_unsignalled` (:2029). Only the confirmed cascade arm
//!   is modelled as a step; the other two arms are recording to
//!   `record_outcome` plus exact-id removal as in `note_fence_unsignalled`
//!   (:2132: retain `!= id` on pending, insert-if-absent on the
//!   unsignalled list), covered by `unsignal_removal_removes_exactly`.
//! - `wait_for_fence_outcome` (:1804) loops: reap opportunistically,
//!   take the outcome, else if the fence is no longer pending resolve
//!   via the unsignalled list, else park until a deadline (then
//!   `detach_fence_outputs`). The reap-before-release ordering proved
//!   here is what makes the take step succeed for cascade-removed ids;
//!   the parking, deadline/detach and `fence_resolved_try` try-lock
//!   recheck (:1776) are not modelled.
//! - Fresh ids: `NEXT_FENCE_ID` starts at 1 (:1479) and
//!   `fetch_add(1)` (:1510) returns the old counter. Modelled by
//!   `alloc_fence`. The no-wrap assumption (`counter < u64::MAX`) is
//!   explicit: a wrapping `fetch_add` would reissue old ids and is
//!   outside this model. The predicates "every pending/outcome id
//!   < counter" are assumptions on the abstract state (they hold iff
//!   every live id was allocated by an earlier counter value and no
//!   id is fabricated), stated per-theorem.
//! - `CTX_BUSY` (:1876, one `AtomicBool` per context slot, `MAX_CTX =
//!   16`) and `DEFERRED` (:1885): `drain_deferred_submits` (:1898)
//!   issues a deferred submit only if its slot is not busy (:1914),
//!   sets busy before submitting (:1918), clears busy and re-queues if
//!   queueing fails (:1939); `reap_gpu_fences` clears busy for retired
//!   contexts (:1984) before the drain runs. The direct submit path
//!   applies the same gate under the GPU lock (:1551-1578). Modelled
//!   as a 2-slot miniature (`BusyState`); slots >= 2 stand for
//!   `ctx_slot(...) == None` (the 16-slot bound itself is not
//!   modelled). Atomic relaxed ordering, the GPU lock, and descriptor
//!   allocation failure inside `submit_3d_async` are not modelled:
//!   `try_issue` is the sequential gate both kernel paths perform.

use vstd::prelude::*;
use vstd::seq_lib::*;

verus! {

// ── Outcomes: predicates and the record/take transitions ───────────────────

/// Whether `outcomes` holds any entry (either bool) for `id` — the
/// kernel's duplicate check in `record_fence_outcome` (:1753).
pub open spec fn outcome_id_present(outcomes: Seq<(u64, bool)>, id: u64) -> bool {
    outcomes.contains((id, true)) || outcomes.contains((id, false))
}

/// No two outcome entries share a fence id.
pub open spec fn no_dup_outcomes(outcomes: Seq<(u64, bool)>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < outcomes.len()
            ==> #[trigger] outcomes[i].0 != #[trigger] outcomes[j].0
}

/// `record_fence_outcome` (:1748): id 0 dropped, duplicate id dropped
/// (first recorded outcome wins), otherwise push.
pub open spec fn record_outcome(outcomes: Seq<(u64, bool)>, id: u64, ok: bool) -> Seq<(u64, bool)> {
    if id == 0 || outcome_id_present(outcomes, id) {
        outcomes
    } else {
        outcomes.push((id, ok))
    }
}

/// Named filter predicates (named so definition and lemma call sites
/// share one identical predicate term).
pub open spec fn outcome_id_ne(id: u64) -> spec_fn((u64, bool)) -> bool {
    |p: (u64, bool)| p.0 != id
}

pub open spec fn u64_ne(bound: u64) -> spec_fn(u64) -> bool {
    |y: u64| y != bound
}

/// `take_fence_outcome` (:1758) as a filter; coincides with the
/// kernel's remove-first under `no_dup_outcomes` (see module header).
pub open spec fn take_outcome(outcomes: Seq<(u64, bool)>, id: u64) -> Seq<(u64, bool)> {
    outcomes.filter(outcome_id_ne(id))
}

/// Every element of a filtered sequence was in the original sequence.
/// (vstd's broadcast filter lemmas give predicate-satisfaction and
/// keep-everything, but not this subset direction.)
pub proof fn filter_contains_imp_contains<A>(s: Seq<A>, pred: spec_fn(A) -> bool, x: A)
    requires
        s.filter(pred).contains(x),
    ensures
        s.contains(x),
    decreases s.len(),
{
    broadcast use group_seq_properties;
    reveal(Seq::filter);
    if s.len() == 0 {
        assert(s.filter(pred).len() == 0);
        assert(!s.filter(pred).contains(x));
    } else {
        let sub = s.drop_last().filter(pred);
        if pred(s.last()) {
            assert(s.filter(pred) == sub.push(s.last()));
        } else {
            assert(s.filter(pred) == sub);
        }
        if s.filter(pred).contains(x) {
            if pred(s.last()) && x == s.last() {
                let idx = s.lemma_contains_to_index(s.last());
                assert(s[idx] == x);
            } else {
                assert(sub.contains(x));
                filter_contains_imp_contains(s.drop_last(), pred, x);
                assert(s.drop_last().contains(x));
                let idx = s.drop_last().lemma_contains_to_index(x);
                assert(idx < s.len());
                assert(s[idx] == x);
            }
        }
    }
}

/// INVARIANT 1: recording preserves the no-duplicate-id property of the
/// outcomes table (the kernel's `if !any(f == id)` guard, :1753).
pub proof fn record_outcome_preserves_no_dup(outcomes: Seq<(u64, bool)>, id: u64, ok: bool)
    requires
        no_dup_outcomes(outcomes),
    ensures
        no_dup_outcomes(record_outcome(outcomes, id, ok)),
{
    broadcast use group_seq_properties;
    broadcast use Seq::lemma_index_contains;
    if id == 0 || outcome_id_present(outcomes, id) {
        assert(record_outcome(outcomes, id, ok) == outcomes);
    } else {
        assert(record_outcome(outcomes, id, ok) == outcomes.push((id, ok)));
        assert forall|i: int, j: int|
            0 <= i < j < outcomes.push((id, ok)).len()
            implies outcomes.push((id, ok))[i].0 != outcomes.push((id, ok))[j].0
        by {
            if j < outcomes.len() {
                assert(outcomes.push((id, ok))[i] == outcomes[i]);
                assert(outcomes.push((id, ok))[j] == outcomes[j]);
                assert(outcomes[i].0 != outcomes[j].0);
            } else {
                assert(j == outcomes.len());
                assert(outcomes.push((id, ok))[j] == (id, ok));
                assert(outcomes.push((id, ok))[i] == outcomes[i]);
                if outcomes[i].0 == id {
                    if outcomes[i].1 {
                        assert(outcomes.contains((id, true)));
                    } else {
                        assert(outcomes.contains((id, false)));
                    }
                    assert(outcome_id_present(outcomes, id));
                    assert(false);
                }
            }
        }
    }
}

/// INVARIANT 1 (idempotence proper): recording the same id again —
/// with any bool — is a no-op; the first recorded outcome wins.
pub proof fn record_outcome_idempotent(outcomes: Seq<(u64, bool)>, id: u64, ok: bool, ok2: bool)
    ensures
        record_outcome(record_outcome(outcomes, id, ok), id, ok2)
            == record_outcome(outcomes, id, ok),
{
    broadcast use group_seq_properties;
    if id == 0 || outcome_id_present(outcomes, id) {
        assert(record_outcome(outcomes, id, ok) == outcomes);
        assert(record_outcome(record_outcome(outcomes, id, ok), id, ok2) == outcomes);
    } else {
        assert(record_outcome(outcomes, id, ok) == outcomes.push((id, ok)));
        assert(outcome_id_present(outcomes.push((id, ok)), id));
        assert(record_outcome(outcomes.push((id, ok)), id, ok2) == outcomes.push((id, ok)));
    }
}

/// INVARIANT 2: taking an outcome removes exactly that id (no entry
/// for it remains) and preserves every other id's outcome, in both
/// directions (nothing else is removed, nothing is invented).
pub proof fn take_outcome_removes_exactly(outcomes: Seq<(u64, bool)>, id: u64)
    ensures
        !outcome_id_present(take_outcome(outcomes, id), id),
        forall|x: u64, ok: bool|
            x != id && outcomes.contains((x, ok))
                ==> #[trigger] take_outcome(outcomes, id).contains((x, ok)),
        forall|x: u64, ok: bool|
            x != id && (#[trigger] take_outcome(outcomes, id).contains((x, ok)))
                ==> outcomes.contains((x, ok)),
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    // Target gone: any surviving entry satisfies the filter predicate.
    assert forall|ok: bool| !take_outcome(outcomes, id).contains((id, ok)) by {
        if take_outcome(outcomes, id).contains((id, ok)) {
            let idx = take_outcome(outcomes, id).lemma_contains_to_index((id, ok));
            assert(take_outcome(outcomes, id)[idx] == (id, ok));
            assert(take_outcome(outcomes, id)[idx].0 != id);
            assert(false);
        }
    }
    assert forall|x: u64, ok: bool|
        x != id && outcomes.contains((x, ok))
            implies take_outcome(outcomes, id).contains((x, ok))
    by {
        let idx = outcomes.lemma_contains_to_index((x, ok));
        assert(outcomes[idx] == (x, ok));
        assert(take_outcome(outcomes, id).contains(outcomes[idx]));
        assert(take_outcome(outcomes, id).contains((x, ok)));
    }
    assert forall|x: u64, ok: bool|
        x != id && take_outcome(outcomes, id).contains((x, ok))
            implies outcomes.contains((x, ok))
    by {
        assert(outcomes.filter(outcome_id_ne(id)).contains((x, ok)));
        filter_contains_imp_contains(outcomes, outcome_id_ne(id), (x, ok));
    }
}

// ── Cascade release ─────────────────────────────────────────────────────────

/// `release_fence`'s retention predicate (:2081): keep ids > signalled.
pub open spec fn retain_gt(pending: Seq<u64>, signalled: u64) -> Seq<u64> {
    pending.filter(|x: u64| x > signalled)
}

/// The set `release_fence` signals: pending ids <= signalled.
pub open spec fn cascade_ids(pending: Seq<u64>, signalled: u64) -> Seq<u64> {
    pending.filter(|x: u64| x <= signalled)
}

/// INVARIANT 3a: every retained pending id is > signalled.
pub proof fn retain_gt_all_gt(pending: Seq<u64>, signalled: u64)
    ensures
        forall|x: u64| (#[trigger] retain_gt(pending, signalled).contains(x)) ==> x > signalled,
{
    broadcast use group_filter_ensures;
    assert forall|x: u64|
        retain_gt(pending, signalled).contains(x)
            implies x > signalled
    by {
        let idx = retain_gt(pending, signalled).lemma_contains_to_index(x);
        assert(retain_gt(pending, signalled)[idx] == x);
        assert(retain_gt(pending, signalled)[idx] > signalled);
    }
}

/// INVARIANT 3b: the cascade partitions the input pending list — ids
/// > signalled are retained, ids <= signalled are exactly the removed
/// (cascade) set and are not retained.
pub proof fn cascade_partitions_pending(pending: Seq<u64>, signalled: u64)
    ensures
        forall|x: u64|
            pending.contains(x) && x > signalled
                ==> (#[trigger] retain_gt(pending, signalled).contains(x)),
        forall|x: u64|
            pending.contains(x) && x <= signalled
                ==> (#[trigger] cascade_ids(pending, signalled).contains(x))
                    && !retain_gt(pending, signalled).contains(x),
{
    broadcast use group_filter_ensures;
    assert forall|x: u64|
        pending.contains(x) && x > signalled
            implies retain_gt(pending, signalled).contains(x)
    by {
        let idx = pending.lemma_contains_to_index(x);
        assert(pending[idx] == x);
        assert(retain_gt(pending, signalled).contains(pending[idx]));
    }
    assert forall|x: u64|
        pending.contains(x) && x <= signalled
            implies cascade_ids(pending, signalled).contains(x)
    by {
        let idx = pending.lemma_contains_to_index(x);
        assert(pending[idx] == x);
        assert(cascade_ids(pending, signalled).contains(pending[idx]));
    }
    assert forall|x: u64|
        pending.contains(x) && x <= signalled
            implies !retain_gt(pending, signalled).contains(x)
    by {
        retain_gt_all_gt(pending, signalled);
        if retain_gt(pending, signalled).contains(x) {
            assert(x > signalled);
            assert(false);
        }
    }
}

/// INVARIANT 3c: successive releases — after retaining above s1 and
/// then above s2, every survivor is above both (no release resurrects
/// or retains an id at/below an earlier signalled threshold).
pub proof fn cascade_twice_retains_above_both(pending: Seq<u64>, s1: u64, s2: u64)
    ensures
        forall|x: u64|
            (#[trigger] retain_gt(retain_gt(pending, s1), s2).contains(x))
                ==> x > s1 && x > s2,
{
    broadcast use group_filter_ensures;
    retain_gt_all_gt(retain_gt(pending, s1), s2);
    retain_gt_all_gt(pending, s1);
    assert forall|x: u64|
        retain_gt(retain_gt(pending, s1), s2).contains(x)
            implies x > s1 && x > s2
    by {
        filter_contains_imp_contains(retain_gt(pending, s1), |y: u64| y > s2, x);
        assert(retain_gt(pending, s1).contains(x));
    }
}

// ── Reap ordering: record-then-release ──────────────────────────────────────

/// Record a `true` outcome for each id in `ids[i..]`, in order — the
/// reap loop at :2001-2003 over the cascade set.
pub open spec fn record_many_true(
    outcomes: Seq<(u64, bool)>,
    ids: Seq<u64>,
    i: int,
) -> Seq<(u64, bool)>
    decreases ids.len() - i,
{
    if i < 0 || i >= ids.len() {
        outcomes
    } else {
        record_many_true(record_outcome(outcomes, ids[i], true), ids, i + 1)
    }
}

/// INVARIANT 4 (step): recording the cascade set preserves every prior
/// outcome, and each cascade id gains a `true` outcome — unless an
/// outcome for that id was already recorded, in which case the earlier
/// (false) outcome wins and is preserved (record's first-wins guard).
pub proof fn record_many_true_correct(outcomes: Seq<(u64, bool)>, ids: Seq<u64>, i: int)
    requires
        0 <= i <= ids.len(),
        forall|k: int| i <= k < ids.len() ==> #[trigger] ids[k] != 0,
    ensures
        forall|x: u64|
            x != 0 && (exists|k: int| i <= k < ids.len() && ids[k] == x)
                ==> #[trigger] record_many_true(outcomes, ids, i).contains((x, true))
                    || outcomes.contains((x, false)),
        forall|p: (u64, bool)|
            outcomes.contains(p) ==> #[trigger] record_many_true(outcomes, ids, i).contains(p),
        forall|x: u64|
            #[trigger] record_many_true(outcomes, ids, i).contains((x, false))
                ==> outcomes.contains((x, false)),
    decreases ids.len() - i,
{
    broadcast use group_seq_properties;
    if i >= ids.len() {
        assert(record_many_true(outcomes, ids, i) == outcomes);
    } else {
        // One record step preserves prior outcomes.
        assert forall|p: (u64, bool)|
            outcomes.contains(p) implies record_outcome(outcomes, ids[i], true).contains(p)
        by {
            if ids[i] == 0 || outcome_id_present(outcomes, ids[i]) {
                assert(record_outcome(outcomes, ids[i], true) == outcomes);
            } else {
                assert(record_outcome(outcomes, ids[i], true) == outcomes.push((ids[i], true)));
            }
        }
        record_many_true_correct(record_outcome(outcomes, ids[i], true), ids, i + 1);
        assert(record_many_true(outcomes, ids, i)
            == record_many_true(record_outcome(outcomes, ids[i], true), ids, i + 1));
        assert forall|p: (u64, bool)|
            outcomes.contains(p) implies record_many_true(outcomes, ids, i).contains(p)
        by {
            if outcomes.contains(p) {
                assert(record_outcome(outcomes, ids[i], true).contains(p));
            }
        }
        assert forall|x: u64|
            x != 0 && (exists|k: int| i <= k < ids.len() && ids[k] == x)
                implies record_many_true(outcomes, ids, i).contains((x, true))
                    || outcomes.contains((x, false))
        by {
            if x == ids[i] {
                if outcome_id_present(outcomes, x) {
                    if outcomes.contains((x, true)) {
                        assert(record_many_true(outcomes, ids, i).contains((x, true)));
                    } else {
                        assert(outcomes.contains((x, false)));
                    }
                } else {
                    assert(!outcome_id_present(record_outcome(outcomes, x, true), x)
                        || record_outcome(outcomes, x, true).contains((x, true)));
                    assert(record_outcome(outcomes, x, true).contains((x, true)));
                }
            } else {
                assert(exists|k: int| i + 1 <= k < ids.len() && ids[k] == x);
            }
        }
        // Recording only ever adds `true` pairs, so a `false` pair in
        // the result was already in `outcomes`.
        assert forall|x: u64|
            record_many_true(outcomes, ids, i).contains((x, false))
                implies outcomes.contains((x, false))
        by {
            assert(record_outcome(outcomes, ids[i], true).contains((x, false)));
            if ids[i] == 0 || outcome_id_present(outcomes, ids[i]) {
                assert(record_outcome(outcomes, ids[i], true) == outcomes);
            } else {
                assert(record_outcome(outcomes, ids[i], true) == outcomes.push((ids[i], true)));
                assert((ids[i], true) != (x, false));
            }
        }
    }
}

/// One modelled reap step for a host-confirmed id (:1994-2017):
/// record `true` for the cascade set, record `true` for the id
/// itself, then release (retain `> signalled`).
pub open spec fn reap_step(
    pending: Seq<u64>,
    outcomes: Seq<(u64, bool)>,
    signalled: u64,
) -> (Seq<u64>, Seq<(u64, bool)>) {
    let cascaded = record_many_true(outcomes, cascade_ids(pending, signalled), 0);
    (retain_gt(pending, signalled), record_outcome(cascaded, signalled, true))
}

/// INVARIANT 4 (ordering): in the reap step, every pending id removed
/// by the cascade (id <= signalled) has a recorded outcome in the
/// resulting table — `true`, unless a `false` outcome for that id was
/// already recorded before the reap — prior outcomes are preserved,
/// and every retained id is > signalled. (Recording happens before
/// release in the step's construction, mirroring :2001-2013; the
/// kernel's explicit `record_fence_outcome(id, true)` at :2004 gives
/// the signalled id the same first-wins treatment.)
pub proof fn reap_step_removed_ids_have_outcomes(
    pending: Seq<u64>,
    outcomes: Seq<(u64, bool)>,
    signalled: u64,
)
    requires
        forall|x: u64| pending.contains(x) ==> x != 0,
    ensures
        (reap_step(pending, outcomes, signalled)).0 == retain_gt(pending, signalled),
        forall|x: u64|
            pending.contains(x) && x <= signalled
                ==> #[trigger] (reap_step(pending, outcomes, signalled)).1.contains((x, true))
                    || outcomes.contains((x, false)),
        forall|p: (u64, bool)|
            outcomes.contains(p)
                ==> #[trigger] (reap_step(pending, outcomes, signalled)).1.contains(p),
        signalled != 0 ==> (reap_step(pending, outcomes, signalled)).1.contains((signalled, true))
            || outcomes.contains((signalled, false)),
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    assert((reap_step(pending, outcomes, signalled)).1
        == record_outcome(
            record_many_true(outcomes, cascade_ids(pending, signalled), 0),
            signalled,
            true,
        ));
    // Cascade ids are nonzero (they are pending ids).
    assert forall|k: int|
        0 <= k < cascade_ids(pending, signalled).len()
            implies cascade_ids(pending, signalled)[k] != 0
    by {
        filter_contains_imp_contains(pending, |y: u64| y <= signalled, cascade_ids(pending, signalled)[k]);
        assert(pending.contains(cascade_ids(pending, signalled)[k]));
    }
    record_many_true_correct(
        outcomes,
        cascade_ids(pending, signalled),
        0,
    );
    // The final explicit record for `signalled` preserves outcomes.
    assert forall|p: (u64, bool)|
        record_many_true(outcomes, cascade_ids(pending, signalled), 0).contains(p)
            implies record_outcome(
                record_many_true(outcomes, cascade_ids(pending, signalled), 0),
                signalled,
                true,
            ).contains(p)
    by {
        if signalled == 0
            || outcome_id_present(record_many_true(outcomes, cascade_ids(pending, signalled), 0), signalled) {
            assert(record_outcome(
                record_many_true(outcomes, cascade_ids(pending, signalled), 0),
                signalled,
                true,
            ) == record_many_true(outcomes, cascade_ids(pending, signalled), 0));
        } else {
            assert(record_outcome(
                record_many_true(outcomes, cascade_ids(pending, signalled), 0),
                signalled,
                true,
            ) == record_many_true(outcomes, cascade_ids(pending, signalled), 0).push((signalled, true)));
        }
    }
    assert forall|x: u64|
        pending.contains(x) && x <= signalled
            implies (reap_step(pending, outcomes, signalled)).1.contains((x, true))
                || outcomes.contains((x, false))
    by {
        let idx = pending.lemma_contains_to_index(x);
        assert(pending[idx] == x);
        assert(cascade_ids(pending, signalled).contains(x));
        let cidx = cascade_ids(pending, signalled).lemma_contains_to_index(x);
        assert(cascade_ids(pending, signalled)[cidx] == x);
        assert(record_many_true(outcomes, cascade_ids(pending, signalled), 0).contains((x, true))
            || outcomes.contains((x, false)));
    }
    assert forall|p: (u64, bool)|
        outcomes.contains(p) implies (reap_step(pending, outcomes, signalled)).1.contains(p)
    by {
        if outcomes.contains(p) {
            assert(record_many_true(outcomes, cascade_ids(pending, signalled), 0).contains(p));
        }
    }
    if signalled != 0 {
        if record_many_true(outcomes, cascade_ids(pending, signalled), 0).contains((signalled, true)) {
            assert((reap_step(pending, outcomes, signalled)).1.contains((signalled, true)));
        } else if outcome_id_present(record_many_true(outcomes, cascade_ids(pending, signalled), 0), signalled) {
            assert(record_many_true(outcomes, cascade_ids(pending, signalled), 0).contains((signalled, false)));
            assert(outcomes.contains((signalled, false)));
        } else {
            assert(record_outcome(
                record_many_true(outcomes, cascade_ids(pending, signalled), 0),
                signalled,
                true,
            ).contains((signalled, true)));
            assert((reap_step(pending, outcomes, signalled)).1.contains((signalled, true)));
        }
    }
}

// ── Fresh fence ids ─────────────────────────────────────────────────────────

/// Every pending id is `< bound` (allocated earlier than counter `bound`).
pub open spec fn all_pending_lt(pending: Seq<u64>, bound: u64) -> bool {
    forall|i: int| 0 <= i < pending.len() ==> #[trigger] pending[i] < bound
}

/// Every outcome id is `< bound`.
pub open spec fn all_outcome_ids_lt(outcomes: Seq<(u64, bool)>, bound: u64) -> bool {
    forall|i: int| 0 <= i < outcomes.len() ==> #[trigger] outcomes[i].0 < bound
}

/// `NEXT_FENCE_ID.fetch_add(1)` returns `(old, old + 1)` (:1479, :1510).
pub open spec fn alloc_fence(counter: u64) -> (u64, u64) {
    (counter, (counter + 1u64) as u64)
}

/// INVARIANT 5: a fresh id (the current counter) collides with no
/// earlier-allocated pending id and no earlier-recorded outcome id;
/// and allocation is monotonic and never issues id 0: the fresh id
/// is the old counter (>= 1), the next counter is one larger, so
/// successive allocations are strictly increasing (hence distinct).
/// The `counter < u64::MAX` hypothesis excludes counter wrap, which
/// the kernel's wrapping `fetch_add` does not guard against.
pub proof fn fresh_id_distinct_and_alloc_monotonic(
    pending: Seq<u64>,
    outcomes: Seq<(u64, bool)>,
    counter: u64,
)
    requires
        counter >= 1,
        counter < u64::MAX,
        all_pending_lt(pending, counter),
        all_outcome_ids_lt(outcomes, counter),
    ensures
        !pending.contains(alloc_fence(counter).0),
        !outcome_id_present(outcomes, alloc_fence(counter).0),
        alloc_fence(counter).0 == counter,
        alloc_fence(counter).0 != 0,
        alloc_fence(counter).0 < alloc_fence(counter).1,
        (alloc_fence(counter).1 as int) == (counter as int) + 1,
        alloc_fence(alloc_fence(counter).1).0 > alloc_fence(counter).0,
{
    assert(alloc_fence(counter).0 < alloc_fence(counter).1);
    assert((alloc_fence(counter).1 as int) == (counter as int) + 1);
    if pending.contains(counter) {
        let idx = pending.lemma_contains_to_index(counter);
        assert(pending[idx] == counter);
        assert(pending[idx] < counter);
        assert(false);
    }
    if outcome_id_present(outcomes, counter) {
        if outcomes.contains((counter, true)) {
            let idx = outcomes.lemma_contains_to_index((counter, true));
            assert(outcomes[idx] == (counter, true));
            assert(outcomes[idx].0 < counter);
            assert(false);
        } else {
            assert(outcomes.contains((counter, false)));
            let idx = outcomes.lemma_contains_to_index((counter, false));
            assert(outcomes[idx] == (counter, false));
            assert(outcomes[idx].0 < counter);
            assert(false);
        }
    }
}

// ── Unsignal removal ────────────────────────────────────────────────────────

/// Pending-list half of `note_fence_unsignalled` (:2136):
/// `retain(|p| p.id != id)`.
pub open spec fn remove_exact_id(pending: Seq<u64>, id: u64) -> Seq<u64> {
    pending.filter(u64_ne(id))
}

/// Unsignalled-list half (:2138): push if absent.
pub open spec fn add_unsignalled(unsignalled: Seq<u64>, id: u64) -> Seq<u64> {
    if unsignalled.contains(id) {
        unsignalled
    } else {
        unsignalled.push(id)
    }
}

/// INVARIANT 6: unsignal-removal removes exactly the target id from
/// pending (everything else remains, nothing is invented) and adds
/// exactly that id to the unsignalled list, preserving its contents.
pub proof fn unsignal_removal_removes_exactly(pending: Seq<u64>, unsignalled: Seq<u64>, id: u64)
    ensures
        !remove_exact_id(pending, id).contains(id),
        forall|x: u64|
            x != id && pending.contains(x) ==> (#[trigger] remove_exact_id(pending, id).contains(x)),
        forall|x: u64|
            (#[trigger] remove_exact_id(pending, id).contains(x)) ==> pending.contains(x),
        add_unsignalled(unsignalled, id).contains(id),
        forall|x: u64|
            unsignalled.contains(x) ==> (#[trigger] add_unsignalled(unsignalled, id).contains(x)),
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    if remove_exact_id(pending, id).contains(id) {
        let idx = remove_exact_id(pending, id).lemma_contains_to_index(id);
        assert(remove_exact_id(pending, id)[idx] == id);
        assert(remove_exact_id(pending, id)[idx] != id);
        assert(false);
    }
    assert forall|x: u64|
        x != id && pending.contains(x)
            implies remove_exact_id(pending, id).contains(x)
    by {
        let idx = pending.lemma_contains_to_index(x);
        assert(pending[idx] == x);
        assert(remove_exact_id(pending, id).contains(pending[idx]));
    }
    assert forall|x: u64|
        remove_exact_id(pending, id).contains(x) implies pending.contains(x)
    by {
        assert(pending.filter(u64_ne(id)).contains(x));
        filter_contains_imp_contains(pending, u64_ne(id), x);
    }
    if unsignalled.contains(id) {
        assert(add_unsignalled(unsignalled, id) == unsignalled);
    } else {
        assert(add_unsignalled(unsignalled, id) == unsignalled.push(id));
    }
}

// ── CTX_BUSY miniature ──────────────────────────────────────────────────────

/// Two context slots' busy flags (`CTX_BUSY[slot]`, :1876).
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct BusyState {
    pub busy0: bool,
    pub busy1: bool,
}

/// Busy flag for `slot`; slots >= 2 model `ctx_slot(...) == None`
/// (:1887) and report not-busy (no such context exists to be busy).
pub open spec fn busy_of(state: BusyState, slot: u64) -> bool {
    if slot == 0 {
        state.busy0
    } else if slot == 1 {
        state.busy1
    } else {
        false
    }
}

pub open spec fn set_busy(state: BusyState, slot: u64, val: bool) -> BusyState {
    if slot == 0 {
        BusyState { busy0: val, busy1: state.busy1 }
    } else if slot == 1 {
        BusyState { busy0: state.busy0, busy1: val }
    } else {
        state
    }
}

/// The issue gate shared by `drain_deferred_submits` (:1914-1918) and
/// the direct submit path (:1563-1578): issue iff the slot exists and
/// is not busy; issuing sets busy. A busy slot yields no issue and no
/// state change (the deferred item is re-queued, :1915).
pub open spec fn try_issue(state: BusyState, slot: u64) -> (BusyState, bool) {
    if slot >= 2 || busy_of(state, slot) {
        (state, false)
    } else {
        (set_busy(state, slot, true), true)
    }
}

/// Reap-side retire (:1984): clear the slot's busy flag.
pub open spec fn retire(state: BusyState, slot: u64) -> BusyState {
    set_busy(state, slot, false)
}

/// INVARIANT 7a: an issued submit was issued only from a state where
/// its context was not busy (and the slot exists). There is no
/// issue-while-busy transition in the model.
pub proof fn try_issue_only_when_not_busy(state: BusyState, slot: u64)
    ensures
        try_issue(state, slot).1 ==> slot < 2 && !busy_of(state, slot),
{
    if slot >= 2 || busy_of(state, slot) {
        assert(try_issue(state, slot) == (state, false));
    } else {
        assert(try_issue(state, slot) == (set_busy(state, slot, true), true));
    }
}

/// INVARIANT 7b: issuing sets the issued slot's busy flag and
/// preserves the other slot's flag.
pub proof fn try_issue_sets_busy_preserves_other(state: BusyState, slot: u64)
    ensures
        try_issue(state, slot).1 ==> busy_of(try_issue(state, slot).0, slot),
        try_issue(state, slot).1 ==>
            (forall|other: u64|
                other < 2 && other != slot
                    ==> busy_of(try_issue(state, slot).0, other) == busy_of(state, other)),
{
    if slot == 0 {
        assert(busy_of(state, 0) == state.busy0);
        if busy_of(state, slot) {
            assert(try_issue(state, slot).1 == false);
        } else {
            assert(try_issue(state, slot) == (set_busy(state, slot, true), true));
            assert(busy_of(set_busy(state, slot, true), 0) == true);
            assert(busy_of(set_busy(state, slot, true), 1) == state.busy1);
        }
    } else if slot == 1 {
        assert(busy_of(state, 1) == state.busy1);
        if busy_of(state, slot) {
            assert(try_issue(state, slot).1 == false);
        } else {
            assert(try_issue(state, slot) == (set_busy(state, slot, true), true));
            assert(busy_of(set_busy(state, slot, true), 1) == true);
            assert(busy_of(set_busy(state, slot, true), 0) == state.busy0);
        }
    } else {
        assert(slot >= 2);
        assert(try_issue(state, slot).1 == false);
    }
}

/// INVARIANT 7c: while a context is busy, its deferred submit is not
/// issued and the state is unchanged (the kernel re-queues it in
/// `still_busy`, :1915, for a later drain).
pub proof fn try_issue_while_busy_is_noop(state: BusyState, slot: u64)
    requires
        slot < 2,
        busy_of(state, slot),
    ensures
        try_issue(state, slot).0 == state && !try_issue(state, slot).1,
{
    assert(try_issue(state, slot) == (state, false));
}

/// INVARIANT 7d: retiring clears the slot's busy flag and preserves
/// the other slot — so a deferred submit queued behind a retired
/// context becomes issuable at the next drain (7a's gate passes).
pub proof fn retire_clears_busy_preserves_other(state: BusyState, slot: u64)
    requires
        slot < 2,
    ensures
        !busy_of(retire(state, slot), slot),
        forall|other: u64|
            other < 2 && other != slot
                ==> busy_of(retire(state, slot), other) == busy_of(state, other),
{
    if slot == 0 {
        assert(busy_of(retire(state, slot), 0) == false);
        assert(busy_of(retire(state, slot), 1) == state.busy1);
    } else {
        assert(slot == 1);
        assert(busy_of(retire(state, slot), 1) == false);
        assert(busy_of(retire(state, slot), 0) == state.busy0);
    }
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
