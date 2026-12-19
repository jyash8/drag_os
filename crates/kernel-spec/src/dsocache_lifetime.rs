//! DSO page-cache frame lifetime and flush-before-free ordering -- the
//! invariant class behind the intermittent browser-loader failures
//! (artifacts/ffsym/DSOCACHE-RCA.md, LOADER-RCA.md H1/H2,
//! artifacts/coherence-audit/REPORT.md F2/F4/F11).
//!
//! Standalone abstract model (AGENTS.md §13: not compiled or linked against
//! the kernel) of `memory/dsocache.rs`, `memory/space.rs` (FILE_CACHE puts,
//! flush-then-free) and the shootdown round protocol (`smp.rs`,
//! `interrupts.rs`). Frames are abstract `int`s; `stale[c]`: frames CPU `c`
//! may still translate although the PTE is gone (the TLB outliving the page
//! table is why the put is deferred). `freed` is monotone: a freed frame is
//! never reused in-model, so a stale translation aimed at one is permanent
//! corruption. Not modelled: page contents, file I/O, scheduling, seqlock
//! atomicity, PCID arithmetic, `active_mm_cr3` (F11 = `really == false`).

use vstd::prelude::*;

verus! {

// ── State ───────────────────────────────────────────────────────────────

/// One shootdown round: payload snapshot `SdRound` (smp.rs:3709-3717) +
/// round-tagged sticky ack bits (smp.rs:3735-3738).
pub struct Round {
    /// Frames whose translations this round invalidates.
    pub rng: Set<int>,
    /// Target CPUs (`active_cpus & !initiator`, smp.rs:4122).
    pub targets: Set<int>,
    /// Targets that took this round's IPI.
    pub acks: Set<int>,
}

pub struct State {
    /// DSO cache: `(inode_id, page_offset)` key -> frame (dsocache.rs:38-39).
    pub cache: Map<int, int>,
    /// PageMeta refcount per frame (memory/frame.rs).
    pub refs: Map<int, int>,
    /// Per-CPU frames with a possible translation whose PTE ref is held by
    /// `deferred`.
    pub stale: Map<int, Set<int>>,
    /// Frames whose FILE_CACHE PTE put is queued until a covering shootdown
    /// (DEFERRED_CACHE_PUTS, space.rs:574-583).
    pub deferred: Set<int>,
    /// Id of the published round (TLB_SD_SEQ >> 1, smp.rs:3724-3741); one
    /// round is live at a time (TLB_SHOOTDOWN_LOCK, smp.rs:3654).
    pub cur: int,
    /// Round records, finished ones included.
    pub rounds: Map<int, Round>,
    /// CPUs owing a full-context flush after TIMEOUT-PROCEED (TLB_SD_DIRTY,
    /// smp.rs:570-571).
    pub dirty: Set<int>,
    /// `flushed[c].contains(r)`: CPU `c` really invalidated `rng[r]`.
    pub flushed: Map<int, Set<int>>,
    /// Frames returned to the allocator (monotone in-model).
    pub freed: Set<int>,
}

// ── Derived predicates ─────────────────────────────────────────────────

pub open spec fn completed(s: State, r: int) -> bool {
    s.rounds.dom().contains(r) && s.rounds[r].acks == s.rounds[r].targets
}

/// Some CPU may hold a translation of `f`.
pub open spec fn stale_named(s: State, f: int) -> bool {
    exists|c: int| #[trigger] s.stale[c].contains(f)
}

/// NOFLUSH-eligible for the current round: the round's flush landed on this
/// CPU and no owed flush remains (interrupts.rs:514-517; smp.rs:1132-1134).
pub open spec fn clean(s: State, c: int) -> bool {
    s.flushed.dom().contains(c) && s.flushed[c].contains(s.cur) && !s.dirty.contains(c)
}

// ── Invariants ─────────────────────────────────────────────────────────

/// I1 + the accounting I2's guard relies on: every possible translation keeps
/// a held put and enough refs that the eviction threshold (refcount 1) is
/// unreachable, and it is never freed. F4's deferral establishes it (an
/// immediate PTE put leaves the stale frame at the residency ref).
pub open spec fn stale_safe(s: State) -> bool {
    forall|c: int, f: int| #[trigger] s.stale[c].contains(f) ==> s.deferred.contains(f)
        && s.refs.dom().contains(f) && s.refs[f] >= 2 && !s.freed.contains(f)
}

/// I4: a queued put holds its reference; entries are never dropped on an
/// incomplete flush (H4 leak policy, space.rs:4411-4423).
pub open spec fn deferred_holds(s: State) -> bool {
    forall|f: int| #[trigger] s.deferred.contains(f)
        ==> s.refs.dom().contains(f) && s.refs[f] >= 1 && !s.freed.contains(f)
}

/// I3: an ack is recorded only for a round the CPU really flushed. The round
/// tag (smp.rs:3735-3738, interrupts.rs:533-554) and owed-flush guard
/// (interrupts.rs:514) establish it; pre-fix, a late IPI acked an older round
/// after flushing a newer range (F2) or only the kernel context (F11).
pub open spec fn acked_flushed(s: State) -> bool {
    forall|r: int, c: int| s.rounds.dom().contains(r) && #[trigger] s.rounds[r].acks.contains(c)
        ==> s.flushed.dom().contains(c) && s.flushed[c].contains(r)
}

pub open spec fn inv(s: State) -> bool {
    &&& stale_safe(s)
    &&& deferred_holds(s)
    &&& acked_flushed(s)
}

// ── Operations ────────────────────────────────────────────────────────

/// Cache hit: `lookup_and_retain` (dsocache.rs:95-110) takes the caller's
/// reference under the cache lock.
pub open spec fn cache_retain(s: State, k: int) -> State {
    if s.cache.dom().contains(k) {
        State { cache: s.cache, refs: s.refs.insert(s.cache[k], s.refs[s.cache[k]] + 1), stale: s.stale, deferred: s.deferred, cur: s.cur, rounds: s.rounds, dirty: s.dirty, flushed: s.flushed, freed: s.freed }
    } else { s }
}

/// F4 fix: clear the PTE but keep its reference (and record the possible
/// translation) until the covering shootdown drains the put
/// (`defer_cache_put`, space.rs:579-583; unmap arm space.rs:4356-4370).
pub open spec fn pte_clear_defer(s: State, c: int, f: int) -> State {
    if s.refs.dom().contains(f) && s.refs[f] >= 2 && !s.deferred.contains(f)
        && !s.freed.contains(f) {
        State { cache: s.cache, refs: s.refs, stale: s.stale.insert(c, s.stale[c].insert(f)), deferred: s.deferred.insert(f), cur: s.cur, rounds: s.rounds, dirty: s.dirty, flushed: s.flushed, freed: s.freed }
    } else { s }
}

/// The shootdown IPI handler (interrupts.rs:465-560): flush the range of the
/// payload it read (`rng[cur]`), record the ack against `r_ack` (the round tag
/// it read). `really` = the flush invalidated this mm's tagged context; false
/// is the F11 window and the pre-fix masked CR3 reload.
pub open spec fn handler(s: State, c: int, r_ack: int, really: bool) -> State {
    if s.rounds.dom().contains(r_ack) && s.rounds.dom().contains(s.cur) {
        State { cache: s.cache, refs: s.refs, deferred: s.deferred, cur: s.cur, dirty: s.dirty, freed: s.freed,
            stale: if really { s.stale.insert(c, s.stale[c].difference(s.rounds[s.cur].rng)) } else { s.stale },
            rounds: s.rounds.insert(r_ack, Round { rng: s.rounds[r_ack].rng, targets: s.rounds[r_ack].targets, acks: s.rounds[r_ack].acks.insert(c) }),
            flushed: if really { s.flushed.insert(c, s.flushed[c].insert(s.cur)) } else { s.flushed } }
    } else { s }
}

/// Publish the next round (`sd_publish`, smp.rs:3724-3741): new range and
/// target set; the ack word is reset to the new round's tag.
pub open spec fn round_start(s: State, rng: Set<int>, targets: Set<int>) -> State {
    State { cache: s.cache, refs: s.refs, stale: s.stale, deferred: s.deferred, cur: s.cur + 1, dirty: s.dirty, flushed: s.flushed, freed: s.freed,
        rounds: s.rounds.insert(s.cur + 1, Round { rng, targets, acks: Set::empty() }) }
}

/// TIMEOUT-PROCEED (smp.rs:4037-4063): every unacked target gets an owed-flush
/// bit; the round is abandoned (its deferred puts stay queued).
pub open spec fn timeout(s: State) -> State {
    if s.rounds.dom().contains(s.cur) {
        State { cache: s.cache, refs: s.refs, stale: s.stale, deferred: s.deferred, cur: s.cur, rounds: s.rounds, flushed: s.flushed, freed: s.freed,
            dirty: s.dirty.union(s.rounds[s.cur].targets.difference(s.rounds[s.cur].acks)) }
    } else { s }
}

/// A flushing CR3 load for this mm on `c` (`switch_mm_locked` non-NOFLUSH
/// branch, smp.rs:1136-1141): the PCID's entries are gone, the owed-flush bit
/// clears with it, the slot becomes current.
pub open spec fn switch_full_flush(s: State, c: int) -> State {
    State { cache: s.cache, refs: s.refs, deferred: s.deferred, cur: s.cur, rounds: s.rounds, freed: s.freed,
        stale: s.stale.insert(c, Set::empty()), dirty: s.dirty.remove(c),
        flushed: s.flushed.insert(c, s.flushed[c].insert(s.cur)) }
}

/// The post-shootdown drain (`drain_deferred_cache_puts`, space.rs:599-605):
/// drop one queued put. Kernel-faithful -- it trusts the covering flush and
/// does not consult the stale set, so `drain_preserves` requires coverage.
pub open spec fn drain_put(s: State, f: int) -> State {
    if s.deferred.contains(f) && s.refs[f] >= 1 {
        State { cache: s.cache, refs: s.refs.insert(f, s.refs[f] - 1), stale: s.stale, deferred: s.deferred.remove(f), cur: s.cur, rounds: s.rounds, dirty: s.dirty, flushed: s.flushed, freed: s.freed }
    } else { s }
}

/// Eviction selection + removal (`evict_lru`, dsocache.rs:289-356): a victim
/// is at the residency-only refcount and carries no queued put.
pub open spec fn evict_lru(s: State, k: int) -> State {
    if s.cache.dom().contains(k) && s.refs[s.cache[k]] == 1 && !s.deferred.contains(s.cache[k]) {
        State { cache: s.cache.remove(k), refs: s.refs.insert(s.cache[k], 0), stale: s.stale, deferred: s.deferred, cur: s.cur, rounds: s.rounds, dirty: s.dirty, flushed: s.flushed, freed: s.freed }
    } else { s }
}

/// Hand a refcount-0 frame to the buddy allocator (`free_frame_batch` /
/// `dealloc_pages`, space.rs:4390-4398).
pub open spec fn frame_free(s: State, f: int) -> State {
    if s.refs[f] == 0 {
        State { cache: s.cache, refs: s.refs, stale: s.stale, deferred: s.deferred, cur: s.cur, rounds: s.rounds, dirty: s.dirty, flushed: s.flushed, freed: s.freed.insert(f) }
    } else { s }
}

/// PRE-FIX shape (witness only, DSOCACHE-RCA F4 before the deferral): the PTE
/// put runs immediately, before any shootdown, while the translation may
/// still be live in a remote TLB.
pub open spec fn pte_clear_put_immediate(s: State, c: int, f: int) -> State {
    if s.refs[f] >= 1 {
        State { cache: s.cache, refs: s.refs.insert(f, s.refs[f] - 1), stale: s.stale.insert(c, s.stale[c].insert(f)), deferred: s.deferred, cur: s.cur, rounds: s.rounds, dirty: s.dirty, flushed: s.flushed, freed: s.freed }
    } else { s }
}

// ── Preservation ──────────────────────────────────────────────────────

/// `cache_retain` only adds one ref, and every invariant that reads `refs`
/// is monotone in it.
proof fn retain_preserves(s: State, k: int)
    requires inv(s)
    ensures inv(cache_retain(s, k))
{
    if s.cache.dom().contains(k) {
        let s2 = cache_retain(s, k);
        let f = s.cache[k];
        assert(s2.refs == s.refs.insert(f, s.refs[f] + 1));
        assert(s2.rounds == s.rounds && s2.flushed == s.flushed);
        assert forall|c: int, f2: int| #[trigger] s2.stale[c].contains(f2) implies
            s2.deferred.contains(f2) && s2.refs.dom().contains(f2) && s2.refs[f2] >= 2
                && !s2.freed.contains(f2) by {
            assert(s.stale[c].contains(f2));
            if f2 == f { assert(s2.refs[f2] == s.refs[f2] + 1); }
            else { assert(s2.refs[f2] == s.refs[f2]); }
        }
        assert forall|f2: int| #[trigger] s2.deferred.contains(f2) implies s2.refs.dom().contains(f2)
            && s2.refs[f2] >= 1 && !s2.freed.contains(f2) by {
            assert(s.deferred.contains(f2));
            if f2 == f { assert(s2.refs[f2] == s.refs[f2] + 1); }
            else { assert(s2.refs[f2] == s.refs[f2]); }
        }
    } else {
        assert(cache_retain(s, k) == s);
    }
}

/// The F4 fix: the deferred put keeps the stale frame at refs >= 2.
proof fn defer_preserves(s: State, c: int, f: int)
    requires inv(s)
    ensures inv(pte_clear_defer(s, c, f))
{
    if s.refs.dom().contains(f) && s.refs[f] >= 2 && !s.deferred.contains(f)
        && !s.freed.contains(f) {
        let s2 = pte_clear_defer(s, c, f);
        assert(s2.stale == s.stale.insert(c, s.stale[c].insert(f)));
        assert(s2.deferred == s.deferred.insert(f));
        assert(s2.rounds == s.rounds && s2.flushed == s.flushed);
        assert forall|c2: int, f2: int| #[trigger] s2.stale[c2].contains(f2) implies
            s2.deferred.contains(f2) && s2.refs.dom().contains(f2) && s2.refs[f2] >= 2
                && !s2.freed.contains(f2) by {
            if c2 == c && f2 == f {
                assert(s2.deferred.contains(f2));
                assert(s.refs.dom().contains(f2));
            } else { assert(s.stale[c2].contains(f2)); }
        }
        assert forall|f2: int| #[trigger] s2.deferred.contains(f2) implies s2.refs.dom().contains(f2)
            && s2.refs[f2] >= 1 && !s2.freed.contains(f2) by {
            if f2 == f { assert(s.refs.dom().contains(f2)); }
            else { assert(s.deferred.contains(f2)); }
        }
    } else {
        assert(pte_clear_defer(s, c, f) == s);
    }
}

/// The fixed handler: acking exactly the round it flushed keeps I3.
proof fn handler_preserves(s: State, c: int)
    requires inv(s)
    ensures inv(handler(s, c, s.cur, true))
{
    if s.rounds.dom().contains(s.cur) {
        let s2 = handler(s, c, s.cur, true);
        let r = s.cur;
        assert(s2.refs == s.refs && s2.deferred == s.deferred && s2.freed == s.freed);
        assert(s2.stale == s.stale.insert(c, s.stale[c].difference(s.rounds[r].rng)));
        assert(s2.rounds == s.rounds.insert(r, Round { rng: s.rounds[r].rng,
            targets: s.rounds[r].targets, acks: s.rounds[r].acks.insert(c) }));
        assert(s2.flushed == s.flushed.insert(c, s.flushed[c].insert(r)));
        assert forall|c2: int, f: int| #[trigger] s2.stale[c2].contains(f) implies
            s2.deferred.contains(f) && s2.refs.dom().contains(f) && s2.refs[f] >= 2
                && !s2.freed.contains(f) by {
            if c2 == c { assert(s.stale[c].contains(f)); }
            else { assert(s.stale[c2].contains(f)); }
        }
        assert forall|r2: int, c2: int| s2.rounds.dom().contains(r2)
            && #[trigger] s2.rounds[r2].acks.contains(c2)
            implies s2.flushed.dom().contains(c2) && s2.flushed[c2].contains(r2) by {
            if r2 == r && c2 == c {
                assert(s2.flushed[c2].contains(r2));
            } else {
                assert(s.rounds[r2].acks.contains(c2));
                assert(s.flushed[c2].contains(r2));
                if c2 == c { assert(s2.flushed[c2].contains(r2)); }
                else { assert(s2.flushed[c2] == s.flushed[c2]); }
            }
        }
    } else {
        assert(handler(s, c, s.cur, true) == s);
    }
}

proof fn switch_preserves(s: State, c: int)
    requires inv(s)
    ensures inv(switch_full_flush(s, c))
{
    let s2 = switch_full_flush(s, c);
    assert(s2.refs == s.refs && s2.deferred == s.deferred && s2.freed == s.freed);
    assert(s2.stale == s.stale.insert(c, Set::empty()));
    assert(s2.rounds == s.rounds);
    assert forall|c2: int, f: int| #[trigger] s2.stale[c2].contains(f) implies s2.deferred.contains(f)
        && s2.refs.dom().contains(f) && s2.refs[f] >= 2 && !s2.freed.contains(f) by {
        if c2 == c { assert(!Set::empty().contains(f)); }
        else { assert(s.stale[c2].contains(f)); }
    }
    assert forall|r2: int, c2: int| s2.rounds.dom().contains(r2) && #[trigger] s2.rounds[r2].acks.contains(c2)
        implies s2.flushed.dom().contains(c2) && s2.flushed[c2].contains(r2) by {
        assert(s.flushed[c2].contains(r2));
        if c2 == c { assert(s2.flushed[c2] == s.flushed[c2].insert(s.cur)); }
        else { assert(s2.flushed[c2] == s.flushed[c2]); }
    }
}

/// The drain is safe only when the covering flush removed every possible
/// translation of the frame: the kernel's trust in the shootdown, made an
/// explicit premise (equivalently `!stale_named(s, f)`).
proof fn drain_preserves(s: State, f: int)
    requires inv(s), s.refs[f] >= 2, forall|c: int| !s.stale[c].contains(f)
    ensures inv(drain_put(s, f))
{
    if s.deferred.contains(f) && s.refs[f] >= 1 {
        let s2 = drain_put(s, f);
        assert(s2.refs == s.refs.insert(f, s.refs[f] - 1));
        assert(s2.deferred == s.deferred.remove(f));
        assert(s2.rounds == s.rounds && s2.flushed == s.flushed);
        assert forall|c: int, f2: int| #[trigger] s2.stale[c].contains(f2) implies
            s2.deferred.contains(f2) && s2.refs.dom().contains(f2) && s2.refs[f2] >= 2
                && !s2.freed.contains(f2) by {
            assert(s.stale[c].contains(f2));
            assert(s.refs[f2] >= 2);
            assert(f2 != f);
            assert(s2.refs[f2] == s.refs[f2]);
            assert(s2.deferred.contains(f2));
        }
        assert forall|f2: int| #[trigger] s2.deferred.contains(f2) implies s2.refs.dom().contains(f2)
            && s2.refs[f2] >= 1 && !s2.freed.contains(f2) by {
            assert(s.deferred.contains(f2));
            assert(f2 != f);
        }
    } else {
        assert(drain_put(s, f) == s);
    }
}

/// I2: eviction's `refs == 1` guard excludes every possibly-translated frame
/// (whose refs are >= 2).
proof fn evict_victim_not_stale(s: State, k: int)
    requires inv(s), s.cache.dom().contains(k), s.refs[s.cache[k]] == 1
    ensures !stale_named(s, s.cache[k]),
        forall|c: int| #[trigger] s.stale[c].contains(s.cache[k]) ==> false
{
    assert forall|c: int| #[trigger] s.stale[c].contains(s.cache[k]) implies false by {
        if s.stale[c].contains(s.cache[k]) { assert(s.refs[s.cache[k]] >= 2); }
    }
}

