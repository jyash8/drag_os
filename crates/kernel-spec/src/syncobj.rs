//! Formal verification of the DRM syncobj timeline/wait/signal protocol.
//!
//! Standalone abstract model (audit C1: unlinked to the kernel binary) of
//! `crates/kernel/src/drivers/drm/syncobj.rs` and the wait loop in
//! `crates/kernel/src/drivers/drm/mod.rs`, as used by mywima: the compositor
//! waits on out-fences and passes in-fences on every atomic KMS commit.
//!
//! Modelled kernel behaviour:
//! - `SyncObj` (syncobj.rs:48-65) is a signaled-point watermark plus a
//!   point -> fence map. This model keeps the watermark and the *waits* keyed
//!   by point: `Timeline { signaled, waits }`, where `waits` is the multiset
//!   of parked waits as a sequence of `Wait { point, waiter }`.
//! - `signal_point_collect` (syncobj.rs:142-168): the watermark only moves
//!   forward (`if point > self.signaled_point`), every point at or below it
//!   is signaled, and the map drops the superseded entries
//!   (`retain(|&p, _| p >= point)`). `signal` below models the watermark and
//!   wake halves; fence callbacks are a separate step.
//! - Wait readiness (syncobj.rs:198-241, mod.rs:5963-6034): a timeline point
//!   is ready iff `signaled_point >= point`. The wait loop returns when the
//!   point is ready, returns ETIME once the deadline passed, and otherwise
//!   parks on the handle with a bounded TICKS deadline, re-checking after
//!   each wake. Point 0 is answered by the binary fence / chain head, not by
//!   the watermark, and is modelled separately as `Binary`.
//! - `fire_eventfds` (syncobj.rs:395-459): registrations are *claimed*
//!   (removed under `EVENTFDS`), re-tested against the object, fired when
//!   their point is signaled, and otherwise requeued. A fired registration
//!   is gone, so its eventfd is raised at most once, and only after the
//!   point was signaled.
//! - The out-fence eventfd of a virtgpu submit is created at counter 0 and
//!   raised only on the host-confirmed completion path (virtgpu.rs:1267-1285,
//!   1882-1925); the fence cascade that raises it exactly once is
//!   `take_cascade` (virtgpu_fence.rs:181-197), already modelled in
//!   `fence_outcomes.rs`. This module models the registration -> raise
//!   protocol on top of a timeline state.
//!
//! NOT modelled / scope limits:
//! - Handle tables, `Arc` refcounting, per-open-file ownership, and the
//!   lock order `SYNCOBJ_FILES -> SyncObjFile -> SyncObj` (syncobj.rs:29).
//! - Fence objects and their callbacks: `signal` is an abstract watermark
//!   update, not `DmaFence::signal`.
//! - Scheduler park/wake mechanics (`wake_syncoff_waiters`, tasks.rs:1035)
//!   and lost-wakeup re-checks: the model states which waits a signal wakes,
//!   not how the queue is drained. The multi-handle WAIT_ALL scan is not
//!   modelled; each parked thread/point pair is one `Wait`.
//! - Eventfd counter arithmetic (`semaphore` vs saturating add,
//!   syncobj.rs:373-386), the `try_lock` retry budget (syncobj.rs:423-440),
//!   and requeue dedup (syncobj.rs:442-455).
//! - Binary point 0 is the object's single fence, not a timeline watermark;
//!   `Binary` is therefore a separate two-state model, not identified with
//!   `Timeline` point 0.

use vstd::prelude::*;
use vstd::seq_lib::*;

verus! {

// ── Parked waits and timeline state ─────────────────────────────────────────

/// One parked wait: the timeline point it waits for and the waiting thread.
/// The kernel parks the whole thread on a handle
/// (`PendingBlock::Syncobj { file_id, handle, deadline, pid }`,
/// tasks/wait.rs:89-92) and re-checks every point after each wake; this
/// model records the point so the wake set is a function of the timeline
/// state alone.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Wait {
    pub point: int,
    pub waiter: int,
}

/// A timeline syncobj's signal state and its parked waits.
pub struct Timeline {
    /// Highest point known signaled (kernel `signaled_point`, syncobj.rs:59).
    pub signaled: int,
    /// Parked waits, keyed by point.
    pub waits: Seq<Wait>,
}

/// A point is ready iff the watermark has reached it
/// (syncobj.rs:224-230: `signaled_point >= point`).
pub open spec fn ready(t: Timeline, p: int) -> bool {
    p <= t.signaled
}

