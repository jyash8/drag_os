//! Address-space teardown reference accounting -- the invariant class behind
//! the ~387k unattributed refcount-1 pages (artifacts/memory/HEAP-OOM-RCA.md,
//! LEAK-TEARDOWN-RCA.md). Standalone abstract model (AGENTS.md §13, audit C1)
//! of `destroy_address_space_inner` / `unmap_user_range` (memory/space.rs), the
//! deferred FILE_CACHE put queue (space.rs:546-605) and `Process::drop`
//! (tasks.rs:915-938).
//!
//! A leaf is one PTE reference the AS owns (a huge PMD is its 512 per-page
//! refs, AGENTS §16.14). Per frame: the PageMeta refcount and an owner tag (AS
//! while a leaf that still carries its reference maps it -- queued puts
//! included: the tag follows the reference, not the AS's intent). A queued put
//! after a timed-out shootdown is `abandoned`: still owned, never drained.
//! `flush` is the per-AS round; success covers every translation of this AS,
//! so coverage needs no frame set. Proved: every walk step preserves `inv`;
//! the whole-AS loss modes preserve it too but violate C1/C4, each with a
//! witness. Not modelled: page-table frames, writeback, DSO eviction
//! (dsocache_lifetime.rs), mm-lock upgrade/deferral, frame reuse, a frame
//! mapped twice by one AS.

use vstd::prelude::*;