proof fn evict_preserves(s: State, k: int)
    requires inv(s)
    ensures inv(evict_lru(s, k))
{
    if s.cache.dom().contains(k) && s.refs[s.cache[k]] == 1 && !s.deferred.contains(s.cache[k]) {
        let s2 = evict_lru(s, k);
        let f = s.cache[k];
        evict_victim_not_stale(s, k);
        assert(s2.refs == s.refs.insert(f, 0));
        assert(s2.deferred == s.deferred && s2.freed == s.freed && s2.rounds == s.rounds
            && s2.flushed == s.flushed);
        assert forall|c: int, f2: int| #[trigger] s2.stale[c].contains(f2) implies
            s2.deferred.contains(f2) && s2.refs.dom().contains(f2) && s2.refs[f2] >= 2
                && !s2.freed.contains(f2) by {
            assert(s.stale[c].contains(f2));
            assert(f2 != f);
            assert(s2.refs[f2] == s.refs[f2]);
        }
        assert forall|f2: int| #[trigger] s2.deferred.contains(f2) implies s2.refs.dom().contains(f2)
            && s2.refs[f2] >= 1 && !s2.freed.contains(f2) by {
            assert(s.deferred.contains(f2));
            assert(f2 != f);
            assert(s2.refs[f2] == s.refs[f2]);
        }
    } else {
        assert(evict_lru(s, k) == s);
    }
}