/// Named filter predicates: definition and proof sites share one predicate
/// term, so vstd's filter lemmas instantiate.
pub open spec fn waits_at_point(p: int) -> spec_fn(Wait) -> bool {
    |w: Wait| w.point == p
}

/// The waits parked at exactly `p` (the keyed view of `waits`).
pub open spec fn waits_at(t: Timeline, p: int) -> Seq<Wait> {
    t.waits.filter(waits_at_point(p))
}

// ── Wait semantics ──────────────────────────────────────────────────────────

/// One wait-loop iteration's outcome (mod.rs:5978-6032).
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The point is ready: the wait returns without parking.
    Complete,
    /// Not ready, deadline not reached: the caller parks.
    Parked,
    /// Not ready and the deadline passed: ETIME (mod.rs:6024-6026).
    TimedOut,
}

/// Ready first, then the deadline, else park.
pub open spec fn wait_outcome(t: Timeline, p: int, now: int, deadline: int) -> WaitOutcome {
    if ready(t, p) {
        WaitOutcome::Complete
    } else if now >= deadline {
        WaitOutcome::TimedOut
    } else {
        WaitOutcome::Parked
    }
}

/// Record a parked wait (mod.rs:6027-6032). A wait that can complete
/// immediately is not recorded: the loop checks readiness before parking.
pub open spec fn park(t: Timeline, p: int, waiter: int) -> Timeline {
    if ready(t, p) {
        t
    } else {
        Timeline {
            signaled: t.signaled,
            waits: t.waits.push(Wait { point: p, waiter }),
        }
    }
}

/// INVARIANT 1a (wait success): a wait completes iff its point is ready.
pub proof fn wait_complete_iff_ready(t: Timeline, p: int, now: int, deadline: int)
    ensures
        (wait_outcome(t, p, now, deadline) == WaitOutcome::Complete) <==> ready(t, p),
{
    if ready(t, p) {
        assert(wait_outcome(t, p, now, deadline) == WaitOutcome::Complete);
    } else {
        if now >= deadline {
            assert(wait_outcome(t, p, now, deadline) == WaitOutcome::TimedOut);
        } else {
            assert(wait_outcome(t, p, now, deadline) == WaitOutcome::Parked);
        }
    }
}

/// INVARIANT 1b (wait monotone in the point): a wait for `p` that succeeds
/// also succeeds for every `p' <= p`.
pub proof fn ready_monotone_point(t: Timeline, p: int, p2: int)
    requires
        ready(t, p),
        p2 <= p,
    ensures
        ready(t, p2),
{
}

/// INVARIANT 1c (park before the deadline, timeout at it): with the point
/// not ready, the wait parks while the deadline is in the future and times
/// out once it is reached -- never completes.
pub proof fn wait_parks_before_deadline(t: Timeline, p: int, now: int, deadline: int)
    requires
        !ready(t, p),
        now < deadline,
    ensures
        wait_outcome(t, p, now, deadline) == WaitOutcome::Parked,
{
}

pub proof fn wait_times_out_at_deadline(t: Timeline, p: int, now: int, deadline: int)
    requires
        !ready(t, p),
        now >= deadline,
    ensures
        wait_outcome(t, p, now, deadline) == WaitOutcome::TimedOut,
{
}

// ── Signal ─────────────────────────────────────────────────────────────────

pub open spec fn reached(p: int) -> spec_fn(Wait) -> bool {
    |w: Wait| w.point <= p
}

pub open spec fn beyond(p: int) -> spec_fn(Wait) -> bool {
    |w: Wait| w.point > p
}

/// Waits woken by a signal at `p`: every wait whose point is at or below `p`.
pub open spec fn woken(t: Timeline, p: int) -> Seq<Wait> {
    t.waits.filter(reached(p))
}

/// `signal_point_collect`'s watermark and wake halves: the watermark becomes
/// the max, every wait at or below it is removed (woken), the rest stay.
pub open spec fn signal(t: Timeline, p: int) -> Timeline {
    Timeline {
        signaled: if p > t.signaled { p } else { t.signaled },
        waits: t.waits.filter(beyond(p)),
    }
}

/// INVARIANT 2a (signaled is monotone): a signal never lowers the watermark,
/// and always reaches the signaled point.
pub proof fn signal_watermark_monotone(t: Timeline, p: int)
    ensures
        t.signaled <= signal(t, p).signaled,
        p <= signal(t, p).signaled,
{
    if p > t.signaled {
        assert(signal(t, p).signaled == p);
    } else {
        assert(signal(t, p).signaled == t.signaled);
    }
}