verus! {

// ── Leaf classes: the destroy walk's classification ─────────────────────
pub spec const CL_PRESENT: int = 0; // present 4K anon/COW: put (space.rs:802)
pub spec const CL_HUGE: int = 1; // 2M/1G anon huge: per-page put (:697-702, :751-758)
pub spec const CL_FILE: int = 2; // FILE_CACHE: put deferred behind the flush (:795, :4370)
pub spec const CL_DEVICE: int = 3; // MMIO/device VMA: skip, no PTE ref (:689-695, :732-738, :771)
pub spec const CL_DEMAND: int = 4; // demand placeholder: not present, cleared only (:764)
pub spec const CL_COW: int = 5; // COW sentinel: not present, breaker owns the put (:764)

pub spec const OWNER_AS: int = 0; // owner tags (`owner`): AS, DSO cache, other, none
pub spec const OWNER_CACHE: int = 1;
pub spec const OWNER_OTHER: int = 2;
pub spec const OWNER_NONE: int = 3;

pub spec const FLUSH_FRESH: int = 0; // per-AS shootdown round outcome
pub spec const FLUSH_OK: int = 1;
pub spec const FLUSH_TIMEOUT: int = 2;

pub struct Leaf {
    pub frame: int,
    pub class: int,
}

pub struct State {
    /// Every leaf the teardown visits, in walk order: fixed for the AS's
    /// lifetime (a huge PMD is already its per-page refs).
    pub leaves: Seq<Leaf>,
    /// Leaves whose put has run (PTE reference dropped).
    pub put: Set<int>,
    /// FILE_CACHE leaves whose put is queued behind the shootdown: the queue
    /// entry owns the reference until the drain (space.rs:574-583).
    pub queued: Set<int>,
    /// PageMeta refcount per frame, all holders (AS + DSO cache + others).
    pub refs: Map<int, int>,
    /// Frames handed back to the buddy allocator.
    pub freed: Set<int>,
    /// Shootdown round for this AS.
    pub flush: int,
    /// Frames whose last AS reference was dropped, awaiting the batch free.
    pub batch: Set<int>,
    /// Frames resident in the DSO cache (owner classification only).
    pub cache: Set<int>,
    /// `Process::drop` has run for this AS.
    pub destroyed: bool,
}

// ── Derived classification ──────────────────────────────────────────────
pub open spec fn has_ref(c: int) -> bool {
    c == CL_PRESENT || c == CL_HUGE || c == CL_FILE
}

pub open spec fn deferred_class(c: int) -> bool {
    c == CL_FILE
}

/// Leaf `i` still carries its reference: not put. A queued put is still a
/// hold -- the queue entry owns the reference.
pub open spec fn holds(s: State, i: int) -> bool {
    0 <= i < s.leaves.len() && has_ref(s.leaves[i].class) && !s.put.contains(i)
}

/// A queued put whose shootdown timed out: never drained, so the reference is
/// owned by nothing that will ever put it (H4 policy, space.rs:812-823).
pub open spec fn abandoned(s: State, i: int) -> bool {
    s.queued.contains(i) && s.flush == FLUSH_TIMEOUT
}

/// The AS still owns a reference to frame `f` -- C4's owner tag is AS exactly
/// when this holds (the tag follows the reference, not the AS's intent).
pub open spec fn as_owns(s: State, f: int) -> bool {
    exists|i: int| 0 <= i < s.leaves.len() && #[trigger] s.leaves[i].frame == f && holds(s, i)
}

pub open spec fn owner(s: State, f: int) -> int {
    if as_owns(s, f) { OWNER_AS } else if s.cache.contains(f) { OWNER_CACHE }
    else if s.refs.dom().contains(f) && s.refs[f] > 0 { OWNER_OTHER } else { OWNER_NONE }
}

// ── Invariants (safety: hold in every reachable state) ──────────────────
pub open spec fn queued_pending(s: State) -> bool {
    forall|i: int| #[trigger] s.queued.contains(i) ==> holds(s, i)
}

/// Every leaf that still carries its reference keeps its frame allocated and
/// out of the free set.
pub open spec fn refs_bound(s: State) -> bool {
    forall|i: int| #[trigger] holds(s, i) ==> s.refs.dom().contains(s.leaves[i].frame)
        && s.refs[s.leaves[i].frame] >= 1 && !s.freed.contains(s.leaves[i].frame)
}

/// C2/C3: a frame is freed only after this AS's completed flush, and only with
/// no reference left -- a timed-out round can therefore never free.
pub open spec fn freed_after_flush(s: State) -> bool {
    forall|f: int| #[trigger] s.freed.contains(f) ==> s.flush == FLUSH_OK
        && s.refs.dom().contains(f) && s.refs[f] == 0
}

/// One leaf per frame: a frame mapped twice by one AS is not modelled.
pub open spec fn frame_unique(s: State) -> bool {
    forall|i: int, j: int| 0 <= i < s.leaves.len() && 0 <= j < s.leaves.len() && i != j
        ==> #[trigger] s.leaves[i].frame != #[trigger] s.leaves[j].frame
}

pub open spec fn inv(s: State) -> bool {
    &&& queued_pending(s)
    &&& refs_bound(s)
    &&& freed_after_flush(s)
    &&& frame_unique(s)
}

// ── Teardown postconditions (liveness: hold when Process::drop returns) ─
/// C1: every leaf that carries a reference is accounted for exactly once --
/// put or abandoned, never neither, never both.
pub open spec fn c1(s: State) -> bool {
    forall|i: int| 0 <= i < s.leaves.len() && #[trigger] has_ref(s.leaves[i].class)
        ==> (s.put.contains(i) || abandoned(s, i))
            && !(s.put.contains(i) && abandoned(s, i))
}

/// C4: no frame's owner tag is the AS -- only a put clears the tag; an
/// abandoned reference stays attributed to the AS.
pub open spec fn c4(s: State) -> bool {
    forall|i: int| 0 <= i < s.leaves.len() && #[trigger] has_ref(s.leaves[i].class)
        ==> s.put.contains(i)
}

pub open spec fn teardown_ok(s: State) -> bool {
    &&& s.destroyed
    &&& c1(s)
    &&& c4(s)
}

// ── Operations: the walk ───────────────────────────────────────────────
/// Present 4K / anon-huge leaf: `free_leaf` -> `cow_put_page`, collect on the
/// last reference (space.rs:400-423, :802, :751-758).
pub open spec fn walk_put(s: State, i: int) -> State {
    if holds(s, i) && !deferred_class(s.leaves[i].class) && !s.queued.contains(i) {
        State { leaves: s.leaves, put: s.put.insert(i), queued: s.queued, refs: s.refs.insert(s.leaves[i].frame, s.refs[s.leaves[i].frame] - 1), freed: s.freed, flush: s.flush, batch: if s.refs[s.leaves[i].frame] - 1 == 0 { s.batch.insert(s.leaves[i].frame) } else { s.batch }, cache: s.cache, destroyed: s.destroyed }
    } else { s }
}

/// FILE_CACHE leaf on the flushed walk: the PTE is cleared but the put is
/// queued, still holding the reference, until the shootdown covers it
/// (`defer_cache_put`, space.rs:579-583, :795, :4370).
pub open spec fn walk_defer(s: State, i: int) -> State {
    if holds(s, i) && deferred_class(s.leaves[i].class) && !s.queued.contains(i) {
        State { leaves: s.leaves, put: s.put, queued: s.queued.insert(i), refs: s.refs, freed: s.freed, flush: s.flush, batch: s.batch, cache: s.cache, destroyed: s.destroyed }
    } else { s }
}

/// Device/MMIO/vdso/demand/sentinel leaf: classified and skipped -- no PTE
/// reference exists to drop (space.rs:689-695, :732-738, :764, :771-774).
pub open spec fn walk_skip(s: State, i: int) -> State {
    s
}

/// 2M/1G split: at frame-reference granularity it moves no reference -- every
/// 4K page of a huge block already carries its own ref (AGENTS §16.14); the
/// split only changes PTE width (space.rs:4234-4241).
pub open spec fn split_huge(s: State, i: int) -> State {
    s
}

pub open spec fn flush_round(s: State, ok: bool) -> State {
    State { leaves: s.leaves, put: s.put, queued: s.queued, refs: s.refs, freed: s.freed, flush: if ok { FLUSH_OK } else { FLUSH_TIMEOUT }, batch: s.batch, cache: s.cache, destroyed: s.destroyed }
}

/// Post-flush drain of one queued FILE_CACHE put (`drain_deferred_cache_puts`,
/// space.rs:599-605; called only on flush success, :824-829).
pub open spec fn drain(s: State, i: int) -> State {
    if s.queued.contains(i) && s.flush == FLUSH_OK {
        State { leaves: s.leaves, put: s.put.insert(i), queued: s.queued.remove(i), refs: s.refs.insert(s.leaves[i].frame, s.refs[s.leaves[i].frame] - 1), freed: s.freed, flush: s.flush, batch: if s.refs[s.leaves[i].frame] - 1 == 0 { s.batch.insert(s.leaves[i].frame) } else { s.batch }, cache: s.cache, destroyed: s.destroyed }
    } else { s }
}

/// Chunked batch free under FRAME_ALLOCATOR (space.rs:834-839), after the flush.
pub open spec fn free_frame(s: State, f: int) -> State {
    if s.flush == FLUSH_OK && s.batch.contains(f) && s.refs.dom().contains(f) && s.refs[f] == 0 {
        State { leaves: s.leaves, put: s.put, queued: s.queued, refs: s.refs, freed: s.freed.insert(f), flush: s.flush, batch: s.batch, cache: s.cache, destroyed: s.destroyed }
    } else { s }
}

/// H4 policy on a timed-out flush (space.rs:812-823): the collected batch is
/// dropped without a free; queued puts stay queued forever (`abandoned`).
pub open spec fn leak_batch(s: State) -> State {
    if s.flush == FLUSH_TIMEOUT {
        State { leaves: s.leaves, put: s.put, queued: s.queued, refs: s.refs, freed: s.freed, flush: s.flush, batch: Set::<int>::empty(), cache: s.cache, destroyed: s.destroyed }
    } else { s }
}

/// `Process::drop` (tasks.rs:915-938): destroy the AS, then drop the process
/// structures. Modelled as the completion marker.
pub open spec fn process_drop(s: State) -> State {
    State { leaves: s.leaves, put: s.put, queued: s.queued, refs: s.refs, freed: s.freed, flush: s.flush, batch: s.batch, cache: s.cache, destroyed: true }
}

// ── Whole-AS loss modes: these skip the walk entirely ───────────────────
/// LOSS 1/2: the exec tail skips the destroy -- `cr3_shared` (another Process
/// still names the old cr3, proc.rs:2043-2046) or the sibling barrier timing
/// out (proc.rs:1780-1783 -> :2048-2052).
pub open spec fn skip_destroy(s: State) -> State {
    s
}

/// LOSS 4: a leaked Thread/Process Arc keeps `Process` alive, so
/// `Process::drop` never runs and the AS has no PROCESS_TABLE owner
/// (tasks.rs:942-949).
pub open spec fn leak_process(s: State) -> State {
    s
}

// ── Preservation over the walk ─────────────────────────────────────────
proof fn queued_pending_unchanged(a: State, b: State)
    requires queued_pending(a), b.leaves == a.leaves, b.put == a.put, b.queued == a.queued
    ensures queued_pending(b)
{
    assert forall|i: int| #[trigger] b.queued.contains(i) implies holds(b, i) by {
        assert(a.queued.contains(i)); assert(holds(a, i));
    }
}