proof fn free_preserves(s: State, f: int)
    requires inv(s)
    ensures inv(frame_free(s, f))
{
    if s.refs[f] == 0 {
        let s2 = frame_free(s, f);
        assert(s2.freed == s.freed.insert(f));
        assert(s2.rounds == s.rounds && s2.flushed == s.flushed);
        assert forall|c: int, f2: int| #[trigger] s2.stale[c].contains(f2) implies
            s2.deferred.contains(f2) && s2.refs.dom().contains(f2) && s2.refs[f2] >= 2
                && !s2.freed.contains(f2) by {
            assert(s.stale[c].contains(f2));
            assert(s.refs[f2] >= 2);
            assert(f2 != f);
        }
        assert forall|f2: int| #[trigger] s2.deferred.contains(f2) implies s2.refs.dom().contains(f2)
            && s2.refs[f2] >= 1 && !s2.freed.contains(f2) by {
            assert(s.deferred.contains(f2));
            assert(s.refs[f2] >= 1);
            assert(f2 != f);
        }
    } else {
        assert(frame_free(s, f) == s);
    }
}

/// TIMEOUT-PROCEED marks every unacked target dirty (smp.rs:4045-4049).
proof fn timeout_marks_unacked(s: State, c: int)
    requires s.rounds.dom().contains(s.cur), s.rounds[s.cur].targets.contains(c),
        !s.rounds[s.cur].acks.contains(c)
    ensures timeout(s).dirty.contains(c)
{}