/// The watermark after a sequence of signals -- the only way it ever moves.
pub open spec fn watermark_trail(t: Timeline, points: Seq<int>, i: int) -> int
    decreases points.len() - i,
{
    if i >= points.len() {
        t.signaled
    } else {
        watermark_trail(signal(t, points[i]), points, i + 1)
    }
}

/// INVARIANT 2b (monotone over a whole trail): after any sequence of
/// signals the watermark is at least the starting value and at least every
/// signaled point.
pub proof fn watermark_trail_monotone(t: Timeline, points: Seq<int>, i: int)
    requires
        0 <= i <= points.len(),
    ensures
        t.signaled <= watermark_trail(t, points, i),
        forall|k: int| i <= k < points.len() ==> #[trigger] points[k] <= watermark_trail(t, points, i),
    decreases points.len() - i,
{
    if i >= points.len() {
        assert(watermark_trail(t, points, i) == t.signaled);
    } else {
        let t1 = signal(t, points[i]);
        signal_watermark_monotone(t, points[i]);
        watermark_trail_monotone(t1, points, i + 1);
        assert(watermark_trail(t, points, i) == watermark_trail(t1, points, i + 1));
        assert(t.signaled <= watermark_trail(t, points, i));
        assert forall|k: int|
            i <= k < points.len()
                implies #[trigger] points[k] <= watermark_trail(t, points, i)
        by {
            if k == i {
                assert(points[i] <= t1.signaled);
                assert(t1.signaled <= watermark_trail(t1, points, i + 1));
            } else {
                assert(i + 1 <= k);
                assert(k < points.len());
                assert(points[k] <= watermark_trail(t1, points, i + 1));
            }
        }
    }
}

/// INVARIANT 2c (a success stays a success): a ready point remains ready
/// after any signal.
pub proof fn signal_preserves_ready(t: Timeline, p: int, q: int)
    requires
        ready(t, p),
    ensures
        ready(signal(t, q), p),
{
    signal_watermark_monotone(t, q);
}

/// INVARIANT 2d (parked waits complete): a wait parked for `p` completes
/// once any signal reaches `p`.
pub proof fn parked_wait_completes_on_signal(t: Timeline, p: int, q: int)
    requires
        !ready(t, p),
        p <= q,
    ensures
        ready(signal(t, q), p),
{
    signal_watermark_monotone(t, q);
}

// ── Wake set: every wait at or below the point, exactly once ───────────────

/// Every element of a filtered sequence was in the original sequence.
/// (vstd's filter lemmas give predicate satisfaction and the keeps
/// direction, but not this subset direction.)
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

/// INVARIANT 3 (wake set): a wait is woken at `p` iff it was parked and its
/// point is at or below `p`.
pub proof fn woken_iff_pending(t: Timeline, p: int, w: Wait)
    ensures
        woken(t, p).contains(w) <==> t.waits.contains(w) && w.point <= p,
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    if woken(t, p).contains(w) {
        assert(reached(p)(w));
        assert(w.point <= p);
        filter_contains_imp_contains(t.waits, reached(p), w);
    }
    if t.waits.contains(w) && w.point <= p {
        assert(reached(p)(w));
        assert(woken(t, p).contains(w));
    }
}

/// INVARIANT 4a (exactly once, value level): a wait woken by `signal(t, p)`
/// is never woken again by a later signal at `q` -- it was removed.
pub proof fn signal_wakes_at_most_once(t: Timeline, p: int, q: int, w: Wait)
    ensures
        woken(t, p).contains(w) ==> !woken(signal(t, p), q).contains(w),
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    if woken(t, p).contains(w) {
        assert(reached(p)(w));
        assert(w.point <= p);
        if woken(signal(t, p), q).contains(w) {
            filter_contains_imp_contains(signal(t, p).waits, reached(q), w);
            assert(signal(t, p).waits.contains(w));
            assert(signal(t, p).waits == t.waits.filter(beyond(p)));
            filter_contains_imp_contains(t.waits, beyond(p), w);
            assert(w.point > p);
        }
    }
}

/// No waiter appears in two parked waits (a thread is parked at most once).
pub open spec fn no_dup_waiters(waits: Seq<Wait>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < waits.len() ==> #[trigger] waits[i].waiter != #[trigger] waits[j].waiter
}