proof fn refs_bound_unchanged(a: State, b: State)
    requires refs_bound(a), b.leaves == a.leaves, b.put == a.put, b.refs == a.refs,
        b.freed == a.freed
    ensures refs_bound(b)
{
    assert forall|i: int| #[trigger] holds(b, i) implies b.refs.dom().contains(b.leaves[i].frame)
        && b.refs[b.leaves[i].frame] >= 1 && !b.freed.contains(b.leaves[i].frame) by {
        assert(holds(a, i));
    }
}

proof fn freed_after_flush_unchanged(a: State, b: State)
    requires freed_after_flush(a), b.freed == a.freed, b.flush == a.flush, b.refs == a.refs
    ensures freed_after_flush(b)
{
    assert forall|f: int| #[trigger] b.freed.contains(f) implies b.flush == FLUSH_OK
        && b.refs.dom().contains(f) && b.refs[f] == 0 by {
        assert(a.freed.contains(f));
    }
}

proof fn frame_unique_unchanged(a: State, b: State)
    requires frame_unique(a), b.leaves == a.leaves
    ensures frame_unique(b)
{
    assert forall|i: int, j: int| 0 <= i < b.leaves.len() && 0 <= j < b.leaves.len() && i != j
        implies #[trigger] b.leaves[i].frame != #[trigger] b.leaves[j].frame by {
        assert(a.leaves[i].frame != a.leaves[j].frame);
    }
}