/// A dirty CPU is never NOFLUSH-eligible: the owed flush must be paid first.
proof fn dirty_blocks_clean(s: State, c: int)
    requires s.dirty.contains(c)
    ensures !clean(s, c)
{}

/// I4: after a TIMEOUT-PROCEED, an unacked target's possible translation keeps
/// its held put and >= 2 refs -- eviction and free cannot take the frame, and
/// the CPU cannot take a NOFLUSH switch, until a covering flush
/// (`switch_full_flush`) empties it.
proof fn timeout_unacked_unfreeable(s: State, c: int, f: int)
    requires inv(s), s.rounds.dom().contains(s.cur), s.rounds[s.cur].targets.contains(c),
        !s.rounds[s.cur].acks.contains(c), s.stale[c].contains(f)
    ensures timeout(s).dirty.contains(c), timeout(s).stale[c].contains(f),
        timeout(s).deferred.contains(f), timeout(s).refs[f] >= 2, !timeout(s).freed.contains(f)
{
    timeout_marks_unacked(s, c);
    assert(timeout(s).stale == s.stale && timeout(s).deferred == s.deferred
        && timeout(s).refs == s.refs && timeout(s).freed == s.freed);
}

// ── Witness traces: the pre-fix designs violate the invariants ───────

/// Frame 7 resident under key 0 with one PTE mapping on CPU 1 (residency ref
/// + PTE ref). `stale`/`flushed` carry CPU 1 explicitly so no proof reads an
/// absent map key.
pub open spec fn mapped_state() -> State {
    State {
        cache: Map::empty().insert(0, 7), refs: Map::empty().insert(7, 2),
        stale: Map::empty().insert(1, Set::empty()), deferred: Set::empty(),
        cur: 0, rounds: Map::empty(), dirty: Set::empty(),
        flushed: Map::empty().insert(1, Set::empty()), freed: Set::empty(),
    }
}