/// Under `no_dup_waiters`, two positions holding the same waiter coincide.
pub proof fn no_dup_waiters_index_eq(waits: Seq<Wait>, i: int, j: int)
    requires
        no_dup_waiters(waits),
        0 <= i < waits.len(),
        0 <= j < waits.len(),
        waits[i].waiter == waits[j].waiter,
    ensures
        i == j,
{
    if i < j {
        assert(waits[i].waiter != waits[j].waiter);
    } else if j < i {
        assert(waits[j].waiter != waits[i].waiter);
    }
}

/// INVARIANT 4b (exactly once, waiter level): under parked-once, a waiter
/// woken by one signal is never woken by another.
pub proof fn signal_wakes_each_waiter_at_most_once(t: Timeline, p: int, q: int)
    requires
        no_dup_waiters(t.waits),
    ensures
        forall|i: int, j: int|
            0 <= i < woken(t, p).len() && 0 <= j < woken(signal(t, p), q).len()
                ==> #[trigger] woken(t, p)[i].waiter
                    != #[trigger] woken(signal(t, p), q)[j].waiter,
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    assert forall|i: int, j: int|
        0 <= i < woken(t, p).len() && 0 <= j < woken(signal(t, p), q).len()
            implies #[trigger] woken(t, p)[i].waiter
                != #[trigger] woken(signal(t, p), q)[j].waiter
    by {
        let w1 = woken(t, p)[i];
        let w2 = woken(signal(t, p), q)[j];
        assert(woken(t, p).contains(w1));
        assert(woken(signal(t, p), q).contains(w2));
        filter_contains_imp_contains(t.waits, reached(p), w1);
        assert(t.waits.contains(w1));
        filter_contains_imp_contains(signal(t, p).waits, reached(q), w2);
        assert(signal(t, p).waits.contains(w2));
        assert(signal(t, p).waits == t.waits.filter(beyond(p)));
        filter_contains_imp_contains(t.waits, beyond(p), w2);
        assert(t.waits.contains(w2));
        assert(w1.point <= p);
        assert(w2.point > p);
        let i1 = t.waits.lemma_contains_to_index(w1);
        let i2 = t.waits.lemma_contains_to_index(w2);
        assert(t.waits[i1] == w1);
        assert(t.waits[i2] == w2);
        if w1.waiter == w2.waiter {
            assert(t.waits[i1].waiter == t.waits[i2].waiter);
            no_dup_waiters_index_eq(t.waits, i1, i2);
            assert(i1 == i2);
            assert(w1 == w2);
            assert(w1.point == w2.point);
            assert(false);
        }
    }
}

// ── Eventfd registrations: the out-fence raise ─────────────────────────────

/// One pending SYNCOBJ_EVENTFD registration (syncobj.rs:348-362). `id` is
/// the registration identity (a registration is claimed and fired at most
/// once); `point` is the timeline point; `efd` names the eventfd object.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct EventFdReg {
    pub id: int,
    pub point: int,
    pub efd: int,
}

/// Register one eventfd for a point (syncobj.rs:318-346). The kernel pushes
/// the registration and immediately re-runs `fire_eventfds`; see
/// `register_then_fire_raises_if_signaled`.
pub open spec fn register(regs: Seq<EventFdReg>, r: EventFdReg) -> Seq<EventFdReg> {
    regs.push(r)
}

pub open spec fn reg_ready(s: int) -> spec_fn(EventFdReg) -> bool {
    |r: EventFdReg| r.point <= s
}

pub open spec fn reg_pending(s: int) -> spec_fn(EventFdReg) -> bool {
    |r: EventFdReg| r.point > s
}

/// Registrations surviving one `fire_eventfds` pass at watermark
/// `t.signaled` (claimed, re-tested, requeued because not yet reached).
pub open spec fn fire_kept(t: Timeline, regs: Seq<EventFdReg>) -> Seq<EventFdReg> {
    regs.filter(reg_pending(t.signaled))
}

/// Registrations fired by one pass: reached points, claimed out of the
/// table. Each fires its eventfd exactly once.
pub open spec fn fire_raised(t: Timeline, regs: Seq<EventFdReg>) -> Seq<EventFdReg> {
    regs.filter(reg_ready(t.signaled))
}

/// Registration ids are unique in the table.
pub open spec fn no_dup_reg_ids(regs: Seq<EventFdReg>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < regs.len() ==> #[trigger] regs[i].id != #[trigger] regs[j].id
}