proof fn inv_unchanged(a: State, b: State)
    requires inv(a), b.leaves == a.leaves, b.put == a.put, b.queued == a.queued,
        b.refs == a.refs, b.freed == a.freed, b.flush == a.flush
    ensures inv(b)
{
    queued_pending_unchanged(a, b); refs_bound_unchanged(a, b);
    freed_after_flush_unchanged(a, b); frame_unique_unchanged(a, b);
}

/// The put step shared by walk_put and drain: dropping one held leaf's
/// reference preserves the reference invariants.
proof fn settle_preserves(s: State, s2: State, i: int)
    requires inv(s), holds(s, i), s2.leaves == s.leaves, s2.put == s.put.insert(i),
        s2.refs == s.refs.insert(s.leaves[i].frame, s.refs[s.leaves[i].frame] - 1),
        s2.freed == s.freed, s2.flush == s.flush
    ensures refs_bound(s2), freed_after_flush(s2), frame_unique(s2)
{
    let f = s.leaves[i].frame;
    assert(s.refs.dom().contains(f) && s.refs[f] >= 1);
    assert(s2.put.contains(i));
    assert forall|j: int| #[trigger] holds(s2, j) implies s2.refs.dom().contains(s2.leaves[j].frame)
        && s2.refs[s2.leaves[j].frame] >= 1 && !s2.freed.contains(s2.leaves[j].frame) by {
        assert(j != i); assert(holds(s, j));
        assert(s.leaves[i].frame != s.leaves[j].frame);
        assert(s2.refs[s.leaves[j].frame] == s.refs[s.leaves[j].frame]);
    }
    assert forall|f2: int| #[trigger] s2.freed.contains(f2) implies s2.flush == FLUSH_OK
        && s2.refs.dom().contains(f2) && s2.refs[f2] == 0 by {
        assert(s.freed.contains(f2)); assert(s.refs[f2] == 0); assert(f2 != f);
    }
    frame_unique_unchanged(s, s2);
}

proof fn put_preserves(s: State, i: int)
    requires inv(s), holds(s, i), !deferred_class(s.leaves[i].class), !s.queued.contains(i)
    ensures inv(walk_put(s, i))
{
    let s2 = walk_put(s, i);
    settle_preserves(s, s2, i);
    assert forall|j: int| #[trigger] s2.queued.contains(j) implies holds(s2, j) by {
        assert(s.queued.contains(j)); assert(j != i);
        assert(holds(s, j)); assert(!s2.put.contains(j));
    }
}