/// F4 (pre-deferral): the put runs immediately, so eviction's refcount test
/// no longer implies "no possible translation" and the frame is freed while
/// CPU 1 may still translate it.
pub open spec fn f4_trace() -> State {
    let s1 = pte_clear_put_immediate(mapped_state(), 1, 7);
    let s2 = evict_lru(s1, 0);
    frame_free(s2, 7)
}

/// A stale frame that was freed refutes I1.
proof fn stale_freed_breaks(s: State, c: int, f: int)
    requires s.stale[c].contains(f), s.freed.contains(f)
    ensures !stale_safe(s)
{}

proof fn f4_witness()
    ensures !stale_safe(f4_trace())
{
    let s = f4_trace();
    assert(s.stale[1].contains(7));
    assert(s.freed.contains(7));
    stale_freed_breaks(s, 1, 7);
}

/// A concrete ack that no flush backs refutes I3.
proof fn false_ack_breaks(s: State, r: int, c: int)
    requires s.rounds.dom().contains(r), s.rounds[r].acks.contains(c), !s.flushed[c].contains(r)
    ensures !acked_flushed(s)
{}

/// F2 (pre-round-tag): round 1 times out; round 2 starts; the late IPI for
/// round 1 runs, flushes round 2's range and records its ack against round 1,
/// which now reads completed although its range was never flushed.
pub open spec fn f2_trace() -> State {
    let s1 = pte_clear_defer(mapped_state(), 1, 7);
    let s2 = round_start(s1, Set::empty().insert(7), Set::empty().insert(1));
    let s3 = timeout(s2);
    let s4 = round_start(s3, Set::empty().insert(9), Set::empty().insert(1));
    handler(s4, 1, 1, true)
}

proof fn f2_witness()
    ensures !acked_flushed(f2_trace())
{
    let s = f2_trace();
    assert(s.rounds.dom().contains(1));
    assert(s.rounds[1].acks.contains(1));
    assert(!s.flushed[1].contains(1));
    false_ack_breaks(s, 1, 1);
}

/// F11: the handler flush misses this mm's tagged context (`really = false`:
/// it reloaded the kernel PCID) yet records the ack.
pub open spec fn f11_trace() -> State {
    let s1 = round_start(pte_clear_defer(mapped_state(), 1, 7),
        Set::empty().insert(7), Set::empty().insert(1));
    handler(s1, 1, 1, false)
}

proof fn f11_witness()
    ensures !acked_flushed(f11_trace())
{
    let s = f11_trace();
    assert(s.rounds.dom().contains(1));
    assert(s.rounds[1].acks.contains(1));
    assert(!s.flushed[1].contains(1));
    false_ack_breaks(s, 1, 1);
}

} // verus!
fn main() {}