/// Under `no_dup_reg_ids`, two positions holding the same id coincide.
pub proof fn no_dup_reg_ids_index_eq(regs: Seq<EventFdReg>, i: int, j: int)
    requires
        no_dup_reg_ids(regs),
        0 <= i < regs.len(),
        0 <= j < regs.len(),
        regs[i].id == regs[j].id,
    ensures
        i == j,
{
    if i < j {
        assert(regs[i].id != regs[j].id);
    } else if j < i {
        assert(regs[j].id != regs[i].id);
    }
}

/// INVARIANT 5a (never raise for unsignaled work): a raised registration's
/// point was at or below the watermark.
pub proof fn fire_raised_implies_signaled(t: Timeline, regs: Seq<EventFdReg>, r: EventFdReg)
    ensures
        fire_raised(t, regs).contains(r) ==> r.point <= t.signaled,
{
    broadcast use group_filter_ensures;
    if fire_raised(t, regs).contains(r) {
        assert(reg_ready(t.signaled)(r));
        assert(r.point <= t.signaled);
    }
}

/// INVARIANT 5b (requeued registrations are not ready): what stays in the
/// table still waits above the watermark.
pub proof fn fire_kept_not_signaled(t: Timeline, regs: Seq<EventFdReg>, r: EventFdReg)
    ensures
        fire_kept(t, regs).contains(r) ==> r.point > t.signaled,
{
    broadcast use group_filter_ensures;
    if fire_kept(t, regs).contains(r) {
        assert(reg_pending(t.signaled)(r));
        assert(r.point > t.signaled);
    }
}

/// INVARIANT 5c (no missed raise): every registered registration whose
/// point is reached is fired by the pass.
pub proof fn fire_raises_every_ready(t: Timeline, regs: Seq<EventFdReg>, r: EventFdReg)
    requires
        regs.contains(r),
        r.point <= t.signaled,
    ensures
        fire_raised(t, regs).contains(r),
{
    broadcast use group_filter_ensures;
    assert(reg_ready(t.signaled)(r));
}

/// INVARIANT 6 (at most once per registration): ids raised by one pass are
/// never raised by a later pass over the surviving table.
pub proof fn fire_never_raises_same_id_twice(t: Timeline, later: Timeline, regs: Seq<EventFdReg>)
    requires
        no_dup_reg_ids(regs),
        later.signaled >= t.signaled,
    ensures
        forall|i: int, j: int|
            0 <= i < fire_raised(t, regs).len()
                && 0 <= j < fire_raised(later, fire_kept(t, regs)).len()
                ==> #[trigger] fire_raised(t, regs)[i].id
                    != #[trigger] fire_raised(later, fire_kept(t, regs))[j].id,
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    assert forall|i: int, j: int|
        0 <= i < fire_raised(t, regs).len()
            && 0 <= j < fire_raised(later, fire_kept(t, regs)).len()
            implies #[trigger] fire_raised(t, regs)[i].id
                != #[trigger] fire_raised(later, fire_kept(t, regs))[j].id
    by {
        let r1 = fire_raised(t, regs)[i];
        let r2 = fire_raised(later, fire_kept(t, regs))[j];
        assert(fire_raised(t, regs).contains(r1));
        assert(fire_raised(later, fire_kept(t, regs)).contains(r2));
        filter_contains_imp_contains(regs, reg_ready(t.signaled), r1);
        assert(regs.contains(r1));
        filter_contains_imp_contains(fire_kept(t, regs), reg_ready(later.signaled), r2);
        assert(fire_kept(t, regs).contains(r2));
        filter_contains_imp_contains(regs, reg_pending(t.signaled), r2);
        assert(regs.contains(r2));
        assert(r1.point <= t.signaled);
        assert(r2.point > t.signaled);
        let i1 = regs.lemma_contains_to_index(r1);
        let i2 = regs.lemma_contains_to_index(r2);
        assert(regs[i1] == r1);
        assert(regs[i2] == r2);
        if r1.id == r2.id {
            assert(regs[i1].id == regs[i2].id);
            no_dup_reg_ids_index_eq(regs, i1, i2);
            assert(i1 == i2);
            assert(r1 == r2);
            assert(r1.point == r2.point);
            assert(false);
        }
    }
}

/// INVARIANT 7 (registration re-check): registering a point that is already
/// reached fires immediately -- the kernel's post-push `fire_eventfds`
/// closes the signal-between-check-and-push race (syncobj.rs:342-344).
pub proof fn register_then_fire_raises_if_signaled(
    t: Timeline,
    regs: Seq<EventFdReg>,
    r: EventFdReg,
)
    requires
        r.point <= t.signaled,
    ensures
        fire_raised(t, register(regs, r)).contains(r),
{
    broadcast use group_seq_properties;
    fire_raises_every_ready(t, register(regs, r), r);
}