proof fn defer_preserves(s: State, i: int)
    requires inv(s), holds(s, i), deferred_class(s.leaves[i].class), !s.queued.contains(i)
    ensures inv(walk_defer(s, i))
{
    let s2 = walk_defer(s, i);
    assert(s2.leaves == s.leaves && s2.put == s.put && s2.refs == s.refs
        && s2.freed == s.freed && s2.flush == s.flush);
    refs_bound_unchanged(s, s2); freed_after_flush_unchanged(s, s2);
    frame_unique_unchanged(s, s2);
    assert(s2.queued == s.queued.insert(i));
    assert forall|j: int| #[trigger] s2.queued.contains(j) implies holds(s2, j) by {
        assert(s.queued.contains(j) || j == i);
        if j != i { assert(s.queued.contains(j)); }
    }
}

proof fn drain_preserves(s: State, i: int)
    requires inv(s), s.queued.contains(i), s.flush == FLUSH_OK
    ensures inv(drain(s, i))
{
    let s2 = drain(s, i);
    assert(holds(s, i));
    settle_preserves(s, s2, i);
    assert forall|j: int| #[trigger] s2.queued.contains(j) implies holds(s2, j) by {
        assert(s.queued.contains(j)); assert(j != i);
        assert(holds(s, j)); assert(!s2.put.contains(j));
    }
}

proof fn flush_ok_preserves(s: State)
    requires inv(s)
    ensures inv(flush_round(s, true))
{
    let s2 = flush_round(s, true);
    assert(s2.flush == FLUSH_OK);
    queued_pending_unchanged(s, s2); refs_bound_unchanged(s, s2);
    frame_unique_unchanged(s, s2);
    assert forall|f: int| #[trigger] s2.freed.contains(f) implies s2.flush == FLUSH_OK
        && s2.refs.dom().contains(f) && s2.refs[f] == 0 by {
        assert(s.freed.contains(f));
    }
}

proof fn timeout_preserves(s: State)
    requires inv(s), s.freed == Set::<int>::empty()
    ensures inv(flush_round(s, false))
{
    let s2 = flush_round(s, false);
    assert(s2.freed == Set::<int>::empty());
    queued_pending_unchanged(s, s2); refs_bound_unchanged(s, s2);
    frame_unique_unchanged(s, s2);
    assert forall|f: int| #[trigger] s2.freed.contains(f) implies s2.flush == FLUSH_OK
        && s2.refs.dom().contains(f) && s2.refs[f] == 0 by {
        assert(!s2.freed.contains(f));
    }
}

proof fn free_preserves(s: State, f: int)
    requires inv(s), s.flush == FLUSH_OK, s.batch.contains(f), s.refs.dom().contains(f),
        s.refs[f] == 0
    ensures inv(free_frame(s, f))
{
    let s2 = free_frame(s, f);
    assert(s2.freed == s.freed.insert(f));
    queued_pending_unchanged(s, s2); frame_unique_unchanged(s, s2);
    assert forall|i: int| #[trigger] holds(s2, i) implies s2.refs.dom().contains(s2.leaves[i].frame)
        && s2.refs[s2.leaves[i].frame] >= 1 && !s2.freed.contains(s2.leaves[i].frame) by {
        assert(holds(s, i)); assert(s.leaves[i].frame != f);
        assert(!s.freed.contains(s.leaves[i].frame));
    }
    assert forall|f2: int| #[trigger] s2.freed.contains(f2) implies s2.flush == FLUSH_OK
        && s2.refs.dom().contains(f2) && s2.refs[f2] == 0 by {
        if f2 != f { assert(s.freed.contains(f2)); }
    }
}

proof fn leak_batch_preserves(s: State)
    requires inv(s)
    ensures inv(leak_batch(s))
{
    if s.flush == FLUSH_TIMEOUT {
        inv_unchanged(s, leak_batch(s));
    }
}

proof fn drop_preserves(s: State)
    requires inv(s)
    ensures inv(process_drop(s))
{
    inv_unchanged(s, process_drop(s));
}

