//! Formal verification of virtqueue descriptor-allocation invariants.
//!
//! Standalone abstract model (ghost state machine, audit C1 style as in
//! `sockets.rs`) of `VirtQueue` in
//! `crates/kernel/src/drivers/virtio/mod.rs` (:184-542 at the time of
//! writing). It does not import or check kernel code; the relations below
//! were matched to the kernel by inspection at the cited sites.
//!
//! Modelled kernel behaviour:
//! - `alloc_head` (:271-280): scans `1..min(size, max_inflight())` for the
//!   first `!in_flight[i]`, marks it, else `None`. Descriptor 0 is never
//!   handed out here (legacy head-0 path).
//! - `push_at` head>0 arm (:494-517): `descs[0] = head`; each further
//!   descriptor is the first free slot in `1..slots`, marked in
//!   `in_flight` as it is taken; on exhaustion the already-taken extras
//!   are cleared (`descs[1..=i]`, :508-510) and the call fails. On
//!   success `chain_descs[h]`/`chain_len[h]` are published (:515-516).
//!   The head itself stays allocated on failure (callers such as
//!   `push_wait_alloc` release it separately, :454-456).
//! - `release_head` (:286-300): clears `chain_descs[h][..chain_len[h]]`
//!   (each guarded `< max_inflight()`) and `in_flight[h]`, zeroes
//!   `chain_len[h]`. Modelled as removing `chain(head) ∪ {head}` from
//!   the allocated set and emptying the stored chain.
//! - `record_retired` (:302-315): appends `(id, len)` to the FIFO unless
//!   `id == 0`, `id >= max_inflight()`, the id is already queued, or the
//!   queue is full (`max_inflight()`).
//! - `take_retired` (:317-329) / `pop_retired` queued arm (:380-390):
//!   remove the entry (position search / front), shift the rest left
//!   preserving order, then `release_head`.
//! - `consume_used_until` (:340-367): walks used-ring entries in order;
//!   non-matching entries go through `record_retired`, the matching
//!   entry returns its len with *nothing* released or recorded.
//! - `try_retire` (:462-471): `take_retired`, else `consume_used_until`
//!   plus `release_head` on a match.
//!
//! Abstractions / assumptions (stated, per the task):
//! - Descriptor ids are mathematical ints; the modelled candidate range
//!   is `1 <= d < slots` with `slots = min(virtqueue size, max_inflight())`
//!   (kernel `alloc_head`/`push_at` both use exactly that `slots`).
//!   `max_inflight() = 16` (mod.rs:228) and `max_chain() = 8` (:224) are
//!   pinned as literals below, kept in sync by hand (not by
//!   `scripts/verify-verus-pins.sh`).
//! - A chain is stored as a *set* of descriptor ids indexed by head
//!   (kernel: `chain_descs[h][..chain_len[h]]`, length in `chain_len[h]`).
//!   Chain order / `next` linking and the descriptor-ring contents are
//!   not modelled; the extras picked by `push_at` are returned as a
//!   sequence so distinctness is stated over allocation order.
//! - The device/used ring is an input sequence parameter to
//!   `consume_from`/`try_retire` (entries in ring order), not state.
//!   The fresh-used-entry arm of `pop_retired` (:391-405, reading the
//!   ring directly when the retired queue is empty) and the polling
//!   loops in `wait_for_budget` are *not* modelled; `pop_retired` here
//!   is the queued arm only.
//! - `push_at` with `head == 0` is the legacy contiguous path
//!   (:487-493): it writes no `in_flight`/`chain_*` state, modelled as a
//!   no-op success for `1 <= nparts <= slots` (kernel bound is
//!   `parts.len() <= size`, proxied by `slots`).
//! - `record_retired` in the kernel records any nonzero in-range id the
//!   device completed; the subset invariant (bullet 6) is stated under
//!   `wf_alloc`, which every reachable state satisfies because the
//!   device only completes submitted (allocated) heads. Recording an
//!   unallocated id is not excluded by the kernel code and is not
//!   claimed impossible here.
//! - Concurrency (the device lock, `in_flight` races) is not modelled:
//!   transitions are atomic spec functions, matching the lock-held
//!   call sites.
//! - The kernel also bounds `parts.len()` by the raw queue `size`
//!   (:483); the model bounds head>0 chains by `max_chain()` (8) only.
//!   For `size < 8` a too-long chain therefore fails in the model by
//!   allocation exhaustion (with rollback) where the kernel fails
//!   early — same observable outcome (error, no state change).
//! - `wf_alloc` preservation is proved for `alloc_head`
//!   (`alloc_head_preserves_wf_alloc`) and `wf_retired` preservation
//!   for `record_retired` (`record_preserves_wf_retired`). Standalone
//!   `wf_alloc` preservation under `release_head`/`take_retired`/
//!   `pop_retired` is *not* proved (their allocation/chain effects are
//!   proved directly in the invariant 5 theorems); attempts at the
//!   transfer lemmas hit SMT instantiation limits in this toolchain.

use vstd::prelude::*;