/// INVARIANT 8 (one signal serves both consumers): a signal at `p` wakes
/// every wait parked for a point <= p and raises every eventfd registered
/// for a point <= p.
pub proof fn signal_reaches_point(
    t: Timeline,
    p: int,
    waiter: int,
    regs: Seq<EventFdReg>,
    r: EventFdReg,
)
    requires
        !ready(t, p),
        regs.contains(r),
        r.point <= p,
    ensures
        woken(park(t, p, waiter), p).contains(Wait { point: p, waiter }),
        fire_raised(signal(t, p), regs).contains(r),
{
    broadcast use group_filter_ensures;
    broadcast use group_seq_properties;
    assert(park(t, p, waiter).waits == t.waits.push(Wait { point: p, waiter }));
    assert(park(t, p, waiter).waits.contains(Wait { point: p, waiter }));
    assert(reached(p)(Wait { point: p, waiter }));
    assert(woken(park(t, p, waiter), p).contains(Wait { point: p, waiter }));
    signal_watermark_monotone(t, p);
    fire_raises_every_ready(signal(t, p), regs, r);
}

// ── Binary objects: the point-0/1 degenerate case ──────────────────────────

/// A binary syncobj: one fence, two states (syncobj.rs:48-65 -- the binary
/// `fence`; `signaled_point` stays 0 and `timeline` stays false).
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Binary {
    pub signaled: bool,
}

/// The binary state as a point value: 0 = unsignaled, 1 = signaled. This is
/// the whole state space -- binary objects are the point-0/1 degenerate
/// timeline.
pub open spec fn binary_point(b: Binary) -> int {
    if b.signaled {
        1
    } else {
        0
    }
}

/// Binary SIGNAL (`SyncObj::signal_collect`, syncobj.rs:102-111): the single
/// fence becomes signaled (there is no point to move past it).
pub open spec fn binary_signal(b: Binary) -> Binary {
    Binary { signaled: true }
}

/// A binary wait. The kernel normalizes every binary wait to point 0
/// (`points = vec![0; n]` for SYNCOBJ_WAIT, mod.rs:6084; `register_eventfd`
/// rewrites a non-timeline object's point to 0, syncobj.rs:330-333), and
/// point 0 is the one binary fence.
pub open spec fn binary_wait(b: Binary, point: int) -> bool {
    point == 0 && b.signaled
}

/// Binary state is exactly {0, 1}.
pub proof fn binary_point_is_0_or_1(b: Binary)
    ensures
        0 <= binary_point(b) <= 1,
{
    if b.signaled {
        assert(binary_point(b) == 1);
    } else {
        assert(binary_point(b) == 0);
    }
}

/// Binary signal is monotone and reaches 1.
pub proof fn binary_signal_monotone(b: Binary)
    ensures
        binary_point(b) <= binary_point(binary_signal(b)),
        binary_point(binary_signal(b)) == 1,
{
}

/// Only point 0 names the binary fence; any other point is not a binary wait.
pub proof fn binary_wait_only_point_zero(b: Binary, point: int)
    requires
        point != 0,
    ensures
        !binary_wait(b, point),
{
}

/// A binary wait at point 0 succeeds iff the binary object is signaled --
/// equivalently iff its state value reached 1.
pub proof fn binary_wait_iff_signaled(b: Binary)
    ensures
        binary_wait(b, 0) == b.signaled,
        binary_wait(b, 0) <==> binary_point(b) >= 1,
{
    if b.signaled {
        assert(binary_point(b) == 1);
        assert(binary_wait(b, 0));
    } else {
        assert(binary_point(b) == 0);
        assert(!binary_wait(b, 0));
    }
}

/// A successful binary wait stays successful after a signal.
pub proof fn binary_wait_monotone(b: Binary, point: int)
    requires
        binary_wait(b, point),
    ensures
        binary_wait(binary_signal(b), point),
{
    assert(point == 0);
    assert(binary_signal(b).signaled);
}

/// A binary signal makes the point-0 wait succeed.
pub proof fn binary_signal_makes_wait_succeed(b: Binary)
    ensures
        binary_wait(binary_signal(b), 0),
{
    assert(binary_signal(b).signaled);
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