/// The skipping ops (`walk_skip`, `split_huge`) move no reference at all, so
/// `inv` is unchanged. The loss-mode identities (`skip_destroy`,
/// `leak_process`) are the same.
proof fn identity_preserves(s: State, i: int)
    requires inv(s)
    ensures inv(walk_skip(s, i)), inv(split_huge(s, i))
{
}

/// When the walk has settled every leaf and no AS reference is left,
/// Process::drop's structure teardown is sound.
proof fn teardown_ok_after_drop(s: State)
    requires inv(s), c1(s), c4(s)
    ensures teardown_ok(process_drop(s))
{
}

// ── Witnesses: whole-AS loss modes ──────────────────────────────────────
proof fn pending_breaks_c1(s: State, i: int)
    requires 0 <= i < s.leaves.len(), has_ref(s.leaves[i].class), !s.put.contains(i),
        !abandoned(s, i)
    ensures !c1(s)
{
}

proof fn unput_breaks_c4(s: State, i: int)
    requires 0 <= i < s.leaves.len(), has_ref(s.leaves[i].class), !s.put.contains(i)
    ensures !c4(s)
{
}

/// One AS: an anon page (1 PTE ref), a FILE_CACHE page (PTE ref + cache
/// residency), a device page (no PTE ref).
pub open spec fn base_state() -> State {
    State {
        leaves: seq![Leaf { frame: 10, class: CL_PRESENT }, Leaf { frame: 11, class: CL_FILE },
            Leaf { frame: 12, class: CL_DEVICE }],
        put: Set::empty(), queued: Set::empty(),
        refs: Map::empty().insert(10, 1).insert(11, 2).insert(12, 1),
        freed: Set::empty(), flush: FLUSH_FRESH, batch: Set::empty(),
        cache: Set::empty().insert(11), destroyed: false,
    }
}

/// LOSS 1/2 (cr3_shared skip, sibling barrier timeout): the Process is
/// dropped, its AS was never walked -- 2 referenced pages plus all tables.
pub open spec fn skipped_state() -> State {
    process_drop(skip_destroy(base_state()))
}

proof fn cr3_shared_skip_witness()
    ensures !c4(skipped_state()), !c1(skipped_state())
{
    unput_breaks_c4(skipped_state(), 0);
    pending_breaks_c1(skipped_state(), 0);
}

proof fn sibling_timeout_skip_witness()
    ensures !c4(skipped_state()), !c1(skipped_state())
{
    unput_breaks_c4(skipped_state(), 1);
    pending_breaks_c1(skipped_state(), 1);
}

/// LOSS 3: the walk ran (anon put landed, FILE_CACHE put queued), then the
/// shootdown timed out. Batch frame 10 is never freed; queued frame 11 never
/// drains. 2 pages lost (plus tables).
pub open spec fn flush_timeout_raw() -> State {
    flush_round(walk_skip(walk_defer(walk_put(base_state(), 0), 1), 2), false)
}

proof fn flush_timeout_witness()
    ensures c1(flush_timeout_raw()), !c4(flush_timeout_raw())
{
    let s = flush_timeout_raw();
    unput_breaks_c4(s, 1);
    assert(s.leaves.len() == 3);
    assert forall|i: int| 0 <= i < s.leaves.len() && #[trigger] has_ref(s.leaves[i].class)
        implies (s.put.contains(i) || abandoned(s, i))
            && !(s.put.contains(i) && abandoned(s, i)) by {
        if i == 0 {
            assert(s.put.contains(0)); assert(!s.queued.contains(0));
        } else if i == 1 {
            assert(s.queued.contains(1)); assert(!s.put.contains(1));
            assert(s.flush == FLUSH_TIMEOUT);
        } else {
            assert(i == 2); assert(!has_ref(s.leaves[2].class));
        }
    }
}

/// LOSS 4: the Process Arc leaked -- `Process::drop` never runs, nothing is
/// destroyed or marked. The whole image (all leaves) is lost.
pub open spec fn leaked_process_state() -> State {
    leak_process(base_state())
}

proof fn leaked_process_witness()
    ensures !c4(leaked_process_state()), !c1(leaked_process_state())
{
    unput_breaks_c4(leaked_process_state(), 1);
    pending_breaks_c1(leaked_process_state(), 1);
}

fn main() {}
} // verus!