verus! {

pub open spec fn max_inflight() -> int {
    16
}

pub open spec fn max_chain() -> int {
    8
}

/// Ghost state of the modelled slice of `VirtQueue`.
/// `chains[h]` is the set of descriptors in head `h`'s published chain
/// (empty iff kernel `chain_len[h] == 0`); `retired` is the FIFO of
/// `(head, len)` pairs (kernel `retired_heads`/`retired_lens[..count]`).
pub struct VQ {
    pub slots: int,
    pub allocated: Set<int>,
    pub chains: Seq<Set<int>>,
    pub retired: Seq<(int, int)>,
}

pub open spec fn chain_of(q: VQ, h: int) -> Set<int> {
    if 0 <= h < q.chains.len() {
        q.chains[h]
    } else {
        Set::empty()
    }
}

pub open spec fn set_nonempty(s: Set<int>) -> bool {
    s.len() > 0
}

pub open spec fn with_chains(q: VQ, chains: Seq<Set<int>>) -> VQ {
    VQ { slots: q.slots, allocated: q.allocated, chains, retired: q.retired }
}

pub open spec fn with_allocated(q: VQ, allocated: Set<int>) -> VQ {
    VQ { slots: q.slots, allocated, chains: q.chains, retired: q.retired }
}

pub open spec fn with_retired(q: VQ, retired: Seq<(int, int)>) -> VQ {
    VQ { slots: q.slots, allocated: q.allocated, chains: q.chains, retired }
}

// -----------------------------------------------------------------------------
// first_free: the (1..slots).find(|&d| !in_flight[d]) scan
// (alloc_head :273-277, push_at :501)
// -----------------------------------------------------------------------------

/// First index in `[i, hi)` not in `alloc`, or -1 if there is none.
pub open spec fn first_free(alloc: Set<int>, i: int, hi: int) -> int
    decreases hi - i,
{
    if i >= hi {
        -1
    } else if !alloc.contains(i) {
        i
    } else {
        first_free(alloc, i + 1, hi)
    }
}

/// INVARIANT (supporting): `first_free` returns the least free candidate,
/// and returns -1 iff every candidate in `[i, hi)` is allocated.
pub proof fn first_free_spec(alloc: Set<int>, i: int, hi: int)
    requires
        0 <= i,
    ensures
        (first_free(alloc, i, hi) == -1 ||
            (i <= first_free(alloc, i, hi) < hi &&
             !(alloc.contains(first_free(alloc, i, hi))) &&
             (forall|k: int| i <= k < first_free(alloc, i, hi) ==> alloc.contains(k)))) &&
        (first_free(alloc, i, hi) == -1 ==>
            (forall|k: int| i <= k < hi ==> alloc.contains(k))) &&
        ((forall|k: int| i <= k < hi ==> alloc.contains(k)) ==> first_free(alloc, i, hi) == -1),
    decreases hi - i,
{
    if i >= hi {
        assert(first_free(alloc, i, hi) == -1);
    } else if !alloc.contains(i) {
        assert(first_free(alloc, i, hi) == i);
        assert(forall|k: int| i <= k < i ==> alloc.contains(k));
    } else {
        first_free_spec(alloc, i + 1, hi);
        let r = first_free(alloc, i + 1, hi);
        assert(first_free(alloc, i, hi) == r);
        if r == -1 {
            assert forall|k: int| i <= k < hi implies alloc.contains(k) by {
                if k == i {
                    assert(alloc.contains(i));
                } else {
                    assert(alloc.contains(k));
                }
            }
        } else {
            assert(i <= r < hi);
            assert forall|k: int| i <= k < r implies alloc.contains(k) by {
                if k == i {
                    assert(alloc.contains(i));
                } else {
                    assert(alloc.contains(k));
                }
            }
        }
        if forall|k: int| i <= k < hi ==> alloc.contains(k) {
            assert(alloc.contains(i));
            assert forall|k: int| i + 1 <= k < hi implies alloc.contains(k) by {
                assert(alloc.contains(k));
            }
            assert(r == -1);
        }
    }
}

// -----------------------------------------------------------------------------
// alloc_head (:271-280)
// -----------------------------------------------------------------------------

/// `alloc_head`: reserve the first free candidate in `[1, slots)`.
/// Returns `(new_state, head)` with `head == -1` for `None`.
pub open spec fn alloc_head(q: VQ) -> (VQ, int) {
    let r = first_free(q.allocated, 1, q.slots);
    if r < 0 {
        (q, -1)
    } else {
        (with_allocated(q, q.allocated.insert(r)), r)
    }
}

/// INVARIANT 1a: a successful `alloc_head` returns a descriptor that was
/// not allocated before, is in `[1, slots)`, and is allocated afterwards;
/// nothing else changes.
pub proof fn alloc_head_some_fresh(q: VQ)
    ensures
        alloc_head(q).1 >= 0 ==>
            1 <= alloc_head(q).1 < q.slots &&
            !(q.allocated.contains(alloc_head(q).1)) &&
            alloc_head(q).0.allocated.contains(alloc_head(q).1) &&
            alloc_head(q).0.chains == q.chains &&
            alloc_head(q).0.retired == q.retired &&
            alloc_head(q).0.slots == q.slots &&
            (forall|k: int| 1 <= k < alloc_head(q).1 ==> q.allocated.contains(k)),
{
    first_free_spec(q.allocated, 1, q.slots);
}

/// INVARIANT 1b: `alloc_head` returns `None` only when every candidate
/// descriptor is allocated (and then only in that case); state is
/// unchanged on failure.
pub proof fn alloc_head_none_only_when_full(q: VQ)
    ensures
        alloc_head(q).1 == -1 ==>
            (forall|d: int| 1 <= d < q.slots ==> q.allocated.contains(d)) &&
            alloc_head(q).0.allocated == q.allocated &&
            alloc_head(q).0.chains == q.chains &&
            alloc_head(q).0.retired == q.retired,
        (forall|d: int| 1 <= d < q.slots ==> q.allocated.contains(d)) ==>
            alloc_head(q).1 == -1,
{
    first_free_spec(q.allocated, 1, q.slots);
}

// -----------------------------------------------------------------------------
// seq_to_set: extras sequence viewed as a set (chain_descs tail)
// -----------------------------------------------------------------------------

/// Fold `s[i..]` into a set.
pub open spec fn seq_to_set(s: Seq<int>, i: int) -> Set<int>
    decreases s.len() - i,
{
    if i >= s.len() {
        Set::empty()
    } else {
        seq_to_set(s, i + 1).insert(s[i])
    }
}

/// Every element of `s[i..]` is in the fold.
pub proof fn seq_to_set_contains_index(s: Seq<int>, i: int, k: int)
    requires
        i <= k < s.len(),
    ensures
        seq_to_set(s, i).contains(s[k]),
    decreases s.len() - i,
{
    if k == i {
        assert(seq_to_set(s, i).contains(s[k]));
    } else {
        seq_to_set_contains_index(s, i + 1, k);
        assert(seq_to_set(s, i).contains(s[k]));
    }
}

/// Every member of the fold comes from `s[i..]`.
pub proof fn seq_to_set_member_is_index(s: Seq<int>, i: int, x: int)
    requires
        seq_to_set(s, i).contains(x),
    ensures
        exists|k: int| i <= k < s.len() && s[k] == x,
    decreases s.len() - i,
{
    if i >= s.len() {
        assert(false);
    } else if x == s[i] {
        assert(exists|k: int| i <= k < s.len() && s[k] == x);
    } else {
        assert(seq_to_set(s, i + 1).contains(x));
        seq_to_set_member_is_index(s, i + 1, x);
        assert(exists|k: int| i <= k < s.len() && s[k] == x);
    }
}

// -----------------------------------------------------------------------------
// retired queue helpers: contains / find / nodup
// -----------------------------------------------------------------------------

/// Whether head `h` occurs in `s[i..]` (kernel `retired_heads.contains`).
pub open spec fn retired_contains(s: Seq<(int, int)>, h: int, i: int) -> bool
    decreases s.len() - i,
{
    if i >= s.len() {
        false
    } else {
        s[i].0 == h || retired_contains(s, h, i + 1)
    }
}

/// Absence from `s[i..]` means no entry there has head `h`.
pub proof fn retired_not_contains_absent(s: Seq<(int, int)>, h: int, i: int)
    requires
        !retired_contains(s, h, i),
    ensures
        forall|k: int| i <= k < s.len() ==> s[k].0 != h,
    decreases s.len() - i,
{
    if i < s.len() {
        retired_not_contains_absent(s, h, i + 1);
        assert(forall|k: int| i <= k < s.len() ==> s[k].0 != h);
    }
}

/// Position of the first entry with head `h` in `s[i..]`, or -1
/// (kernel `position(|&x| x == head)` in `take_retired`, :318-320).
pub open spec fn find_head(s: Seq<(int, int)>, h: int, i: int) -> int
    decreases s.len() - i,
{
    if i >= s.len() {
        -1
    } else if s[i].0 == h {
        i
    } else {
        find_head(s, h, i + 1)
    }
}

/// INVARIANT (supporting): `find_head` returns -1 iff `h` is absent from
/// `[i, len)`, else the first position with head `h`.
pub proof fn find_head_spec(s: Seq<(int, int)>, h: int, i: int)
    requires
        0 <= i,
    ensures
        (find_head(s, h, i) == -1 ||
            (i <= find_head(s, h, i) < s.len() &&
             s[find_head(s, h, i)].0 == h &&
             (forall|k: int| i <= k < find_head(s, h, i) ==> #[trigger] s[k].0 != h))) &&
        (find_head(s, h, i) == -1 ==>
            (forall|k: int| i <= k < s.len() ==> #[trigger] s[k].0 != h)),
    decreases s.len() - i,
{
    if i >= s.len() {
        assert(find_head(s, h, i) == -1);
    } else if s[i].0 == h {
        assert(find_head(s, h, i) == i);
        assert forall|k: int| i <= k < i implies s[k].0 != h by {
            assert(s[k].0 != h);
        }
    } else {
        find_head_spec(s, h, i + 1);
        let r = find_head(s, h, i + 1);
        assert(find_head(s, h, i) == r);
        if r != -1 {
            assert(s[r].0 == h);
            assert forall|k: int| i <= k < r implies s[k].0 != h by {
                if k == i {
                    assert(s[i].0 != h);
                } else {
                    assert(s[k].0 != h);
                }
            }
        } else {
            assert forall|k: int| i <= k < s.len() implies s[k].0 != h by {
                if k == i {
                    assert(s[i].0 != h);
                } else {
                    assert(s[k].0 != h);
                }
            }
        }
    }
}

/// The retired heads are pairwise distinct.
pub open spec fn retired_nodup(s: Seq<(int, int)>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> #[trigger] s[i].0 != #[trigger] s[j].0
}

// -----------------------------------------------------------------------------
// release_head (:286-300)
// -----------------------------------------------------------------------------

/// `release_head`: free `chain(head) ∪ {head}`, clear the stored chain.
/// No-op for `head` outside `[0, max_inflight())` (kernel `h >= MAX_INFLIGHT`
/// early return; negative impossible for `u16`, kept for the int model).
pub open spec fn release_head(q: VQ, head: int) -> VQ {
    if head < 0 || head >= max_inflight() {
        q
    } else {
        VQ {
            slots: q.slots,
            allocated: q.allocated.difference(chain_of(q, head)).remove(head),
            chains: q.chains.update(head, Set::empty()),
            retired: q.retired,
        }
    }
}

/// INVARIANT 5a: `release_head` frees exactly the head's chain plus the
/// head itself; every other allocated descriptor stays allocated.
pub proof fn release_frees_exactly_chain(q: VQ, head: int)
    requires
        0 <= head < max_inflight(),
    ensures
        (forall|x: int| release_head(q, head).allocated.contains(x) ==
            (q.allocated.contains(x) && !(chain_of(q, head).contains(x)) && x != head)) &&
        chain_of(release_head(q, head), head) == Set::empty() &&
        !(release_head(q, head).allocated.contains(head)) &&
        release_head(q, head).retired == q.retired &&
        release_head(q, head).slots == q.slots,
{
    assert(forall|x: int| release_head(q, head).allocated.contains(x) ==
        (q.allocated.contains(x) && !(chain_of(q, head).contains(x)) && x != head));
    assert(chain_of(release_head(q, head), head) == Set::empty());
}

/// INVARIANT 5b: `release_head` does not touch any other head's chain.
pub proof fn release_preserves_other_chains(q: VQ, head: int, h: int)
    requires
        0 <= head < max_inflight(),
        h != head,
        0 <= h < q.chains.len(),
    ensures
        chain_of(release_head(q, head), h) == chain_of(q, h),
{
    assert(chain_of(release_head(q, head), h) == chain_of(q, h));
    assert(chain_of(release_head(q, head), h) == q.chains[h]);
}

/// INVARIANT 5c: `release_head` on an out-of-range head is a no-op.
pub proof fn release_out_of_range_noop(q: VQ, head: int)
    requires
        head < 0 || head >= max_inflight(),
    ensures
        release_head(q, head).allocated == q.allocated &&
        release_head(q, head).chains == q.chains &&
        release_head(q, head).retired == q.retired,
{
    assert(release_head(q, head) == q);
}

// -----------------------------------------------------------------------------
// record_retired (:302-315)
// -----------------------------------------------------------------------------

/// `record_retired`: append `(id, len)` unless the kernel guards reject it
/// (`id == 0`, `id >= max_inflight()`, already queued, or queue full).
pub open spec fn record_retired(q: VQ, id: int, len: int) -> VQ {
    if id == 0 || id >= max_inflight() || id < 0 ||
        retired_contains(q.retired, id, 0) || q.retired.len() >= max_inflight() {
        q
    } else {
        with_retired(q, q.retired.push((id, len)))
    }
}

/// INVARIANT 4a: a successful `record_retired` never inserts a duplicate:
/// the id was absent before, occurs only at the new last position after,
/// and pairwise distinctness of the queue is preserved. Allocation and
/// chains are untouched.
pub proof fn record_retired_no_duplicate(q: VQ, id: int, len: int)
    requires
        id != 0,
        0 <= id < max_inflight(),
        !retired_contains(q.retired, id, 0),
        q.retired.len() < max_inflight(),
        retired_nodup(q.retired),
    ensures
        record_retired(q, id, len).retired.len() == q.retired.len() + 1 &&
        record_retired(q, id, len).retired[q.retired.len() as int] == (id, len) &&
        (forall|k: int| 0 <= k < q.retired.len() ==>
            record_retired(q, id, len).retired[k].0 != id) &&
        retired_nodup(record_retired(q, id, len).retired) &&
        record_retired(q, id, len).allocated == q.allocated &&
        record_retired(q, id, len).chains == q.chains,
{
    retired_not_contains_absent(q.retired, id, 0);
    assert(retired_nodup(record_retired(q, id, len).retired));
    assert forall|i: int, j: int| 0 <= i < j < record_retired(q, id, len).retired.len()
        implies record_retired(q, id, len).retired[i].0 != record_retired(q, id, len).retired[j].0
    by {
        if j < q.retired.len() {
            assert(q.retired[i].0 != q.retired[j].0);
        } else {
            assert(j == q.retired.len());
            assert(record_retired(q, id, len).retired[j] == (id, len));
            assert(q.retired[i].0 != id);
        }
    }
}

/// INVARIANT 4b: `record_retired` of an already-queued (or invalid /
/// zero / overflowing) id is a no-op — in particular no duplicate head
/// is ever enqueued.
pub proof fn record_retired_rejected_is_noop(q: VQ, id: int, len: int)
    requires
        id == 0 || id >= max_inflight() || id < 0 ||
        retired_contains(q.retired, id, 0) || q.retired.len() >= max_inflight(),
    ensures
        record_retired(q, id, len).retired == q.retired &&
        record_retired(q, id, len).allocated == q.allocated &&
        record_retired(q, id, len).chains == q.chains,
{
    assert(record_retired(q, id, len) == q);
}

// -----------------------------------------------------------------------------
// pop_retired, queued arm (:379-390)
// -----------------------------------------------------------------------------

/// Queued arm of `pop_retired`: take the front entry, shift the rest
/// left, release the popped head's chain. `head == -1` is the kernel
/// `None` when the queue is empty (the fresh used-ring arm is not
/// modelled; see module header).
pub open spec fn pop_retired(q: VQ) -> (VQ, int, int) {
    if q.retired.len() == 0 {
        (q, -1, 0)
    } else {
        let e = q.retired[0];
        let q1 = with_retired(q, q.retired.subrange(1, q.retired.len() as int));
        (release_head(q1, e.0), e.0, e.1)
    }
}

/// INVARIANT 4c (FIFO front): `pop_retired` returns exactly the
/// front (oldest recorded) entry, and the remaining queue is the old
/// queue shifted by one, preserving recorded order.
pub proof fn pop_retired_fifo_front(q: VQ)
    requires
        q.retired.len() > 0,
    ensures
        pop_retired(q).1 == q.retired[0].0 &&
        pop_retired(q).2 == q.retired[0].1 &&
        pop_retired(q).0.retired.len() == q.retired.len() - 1 &&
        (forall|k: int| 0 <= k < pop_retired(q).0.retired.len() ==>
            pop_retired(q).0.retired[k] == q.retired[k + 1]) &&
        retired_nodup(q.retired) ==> retired_nodup(pop_retired(q).0.retired),
{
    if retired_nodup(q.retired) {
        assert(retired_nodup(pop_retired(q).0.retired));
        assert forall|i: int, j: int| 0 <= i < j < pop_retired(q).0.retired.len()
            implies pop_retired(q).0.retired[i].0 != pop_retired(q).0.retired[j].0
        by {
            assert(pop_retired(q).0.retired[i] == q.retired[i + 1]);
            assert(pop_retired(q).0.retired[j] == q.retired[j + 1]);
            assert(q.retired[i + 1].0 != q.retired[j + 1].0);
        }
    }
}

/// INVARIANT 4d (FIFO order): two successive pops return the first two
/// recorded heads in recorded order; the tail after them is the queue
/// shifted by two.
pub proof fn pop_retired_fifo_second(q: VQ)
    requires
        q.retired.len() >= 2,
    ensures
        pop_retired(q).1 == q.retired[0].0 &&
        pop_retired(pop_retired(q).0).1 == q.retired[1].0 &&
        pop_retired(pop_retired(q).0).0.retired.len() == q.retired.len() - 2 &&
        (forall|k: int| 0 <= k < pop_retired(pop_retired(q).0).0.retired.len() ==>
            pop_retired(pop_retired(q).0).0.retired[k] == q.retired[k + 2]),
{
    assert(pop_retired(q).1 == q.retired[0].0);
    assert(pop_retired(q).0.retired[0] == q.retired[1]);
    assert(pop_retired(pop_retired(q).0).1 == pop_retired(q).0.retired[0].0);
    assert forall|k: int| 0 <= k < pop_retired(pop_retired(q).0).0.retired.len()
        implies pop_retired(pop_retired(q).0).0.retired[k] == q.retired[k + 2]
    by {
        assert(pop_retired(q).0.retired[k + 1] == q.retired[k + 2]);
    }
}

/// INVARIANT 5d: popping a retired head frees exactly that head's
/// chain (plus the head), because `pop_retired` releases on the way out
/// (mod.rs:388) — and no other head's descriptors.
pub proof fn pop_retired_releases_popped_chain(q: VQ)
    requires
        q.retired.len() > 0,
        0 <= q.retired[0].0 < max_inflight(),
    ensures
        (forall|x: int| pop_retired(q).0.allocated.contains(x) ==
            (q.allocated.contains(x) && !(chain_of(q, q.retired[0].0).contains(x)) &&
             x != q.retired[0].0)),
{
    // release_head on the shifted queue: allocated/chains are those of q.
    assert(chain_of(with_retired(q, q.retired.subrange(1, q.retired.len() as int)), q.retired[0].0)
        == chain_of(q, q.retired[0].0));
    assert forall|x: int| pop_retired(q).0.allocated.contains(x) ==
        (q.allocated.contains(x) && !(chain_of(q, q.retired[0].0).contains(x)) && x != q.retired[0].0)
    by {
        assert(release_head(with_retired(q, q.retired.subrange(1, q.retired.len() as int)), q.retired[0].0).allocated.contains(x) ==
            (q.allocated.contains(x) && !(chain_of(q, q.retired[0].0).contains(x)) && x != q.retired[0].0));
    }
}

// -----------------------------------------------------------------------------
// alloc_extras: push_at's sequential extra-descriptor allocation (:500-514)
// -----------------------------------------------------------------------------

/// Shift lemma for `seq_to_set` over a consed sequence: folding
/// `(seq![d] + s)[i+1..]` is folding `s[i..]`.
pub proof fn seq_to_set_shift(s: Seq<int>, d: int, i: int)
    requires
        0 <= i <= s.len(),
    ensures
        seq_to_set(seq![d] + s, i + 1) == seq_to_set(s, i),
    decreases s.len() - i,
{
    assert((seq![d] + s).len() as int == s.len() as int + 1);
    if i >= s.len() {
        assert(seq_to_set(seq![d] + s, i + 1) == Set::empty());
        assert(seq_to_set(s, i) == Set::empty());
    } else {
        seq_to_set_shift(s, d, i + 1);
        assert((seq![d] + s)[i + 1] == s[i]);
        assert(seq_to_set(seq![d] + s, i + 1)
            == seq_to_set(seq![d] + s, i + 2).insert((seq![d] + s)[i + 1]));
        assert(seq_to_set(s, i) == seq_to_set(s, i + 1).insert(s[i]));
    }
}

/// Folding a consed sequence inserts the consed element into the fold.
pub proof fn seq_to_set_cons(s: Seq<int>, d: int)
    ensures
        seq_to_set(seq![d] + s, 0) == seq_to_set(s, 0).insert(d),
{
    seq_to_set_shift(s, d, 0);
    assert((seq![d] + s)[0] == d);
    assert(seq_to_set(seq![d] + s, 0) == seq_to_set(seq![d] + s, 1).insert(d));
}

/// `push_at`'s extra allocation loop (:500-514), as a batch: repeatedly
/// take the first free candidate in `[1, slots)`, marking it allocated
/// before the next search. Returns `(success, allocated', extras)` where
/// `allocated'` includes the partial allocations on failure (the kernel
/// rollback loop that clears them is modelled in `push_at` itself).
/// Extras are in allocation order.
pub open spec fn alloc_extras(cur: Set<int>, slots: int, need: int) -> (bool, Set<int>, Seq<int>)
    decreases need,
{
    if need <= 0 {
        (true, cur, Seq::empty())
    } else {
        let d = first_free(cur, 1, slots);
        if d < 0 {
            (false, cur, Seq::empty())
        } else {
            let res = alloc_extras(cur.insert(d), slots, need - 1);
            (res.0, res.1, seq![d] + res.2)
        }
    }
}

/// INVARIANT 2 (core): the sequential extra allocation picks descriptors
/// in `[1, slots)` that are pairwise distinct, disjoint from the
/// previously allocated set, and allocated in the result; the result
/// allocated set is exactly `cur` plus the extras. On failure fewer
/// than `need` extras were picked and every candidate is allocated in
/// the (partial) result — the exhaustion witness for the rollback.
pub open spec fn extras_ok(cur: Set<int>, slots: int, need: int) -> bool {
    alloc_extras(cur, slots, need).0
}

pub open spec fn extras_alloc(cur: Set<int>, slots: int, need: int) -> Set<int> {
    alloc_extras(cur, slots, need).1
}

pub open spec fn extras_seq(cur: Set<int>, slots: int, need: int) -> Seq<int> {
    alloc_extras(cur, slots, need).2
}

pub open spec fn extras_len(cur: Set<int>, slots: int, need: int) -> int {
    alloc_extras(cur, slots, need).2.len() as int
}

pub proof fn alloc_extras_spec(cur: Set<int>, slots: int, need: int)
    requires
        0 <= need,
    ensures
        extras_len(cur, slots, need) <= need,
        extras_ok(cur, slots, need) ==> extras_len(cur, slots, need) == need,
        !extras_ok(cur, slots, need) ==> extras_len(cur, slots, need) < need,
        (forall|i: int| 0 <= i < extras_seq(cur, slots, need).len() ==>
            1 <= extras_seq(cur, slots, need)[i] < slots &&
            !cur.contains(extras_seq(cur, slots, need)[i]) &&
            extras_alloc(cur, slots, need).contains(extras_seq(cur, slots, need)[i])),
        (forall|i: int, j: int| 0 <= i < j < extras_seq(cur, slots, need).len() ==>
            extras_seq(cur, slots, need)[i] != extras_seq(cur, slots, need)[j]),
        (forall|x: int| extras_alloc(cur, slots, need).contains(x) ==>
            cur.contains(x) || seq_to_set(extras_seq(cur, slots, need), 0).contains(x)),
        (forall|x: int| cur.contains(x) ==> extras_alloc(cur, slots, need).contains(x)),
        (forall|x: int| seq_to_set(extras_seq(cur, slots, need), 0).contains(x) ==>
            !cur.contains(x)),
        !extras_ok(cur, slots, need) ==>
            (forall|d: int| 1 <= d < slots ==>
                extras_alloc(cur, slots, need).contains(d)),
    decreases need,
{
    if need <= 0 {
        assert(alloc_extras(cur, slots, need) == (true, cur, Seq::empty()));
        assert(seq_to_set(Seq::empty(), 0) == Set::empty());
    } else {
        let d = first_free(cur, 1, slots);
        first_free_spec(cur, 1, slots);
        if d < 0 {
            assert(first_free(cur, 1, slots) == -1);
            assert(alloc_extras(cur, slots, need) == (false, cur, Seq::empty()));
            assert(seq_to_set(Seq::empty(), 0) == Set::empty());
            assert(forall|ddd: int| 1 <= ddd < slots ==> cur.contains(ddd));
        } else {
            assert(1 <= d < slots && !cur.contains(d));
            alloc_extras_spec(cur.insert(d), slots, need - 1);
            let res2 = alloc_extras(cur.insert(d), slots, need - 1);
            assert(alloc_extras(cur, slots, need) == (res2.0, res2.1, seq![d] + res2.2));
            assert(extras_ok(cur, slots, need) == res2.0);
            assert(extras_alloc(cur, slots, need) == res2.1);
            assert(extras_seq(cur, slots, need) == seq![d] + res2.2);
            assert(extras_ok(cur.insert(d), slots, need - 1) == res2.0);
            assert(extras_alloc(cur.insert(d), slots, need - 1) == res2.1);
            assert(extras_seq(cur.insert(d), slots, need - 1) == res2.2);
            seq_to_set_cons(res2.2, d);
            assert((seq![d] + res2.2).len() as int == res2.2.len() as int + 1);
            assert((seq![d] + res2.2)[0] == d);
            assert(cur.insert(d).contains(d));
            assert(res2.1.contains(d));
            // Per-index range / disjointness / allocatedness.
            assert forall|i: int| 0 <= i < (seq![d] + res2.2).len() implies
                1 <= (seq![d] + res2.2)[i] < slots &&
                !cur.contains((seq![d] + res2.2)[i]) &&
                res2.1.contains((seq![d] + res2.2)[i])
            by {
                if i == 0 {
                    assert((seq![d] + res2.2)[i] == d);
                } else {
                    assert((seq![d] + res2.2)[i] == res2.2[i - 1]);
                    assert(!cur.insert(d).contains(res2.2[i - 1]));
                    assert(!cur.contains(res2.2[i - 1]));
                }
            }
            // Pairwise distinctness.
            assert forall|i: int, j: int| 0 <= i < j < (seq![d] + res2.2).len() implies
                (seq![d] + res2.2)[i] != (seq![d] + res2.2)[j]
            by {
                assert((seq![d] + res2.2)[j] == res2.2[j - 1]);
                if i == 0 {
                    assert((seq![d] + res2.2)[i] == d);
                    assert(!cur.insert(d).contains(res2.2[j - 1]));
                    assert(res2.2[j - 1] != d);
                } else {
                    assert((seq![d] + res2.2)[i] == res2.2[i - 1]);
                    assert(res2.2[i - 1] != res2.2[j - 1]);
                }
            }
            // Result allocated set is cur plus extras.
            assert forall|x: int| res2.1.contains(x) implies
                cur.contains(x) || seq_to_set(seq![d] + res2.2, 0).contains(x)
            by {
                if cur.insert(d).contains(x) {
                    assert(x == d || cur.contains(x));
                    if x == d {
                        assert(seq_to_set(res2.2, 0).insert(d).contains(x));
                        assert(seq_to_set(seq![d] + res2.2, 0).contains(x));
                    }
                } else {
                    assert(seq_to_set(res2.2, 0).contains(x));
                    assert(seq_to_set(seq![d] + res2.2, 0).contains(x));
                }
            }
            assert forall|x: int| cur.contains(x) implies res2.1.contains(x) by {
                assert(cur.insert(d).contains(x));
                assert(res2.1.contains(x));
            }
            // Extras are disjoint from cur (as a set).
            assert forall|x: int| seq_to_set(seq![d] + res2.2, 0).contains(x) implies
                !cur.contains(x)
            by {
                assert(seq_to_set(res2.2, 0).insert(d).contains(x));
                assert(x == d || seq_to_set(res2.2, 0).contains(x));
                if x == d {
                    assert(!cur.contains(x));
                } else {
                    assert(!cur.insert(d).contains(x));
                    assert(!cur.contains(x));
                }
            }
            if res2.0 == false {
                assert forall|ddd: int| 1 <= ddd < slots implies res2.1.contains(ddd) by {
                    assert(res2.1.contains(ddd));
                }
            }
        }
    }
}

// -----------------------------------------------------------------------------
// push_at (:473-542), head > 0 arm modelled; head == 0 legacy arm is a
// state no-op (:487-493 writes no in_flight/chain state)
// -----------------------------------------------------------------------------

/// `push_at` allocation core. Returns `(new_state, success, extras)`.
/// On allocation failure the extras taken so far are rolled back
/// (kernel loop :508-510 clears `descs[1..=i]`), so the allocated set
/// is restored; the head stays allocated and no chain is published
/// (kernel returns before :515-516).
pub open spec fn push_at(q: VQ, head: int, nparts: int) -> (VQ, bool, Seq<int>) {
    if head == 0 {
        if 1 <= nparts && nparts <= q.slots {
            (q, true, Seq::empty())
        } else {
            (q, false, Seq::empty())
        }
    } else if head < 1 || head >= max_inflight() || nparts < 1 ||
        nparts > max_chain() || set_nonempty(chain_of(q, head)) {
        (q, false, Seq::empty())
    } else {
        let res = alloc_extras(q.allocated, q.slots, nparts - 1);
        if res.0 {
            (VQ {
                slots: q.slots,
                allocated: res.1,
                chains: q.chains.update(head, seq_to_set(res.2, 0).insert(head)),
                retired: q.retired,
            }, true, res.2)
        } else {
            (VQ {
                slots: q.slots,
                allocated: res.1.difference(seq_to_set(res.2, 0)),
                chains: q.chains,
                retired: q.retired,
            }, false, res.2)
        }
    }
}

/// INVARIANT 2: on success, `push_at`'s extra descriptors are pairwise
/// distinct, distinct from the head and from every previously allocated
/// descriptor, in `[1, slots)`, and allocated afterwards; the published
/// chain is exactly `{head} ∪ extras`, the allocated set grows by
/// exactly the extras, and no other head's chain / retired queue changes.
pub proof fn push_at_success_disjoint_distinct(q: VQ, head: int, nparts: int)
    requires
        1 <= head < max_inflight(),
        1 <= nparts <= max_chain(),
        !set_nonempty(chain_of(q, head)),
        q.chains.len() == max_inflight(),
        q.allocated.contains(head),
    ensures
        push_at(q, head, nparts).1 ==>
            push_at(q, head, nparts).2.len() as int == nparts - 1 &&
            (forall|i: int, j: int| 0 <= i < j < push_at(q, head, nparts).2.len() ==>
                push_at(q, head, nparts).2[i] != push_at(q, head, nparts).2[j]) &&
            (forall|i: int| 0 <= i < push_at(q, head, nparts).2.len() ==>
                1 <= push_at(q, head, nparts).2[i] < q.slots &&
                !q.allocated.contains(push_at(q, head, nparts).2[i]) &&
                push_at(q, head, nparts).2[i] != head &&
                push_at(q, head, nparts).0.allocated.contains(push_at(q, head, nparts).2[i]) &&
                chain_of(push_at(q, head, nparts).0, head).contains(push_at(q, head, nparts).2[i])) &&
            chain_of(push_at(q, head, nparts).0, head)
                == seq_to_set(push_at(q, head, nparts).2, 0).insert(head) &&
            (forall|x: int| push_at(q, head, nparts).0.allocated.contains(x) ==
                (q.allocated.contains(x) || seq_to_set(push_at(q, head, nparts).2, 0).contains(x))) &&
            (forall|h: int| h != head && 0 <= h < q.chains.len() ==>
                chain_of(push_at(q, head, nparts).0, h) == chain_of(q, h)) &&
            push_at(q, head, nparts).0.retired == q.retired &&
            push_at(q, head, nparts).0.slots == q.slots,
{
    alloc_extras_spec(q.allocated, q.slots, nparts - 1);
    let res = alloc_extras(q.allocated, q.slots, nparts - 1);
    if res.0 {
        assert(push_at(q, head, nparts).1);
        assert(push_at(q, head, nparts).2 == res.2);
        assert(push_at(q, head, nparts).0.allocated == res.1);
        assert(chain_of(push_at(q, head, nparts).0, head)
            == seq_to_set(res.2, 0).insert(head));
        assert forall|h: int| h != head && 0 <= h < q.chains.len() implies
            chain_of(push_at(q, head, nparts).0, h) == chain_of(q, h)
        by {
            assert(chain_of(push_at(q, head, nparts).0, h) == q.chains[h]);
            assert(chain_of(q, h) == q.chains[h]);
        }
        assert forall|x: int| push_at(q, head, nparts).0.allocated.contains(x) ==
            (q.allocated.contains(x) || seq_to_set(res.2, 0).contains(x))
        by {
            if q.allocated.contains(x) {
                assert(res.1.contains(x));
                assert(push_at(q, head, nparts).0.allocated.contains(x));
            } else if seq_to_set(res.2, 0).contains(x) {
                seq_to_set_member_is_index(res.2, 0, x);
                assert(res.1.contains(x));
                assert(push_at(q, head, nparts).0.allocated.contains(x));
            } else {
                assert(!res.1.contains(x));
                assert(!push_at(q, head, nparts).0.allocated.contains(x));
            }
        }
        assert forall|i: int| 0 <= i < res.2.len() implies
            push_at(q, head, nparts).2[i] != head
        by {
            // An extra equal to head would be a previously allocated
            // descriptor: the head was reserved by alloc_head (the
            // `q.allocated.contains(head)` precondition), and extras are
            // disjoint from the previously allocated set.
            assert(res.2[i] != head);
        }
        assert(chain_of(push_at(q, head, nparts).0, head)
            == seq_to_set(push_at(q, head, nparts).2, 0).insert(head));
    }
}

/// INVARIANT 3: allocation failure in `push_at` rolls back completely:
/// the allocated set afterwards equals the allocated set before (the
/// partial extras taken by the loop are exactly the ones the kernel
/// rollback loop clears), no chain is published, retired queue untouched.
pub proof fn push_at_failure_rolls_back(q: VQ, head: int, nparts: int)
    requires
        1 <= head < max_inflight(),
        1 <= nparts <= max_chain(),
        !set_nonempty(chain_of(q, head)),
    ensures
        !extras_ok(q.allocated, q.slots, nparts - 1) ==>
            push_at(q, head, nparts).1 == false &&
            push_at(q, head, nparts).0.allocated == q.allocated &&
            push_at(q, head, nparts).0.chains == q.chains &&
            push_at(q, head, nparts).0.retired == q.retired &&
            push_at(q, head, nparts).0.slots == q.slots,
{
    alloc_extras_spec(q.allocated, q.slots, nparts - 1);
    let res = alloc_extras(q.allocated, q.slots, nparts - 1);
    if res.0 == false {
        assert(!push_at(q, head, nparts).1);
        assert(push_at(q, head, nparts).0.allocated
            == res.1.difference(seq_to_set(res.2, 0)));
        assert forall|x: int| res.1.difference(seq_to_set(res.2, 0)).contains(x) ==
            q.allocated.contains(x)
        by {
            if q.allocated.contains(x) {
                assert(res.1.contains(x));
                assert(!seq_to_set(res.2, 0).contains(x));
                assert(res.1.difference(seq_to_set(res.2, 0)).contains(x));
            } else {
                assert(!res.1.difference(seq_to_set(res.2, 0)).contains(x));
            }
        }
        assert(push_at(q, head, nparts).0.allocated == q.allocated);
    }
}

/// `push_at` guard failures (chain too long / head out of range / head
/// already has a chain) happen before any allocation in the kernel
/// (:483-497) and are no-ops here.
pub proof fn push_at_guard_failure_noop(q: VQ, head: int, nparts: int)
    requires
        head == 0 && !(1 <= nparts && nparts <= q.slots) ||
        head != 0 && (head < 1 || head >= max_inflight() || nparts < 1 ||
            nparts > max_chain() || set_nonempty(chain_of(q, head))),
    ensures
        push_at(q, head, nparts).1 == false &&
        push_at(q, head, nparts).0.allocated == q.allocated &&
        push_at(q, head, nparts).0.chains == q.chains &&
        push_at(q, head, nparts).0.retired == q.retired,
{
    assert(push_at(q, head, nparts) == (q, false, Seq::empty()));
}

// -----------------------------------------------------------------------------
// take_retired (:317-329)
// -----------------------------------------------------------------------------

/// `take_retired`: remove `head`'s entry from the retired FIFO at its
/// searched position (remaining entries keep their relative order, the
/// kernel shift loop :322-325), then release the head's chain.
pub open spec fn take_retired(q: VQ, head: int) -> (VQ, bool, int) {
    let pos = find_head(q.retired, head, 0);
    if pos < 0 {
        (q, false, 0)
    } else {
        let removed = q.retired.subrange(0, pos) +
            q.retired.subrange(pos + 1, q.retired.len() as int);
        let q1 = with_retired(q, removed);
        (release_head(q1, head), true, q.retired[pos].1)
    }
}

/// INVARIANT 5e: a `take_retired` hit removes exactly that entry
/// (order of the others preserved), returns its len, and frees exactly
/// the head's chain plus the head — no other descriptors.
pub proof fn take_retired_hit_releases_chain(q: VQ, head: int)
    requires
        0 <= head < max_inflight(),
        find_head(q.retired, head, 0) >= 0,
        retired_nodup(q.retired),
    ensures
        take_retired(q, head).1 &&
        take_retired(q, head).2 == q.retired[find_head(q.retired, head, 0)].1 &&
        take_retired(q, head).0.retired.len() as int == q.retired.len() as int - 1 &&
        (forall|x: int| take_retired(q, head).0.allocated.contains(x) ==
            (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head)) &&
        (forall|k: int| 0 <= k < take_retired(q, head).0.retired.len() ==>
            take_retired(q, head).0.retired[k].0 != head),
{
    find_head_spec(q.retired, head, 0);
    let pos = find_head(q.retired, head, 0);
    assert(0 <= pos < q.retired.len());
    assert(q.retired[pos].0 == head);
    release_frees_exactly_chain(with_retired(q, q.retired.subrange(0, pos) +
        q.retired.subrange(pos + 1, q.retired.len() as int)), head);
    assert(chain_of(with_retired(q, q.retired.subrange(0, pos) +
        q.retired.subrange(pos + 1, q.retired.len() as int)), head) == chain_of(q, head));
    assert(take_retired(q, head).1);
    assert(take_retired(q, head).2 == q.retired[pos].1);
    assert forall|x: int| take_retired(q, head).0.allocated.contains(x) ==
        (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head)
    by {
        assert(release_head(with_retired(q, q.retired.subrange(0, pos) +
            q.retired.subrange(pos + 1, q.retired.len() as int)), head).allocated.contains(x) ==
            (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head));
    }
    assert(take_retired(q, head).0.retired.len() as int == q.retired.len() as int - 1);
    assert forall|k: int| 0 <= k < pos implies
        take_retired(q, head).0.retired[k] == q.retired[k]
    by {
        assert(take_retired(q, head).0.retired[k] ==
            (q.retired.subrange(0, pos) +
                q.retired.subrange(pos + 1, q.retired.len() as int))[k]);
        assert(q.retired.subrange(0, pos)[k] == q.retired[k]);
        assert(take_retired(q, head).0.retired[k] == q.retired[k]);
    }
    assert forall|k: int| pos <= k < take_retired(q, head).0.retired.len() implies
        take_retired(q, head).0.retired[k] == q.retired[k + 1]
    by {
        assert(q.retired.subrange(pos + 1, q.retired.len() as int)[k - pos] == q.retired[k + 1]);
        assert(take_retired(q, head).0.retired[k] == q.retired[k + 1]);
    }
    assert forall|k: int| 0 <= k < take_retired(q, head).0.retired.len() implies
        take_retired(q, head).0.retired[k].0 != head
    by {
        if k < pos {
            assert(take_retired(q, head).0.retired[k] == q.retired[k]);
            assert(q.retired[k].0 != q.retired[pos].0);
        } else {
            assert(take_retired(q, head).0.retired[k] == q.retired[k + 1]);
            assert(q.retired[pos].0 != q.retired[k + 1].0);
        }
    }
}

/// `take_retired` on a head that is not queued is a no-op (`None` in the
/// kernel, :318-320).
pub proof fn take_retired_miss_noop(q: VQ, head: int)
    requires
        find_head(q.retired, head, 0) == -1,
    ensures
        take_retired(q, head).1 == false &&
        take_retired(q, head).0.allocated == q.allocated &&
        take_retired(q, head).0.chains == q.chains &&
        take_retired(q, head).0.retired == q.retired,
{
    assert(take_retired(q, head) == (q, false, 0));
}

// -----------------------------------------------------------------------------
// consume_used_until (:340-367), device ring as an entry sequence
// -----------------------------------------------------------------------------

/// `consume_used_until` over an abstracted used-ring entry sequence
/// (:340-367): entries are examined in order; a non-matching entry is
/// recorded retired (:365) and examination continues; the matching
/// entry returns its len with no recording and no release (:361-364).
pub open spec fn consume_from(q: VQ, head: int, entries: Seq<(int, int)>, i: int)
    -> (VQ, bool, int)
    decreases entries.len() - i,
{
    if i >= entries.len() {
        (q, false, 0)
    } else if entries[i].0 == head {
        (q, true, entries[i].1)
    } else {
        consume_from(record_retired(q, entries[i].0, entries[i].1), head, entries, i + 1)
    }
}

/// A matching first entry is returned without recording or releasing
/// anything (mod.rs:361-364) — the caller releases only after reading
/// the response (`wait_for_budget` :436, `try_retire` :467).
pub proof fn consume_first_match(q: VQ, head: int, entries: Seq<(int, int)>, i: int)
    requires
        i < entries.len(),
        entries[i].0 == head,
    ensures
        consume_from(q, head, entries, i).1 &&
        consume_from(q, head, entries, i).2 == entries[i].1 &&
        consume_from(q, head, entries, i).0.retired == q.retired &&
        consume_from(q, head, entries, i).0.allocated == q.allocated &&
        consume_from(q, head, entries, i).0.chains == q.chains,
{
    assert(consume_from(q, head, entries, i) == (q, true, entries[i].1));
}

/// One non-matching entry before the match: exactly that entry is
/// recorded (subject to `record_retired`'s guards), allocation and
/// chains are untouched, and the matched len is returned.
pub proof fn consume_records_then_match(q: VQ, head: int, entries: Seq<(int, int)>, i: int)
    requires
        i + 1 < entries.len(),
        entries[i].0 != head,
        entries[i + 1].0 == head,
    ensures
        consume_from(q, head, entries, i).1 &&
        consume_from(q, head, entries, i).2 == entries[i + 1].1 &&
        consume_from(q, head, entries, i).0.retired ==
            record_retired(q, entries[i].0, entries[i].1).retired &&
        consume_from(q, head, entries, i).0.allocated == q.allocated &&
        consume_from(q, head, entries, i).0.chains == q.chains,
{
    assert(consume_from(q, head, entries, i) ==
        consume_from(record_retired(q, entries[i].0, entries[i].1), head, entries, i + 1));
    assert(consume_from(record_retired(q, entries[i].0, entries[i].1), head, entries, i + 1) ==
        (record_retired(q, entries[i].0, entries[i].1), true, entries[i + 1].1));
    assert(record_retired(q, entries[i].0, entries[i].1).allocated == q.allocated);
    assert(record_retired(q, entries[i].0, entries[i].1).chains == q.chains);
}

// -----------------------------------------------------------------------------
// try_retire (:462-471)
// -----------------------------------------------------------------------------

/// `try_retire`: retired-queue hit via `take_retired`, else a used-ring
/// match via `consume_from` plus release.
pub open spec fn try_retire(q: VQ, head: int, entries: Seq<(int, int)>) -> (VQ, bool) {
    let t = take_retired(q, head);
    if t.1 {
        (t.0, true)
    } else {
        let c = consume_from(t.0, head, entries, 0);
        if c.1 {
            (release_head(c.0, head), true)
        } else {
            (c.0, false)
        }
    }
}

/// `try_retire` on a queued head: succeeds, queue shrinks by one with
/// head gone, and exactly the head's chain is freed.
pub proof fn try_retire_retired_hit(q: VQ, head: int, entries: Seq<(int, int)>)
    requires
        0 <= head < max_inflight(),
        find_head(q.retired, head, 0) >= 0,
        retired_nodup(q.retired),
    ensures
        try_retire(q, head, entries).1 &&
        (forall|x: int| try_retire(q, head, entries).0.allocated.contains(x) ==
            (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head)) &&
        try_retire(q, head, entries).0.retired.len() as int == q.retired.len() as int - 1,
{
    take_retired_hit_releases_chain(q, head);
    assert(take_retired(q, head).1);
    assert(try_retire(q, head, entries) == (take_retired(q, head).0, true));
}

/// `try_retire` on a fresh used-ring match (head not queued): succeeds,
/// records nothing, and frees exactly the head's chain.
pub proof fn try_retire_consume_hit(q: VQ, head: int, entries: Seq<(int, int)>)
    requires
        0 <= head < max_inflight(),
        find_head(q.retired, head, 0) == -1,
        entries.len() > 0,
        entries[0].0 == head,
    ensures
        try_retire(q, head, entries).1 &&
        try_retire(q, head, entries).0.retired == q.retired &&
        (forall|x: int| try_retire(q, head, entries).0.allocated.contains(x) ==
            (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head)),
{
    take_retired_miss_noop(q, head);
    consume_first_match(q, head, entries, 0);
    release_frees_exactly_chain(q, head);
    assert(take_retired(q, head) == (q, false, 0));
    assert(consume_from(q, head, entries, 0) == (q, true, entries[0].1));
    assert(try_retire(q, head, entries) == (release_head(q, head), true));
    assert forall|x: int| try_retire(q, head, entries).0.allocated.contains(x) ==
        (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head)
    by {
        assert(release_head(q, head).allocated.contains(x) ==
            (q.allocated.contains(x) && !chain_of(q, head).contains(x) && x != head));
    }
}

// -----------------------------------------------------------------------------
// Well-formedness: chain ownership and retired-head invariants
// (bullets 5 and 6 stated over reachable states)
// -----------------------------------------------------------------------------

/// Contains transfers across set equality.
pub proof fn set_contains_of_eq(s1: Set<int>, s2: Set<int>, x: int)
    requires
        s1 == s2,
        s1.contains(x),
    ensures
        s2.contains(x),
{
}

/// Minimal-context transfer: membership in `s.insert(x)` (viewed through
/// an equal set `alloc2`) preserves the range `[1, hi)`.
pub proof fn insert_contains_range_transfer(s: Set<int>, x: int, alloc2: Set<int>, hi: int)
    requires
        alloc2 == s.insert(x),
        1 <= x && x < hi,
        (forall|d: int| s.contains(d) ==> 1 <= d && d < hi),
    ensures
        (forall|d: int| alloc2.contains(d) ==> 1 <= d && d < hi),
{
    assert forall|d: int| alloc2.contains(d) implies 1 <= d && d < hi by {
        set_contains_of_eq(alloc2, s.insert(x), d);
        assert(s.insert(x).contains(d));
        assert(s.contains(d) || d == x);
        if d == x {
            assert(1 <= d && d < hi);
        } else {
            assert(s.contains(d));
            assert(1 <= d && d < hi);
        }
    }
}

/// Minimal-context transfer: if `h`'s chain descriptors are allocated in
/// `q1`, they are allocated in `q2` when chains and allocation agree.
pub proof fn chain_subset_at_transfer(q1: VQ, q2: VQ, h: int)
    requires
        q1.chains == q2.chains,
        q1.allocated == q2.allocated,
        0 <= h && h < q1.chains.len(),
        (forall|d: int| chain_of(q1, h).contains(d) ==> q1.allocated.contains(d)),
    ensures
        (forall|d: int| chain_of(q2, h).contains(d) ==> q2.allocated.contains(d)),
{
    assert forall|d: int| chain_of(q2, h).contains(d) implies q2.allocated.contains(d) by {
        assert(chain_of(q2, h) == q2.chains[h]);
        assert(chain_of(q1, h) == q1.chains[h]);
        assert(q2.chains[h] == q1.chains[h]);
        assert(q2.chains[h].contains(d));
        assert(q1.chains[h].contains(d));
        assert(chain_of(q1, h).contains(d));
        assert(q1.allocated.contains(d));
        set_contains_of_eq(q1.allocated, q2.allocated, d);
        assert(q2.allocated.contains(d));
    }
}

/// Minimal-context transfer: chains allocated in `q_old` stay allocated
/// in `q_new` when `q_new`'s allocation is `q_old`'s plus one insert and
/// the chains arrays agree. Ensures shape matches the `wf_alloc`
/// chain-subset clause.
pub proof fn chain_subset_grow_forall(q_old: VQ, q_new: VQ, extra: int)
    requires
        q_old.chains == q_new.chains,
        q_new.allocated == q_old.allocated.insert(extra),
        q_old.chains.len() == max_inflight(),
        (forall|h: int, d: int| 0 <= h < max_inflight() &&
            #[trigger] chain_of(q_old, h).contains(d) ==> q_old.allocated.contains(d)),
    ensures
        (forall|h: int, d: int| 0 <= h < max_inflight() &&
            #[trigger] chain_of(q_new, h).contains(d) ==> q_new.allocated.contains(d)),
{
    assert forall|h: int, d: int| 0 <= h < max_inflight() &&
        chain_of(q_new, h).contains(d) implies q_new.allocated.contains(d)
    by {
        assert(chain_of(q_new, h) == q_new.chains[h]);
        assert(chain_of(q_old, h) == q_old.chains[h]);
        assert(q_new.chains[h] == q_old.chains[h]);
        assert(q_new.chains[h].contains(d));
        assert(q_old.chains[h].contains(d));
        assert(chain_of(q_old, h).contains(d));
        assert(q_old.allocated.contains(d));
        assert(q_old.allocated.insert(extra).contains(d));
        set_contains_of_eq(q_old.allocated.insert(extra), q_new.allocated, d);
        assert(q_new.allocated.contains(d));
    }
}


/// Minimal-context transfer: pairwise chain disjointness is preserved
/// across equal chains arrays. Ensures shape matches the `wf_alloc`
/// disjointness clause (out-of-range heads have empty chains since
/// `chains.len() == MAX_INFLIGHT`).
pub proof fn chains_disjoint_transfer(q_old: VQ, q_new: VQ)
    requires
        q_old.chains == q_new.chains,
        q_old.chains.len() == max_inflight(),
        (forall|h1: int, h2: int, d: int| h1 != h2 &&
            chain_of(q_old, h1).contains(d) && chain_of(q_old, h2).contains(d) ==> false),
    ensures
        (forall|h1: int, h2: int, d: int| h1 != h2 &&
            chain_of(q_new, h1).contains(d) && chain_of(q_new, h2).contains(d) ==> false),
{
    assert forall|h1: int, h2: int, d: int| h1 != h2 &&
        chain_of(q_new, h1).contains(d) && chain_of(q_new, h2).contains(d)
    implies false by {
        if 0 <= h1 < max_inflight() && 0 <= h2 < max_inflight() {
            assert(chain_of(q_new, h1) == q_new.chains[h1]);
            assert(chain_of(q_old, h1) == q_old.chains[h1]);
            assert(q_new.chains[h1] == q_old.chains[h1]);
            assert(q_new.chains[h1].contains(d));
            assert(q_old.chains[h1].contains(d));
            assert(chain_of(q_old, h1).contains(d));
            assert(chain_of(q_new, h2) == q_new.chains[h2]);
            assert(chain_of(q_old, h2) == q_old.chains[h2]);
            assert(q_new.chains[h2] == q_old.chains[h2]);
            assert(q_new.chains[h2].contains(d));
            assert(q_old.chains[h2].contains(d));
            assert(chain_of(q_old, h2).contains(d));
            assert(false);
        } else if !(0 <= h1 < max_inflight()) {
            assert(chain_of(q_new, h1) == Set::empty());
            assert(false);
        } else {
            assert(chain_of(q_new, h2) == Set::empty());
            assert(false);
        }
    }
}

/// Minimal-context transfer: a nonempty chain containing its head is
/// preserved across equal chains arrays (range-shaped, matching the
/// `wf_alloc` own-head clause).
pub proof fn chain_own_head_transfer(q_old: VQ, q_new: VQ)
    requires
        q_old.chains == q_new.chains,
        q_old.chains.len() == max_inflight(),
        (forall|h: int| 0 <= h < max_inflight() && set_nonempty(chain_of(q_old, h)) ==>
            chain_of(q_old, h).contains(h)),
    ensures
        (forall|h: int| 0 <= h < max_inflight() && set_nonempty(chain_of(q_new, h)) ==>
            chain_of(q_new, h).contains(h)),
{
    assert forall|h: int| 0 <= h < max_inflight() &&
        set_nonempty(chain_of(q_new, h)) implies chain_of(q_new, h).contains(h)
    by {
        assert(chain_of(q_new, h) == q_new.chains[h]);
        assert(chain_of(q_old, h) == q_old.chains[h]);
        assert(q_new.chains[h] == q_old.chains[h]);
        assert(set_nonempty(chain_of(q_old, h)));
        assert(chain_of(q_old, h).contains(h));
        assert(q_old.chains[h].contains(h));
        assert(q_new.chains[h].contains(h));
        assert(chain_of(q_new, h).contains(h));
    }
}


/// Minimal-context transfer: the reserved-head clause of `wf_alloc` is
/// preserved when allocation grows by inserting a fresh descriptor
/// `extra` (not previously allocated) and chains arrays agree.
pub proof fn reserved_head_transfer(q_old: VQ, q_new: VQ, extra: int)
    requires
        q_old.chains == q_new.chains,
        q_old.chains.len() == max_inflight(),
        q_new.chains.len() == max_inflight(),
        q_new.allocated == q_old.allocated.insert(extra),
        !q_old.allocated.contains(extra),
        (forall|h: int, d: int| 0 <= h < max_inflight() &&
            chain_of(q_old, h).contains(d) ==> q_old.allocated.contains(d)),
        (forall|h: int, h2: int| h != h2 && 0 <= h < max_inflight() &&
            q_old.allocated.contains(h) &&
            !set_nonempty(chain_of(q_old, h)) ==> !chain_of(q_old, h2).contains(h)),
    ensures
        (forall|h: int, h2: int| h != h2 && 0 <= h < max_inflight() &&
            q_new.allocated.contains(h) &&
            !set_nonempty(chain_of(q_new, h)) ==> !chain_of(q_new, h2).contains(h)),
{
    assert forall|h: int, h2: int| h != h2 && 0 <= h < max_inflight() &&
        q_new.allocated.contains(h) && !set_nonempty(chain_of(q_new, h))
    implies !chain_of(q_new, h2).contains(h) by {
        assert(chain_of(q_new, h) == q_new.chains[h]);
        assert(chain_of(q_old, h) == q_old.chains[h]);
        assert(q_new.chains[h] == q_old.chains[h]);
        assert(!set_nonempty(chain_of(q_old, h)));
        if 0 <= h2 < max_inflight() {
            assert(chain_of(q_new, h2) == q_new.chains[h2]);
            assert(chain_of(q_old, h2) == q_old.chains[h2]);
            assert(q_new.chains[h2] == q_old.chains[h2]);
            if h == extra {
                assert(!chain_of(q_old, h2).contains(h));
            } else {
                set_contains_of_eq(q_new.allocated, q_old.allocated.insert(extra), h);
                assert(q_old.allocated.insert(extra).contains(h));
                assert(q_old.allocated.contains(h) || h == extra);
                assert(q_old.allocated.contains(h));
                assert(!chain_of(q_old, h2).contains(h));
            }
            assert(q_old.chains[h2].contains(h) == q_new.chains[h2].contains(h));
            assert(!q_old.chains[h2].contains(h));
            assert(!q_new.chains[h2].contains(h));
            assert(!chain_of(q_new, h2).contains(h));
        } else {
            assert(chain_of(q_new, h2) == Set::empty());
            assert(!chain_of(q_new, h2).contains(h));
        }
    }
}


/// Allocation-side well-formedness. The clauses are the kernel's
/// `in_flight` discipline restated over ghost state:
/// - candidates/chains live in `[1, slots)`, `slots <= MAX_INFLIGHT`;
/// - every chain descriptor is allocated;
/// - distinct heads' chains are disjoint (no double allocation);
/// - a nonempty chain contains its own head (`descs[0] == head`, :498);
/// - a reserved-but-unpublished head (`allocated`, chain empty) is not
///   inside any other head's chain (extras are only taken from
///   `!in_flight` slots, :501, and the head's own slot is in flight).
/// The last two clauses are range-restricted to `0 <= h < MAX_INFLIGHT`;
/// outside that range `chain_of` is empty whenever `chains.len() == 16`,
/// so the restriction loses no reachable state.
pub open spec fn wf_alloc(q: VQ) -> bool {
    q.chains.len() == max_inflight() &&
    1 <= q.slots && q.slots <= max_inflight() &&
    (forall|d: int| q.allocated.contains(d) ==> 1 <= d < q.slots) &&
    (forall|h: int, d: int| 0 <= h < max_inflight() &&
        chain_of(q, h).contains(d) ==> q.allocated.contains(d)) &&
    (forall|h1: int, h2: int, d: int| h1 != h2 &&
        chain_of(q, h1).contains(d) && chain_of(q, h2).contains(d) ==> false) &&
    (forall|h: int| 0 <= h < max_inflight() && set_nonempty(chain_of(q, h)) ==>
        chain_of(q, h).contains(h)) &&
    (forall|h: int, h2: int| h != h2 && 0 <= h < max_inflight() &&
        q.allocated.contains(h) &&
        !set_nonempty(chain_of(q, h)) ==> !chain_of(q, h2).contains(h))
}

/// Retired-queue well-formedness: bounded, duplicate-free, heads are
/// valid nonzero ids still allocated (kernel `record_retired` guards,
/// :303-311, plus the device only completes submitted heads).
pub open spec fn wf_retired(q: VQ) -> bool {
    q.retired.len() <= max_inflight() &&
    retired_nodup(q.retired) &&
    (forall|i: int| 0 <= i < q.retired.len() ==>
        1 <= q.retired[i].0 && q.retired[i].0 < max_inflight() &&
        q.allocated.contains(q.retired[i].0))
}

/// INVARIANT 6: a head recorded in the retired queue keeps all of its
/// chain descriptors allocated — they cannot be handed out by
/// `alloc_head` (or any extra allocation) while recorded, because
/// allocation only takes descriptors outside the allocated set.
pub proof fn recorded_chain_subset_allocated(q: VQ)
    requires
        wf_alloc(q),
        wf_retired(q),
    ensures
        forall|i: int, d: int| 0 <= i < q.retired.len() &&
            #[trigger] chain_of(q, q.retired[i].0).contains(d) ==>
            q.allocated.contains(d),
{
    assert(forall|h: int, d: int| 0 <= h < max_inflight() &&
        chain_of(q, h).contains(d) ==> q.allocated.contains(d));
    assert(forall|i: int| 0 <= i < q.retired.len() ==>
        1 <= q.retired[i].0 && q.retired[i].0 < max_inflight());
    assert forall|i: int, d: int| 0 <= i < q.retired.len() &&
        chain_of(q, q.retired[i].0).contains(d) implies q.allocated.contains(d)
    by {
        assert(q.allocated.contains(d));
    }
}

/// INVARIANT 6 (dynamic): recording a currently allocated head keeps
/// the queue well-formed, and the recorded head's chain stays allocated
/// (recording changes neither allocation nor chains).
pub proof fn record_preserves_wf_retired(q: VQ, id: int, len: int)
    requires
        wf_alloc(q),
        wf_retired(q),
        0 < id < max_inflight(),
        !retired_contains(q.retired, id, 0),
        q.retired.len() < max_inflight(),
        q.allocated.contains(id),
    ensures
        wf_retired(record_retired(q, id, len)) &&
        (forall|d: int| chain_of(record_retired(q, id, len), id).contains(d) ==>
            record_retired(q, id, len).allocated.contains(d)) &&
        record_retired(q, id, len).retired[q.retired.len() as int] == (id, len),
{
    assert(retired_nodup(q.retired));
    record_retired_no_duplicate(q, id, len);
    assert(record_retired(q, id, len).retired.len() as int == q.retired.len() as int + 1);
    assert(record_retired(q, id, len).allocated == q.allocated);
    assert(record_retired(q, id, len).chains == q.chains);
    assert(forall|h: int, d: int| 0 <= h < max_inflight() &&
        chain_of(q, h).contains(d) ==> q.allocated.contains(d));
    assert(q.chains.len() == max_inflight());
    assert(forall|i: int| 0 <= i < q.retired.len() ==>
        q.allocated.contains(q.retired[i].0));
    assert forall|k: int| 0 <= k < record_retired(q, id, len).retired.len() implies
        record_retired(q, id, len).allocated.contains(record_retired(q, id, len).retired[k].0)
    by {
        if k < q.retired.len() {
            assert(record_retired(q, id, len).retired[k] == q.retired[k]);
            assert(q.allocated.contains(q.retired[k].0));
        } else {
            assert(k == q.retired.len() as int);
            assert(record_retired(q, id, len).retired[k] == (id, len));
            assert(record_retired(q, id, len).allocated.contains(id));
        }
    }
    chain_subset_at_transfer(q, record_retired(q, id, len), id);
    assert(wf_retired(record_retired(q, id, len)));
}

/// `alloc_head` preserves allocation well-formedness: in particular the
/// freshly reserved head is in no existing chain (its old chain is
/// empty by the disjointness/subset clauses below), and existing
/// chains stay allocated in the grown set.
pub proof fn alloc_head_preserves_wf_alloc(q: VQ)
    requires
        wf_alloc(q),
    ensures
        wf_alloc(alloc_head(q).0),
{
    first_free_spec(q.allocated, 1, q.slots);
    alloc_head_some_fresh(q);
    assert(q.chains.len() == max_inflight());
    assert(1 <= q.slots && q.slots <= max_inflight());
    assert(forall|d: int| q.allocated.contains(d) ==> 1 <= d < q.slots);
    assert(forall|h: int, d: int| 0 <= h < max_inflight() &&
        chain_of(q, h).contains(d) ==> q.allocated.contains(d));
    assert(forall|h1: int, h2: int, d: int| h1 != h2 &&
        chain_of(q, h1).contains(d) && chain_of(q, h2).contains(d) ==> false);
    assert(forall|h: int| 0 <= h < max_inflight() && set_nonempty(chain_of(q, h)) ==>
        chain_of(q, h).contains(h));
    assert(forall|h: int, h2: int| h != h2 && 0 <= h < max_inflight() &&
        q.allocated.contains(h) &&
        !set_nonempty(chain_of(q, h)) ==> !chain_of(q, h2).contains(h));
    assert(alloc_head(q).1 == first_free(q.allocated, 1, q.slots));
    if alloc_head(q).1 < 0 {
        assert(alloc_head(q).0 == q);
        assert(wf_alloc(alloc_head(q).0));
    } else {
        let r = alloc_head(q).1;
        assert(alloc_head(q).0.allocated == q.allocated.insert(r));
        assert(alloc_head(q).0.chains == q.chains);
        assert(alloc_head(q).0.slots == q.slots);
        assert(1 <= r < q.slots && !q.allocated.contains(r));
        assert(alloc_head(q).0.chains.len() == max_inflight());
        insert_contains_range_transfer(q.allocated, r, alloc_head(q).0.allocated, q.slots);
        chain_subset_grow_forall(q, alloc_head(q).0, r);
        chains_disjoint_transfer(q, alloc_head(q).0);
        chain_own_head_transfer(q, alloc_head(q).0);
        reserved_head_transfer(q, alloc_head(q).0, r);
        assert(alloc_head(q).0.chains.len() == max_inflight());
        assert(wf_alloc(alloc_head(q).0));
    }
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
