//! Intermediate page-table reclaim on `unmap_user_range` / device `munmap`.
//! Standalone abstract model (AGENTS.md §13) of `table_entry_reclaimable`,
//! `table_reclaimable`, `as_sole_owner`, `put_table_frame`,
//! `reclaim_empty_tables`, and `reclaim_empty_tables_range`
//! (`crates/kernel/src/memory/space.rs:5192-5340`, call at `:5523`,
//! device call at `crates/kernel/src/syscalls/mem.rs:697`).
//!
//! A table (PT / PD / PDPT) is detached only when every entry is non-present
//! AND address-free (`!is_present() && address() == 0`), and the address
//! space is sole-owned (`AS_SHARES` absent or `shares <= 1`). The detached
//! table frame receives exactly one `cow_put_page`: if refcount drops to 0 it
//! enters the caller's post-shootdown `to_free` batch; otherwise it is
//! recorded in `held` and leaked (never pushed twice).
//!
//! Abstractions (not modelled): real 512-entry x86 hardware page-table layout,
//! concurrent hardware page-table walkers, mm-lock rwlock protocol, TLB
//! shootdown wire protocol (see `shootdown.rs`), and PML4 root lifetime.

use vstd::prelude::*;

verus! {

// ── Entry classification (`table_entry_reclaimable`, space.rs:5192) ─────
pub spec const E_EMPTY: int = 0;    // !is_present() && address() == 0 (cleared or demand placeholder)
pub spec const E_SENTINEL: int = 1; // !is_present() && address() != 0 (COW / promotion sentinel)
pub spec const E_PRESENT: int = 2;  // present 4K leaf or child table pointer
pub spec const E_HUGE: int = 3;     // present huge PMD (2M) or PDPT (1G) leaf (PS bit set)

// ── Table levels (PML4 root is never reclaimed) ─────────────────────────
pub spec const LVL_PT: int = 1;
pub spec const LVL_PD: int = 2;
pub spec const LVL_PDPT: int = 3;

pub struct Table {
    pub frame: int,
    pub level: int,
    pub entries: Seq<int>,
}

pub struct State {
    /// All intermediate tables known to this address space, keyed by table id.
    pub tables: Map<int, Table>,
    /// Tables still linked from their parent entry.
    pub attached: Set<int>,
    /// Tables whose parent entry has been cleared.
    pub detached: Set<int>,
    /// Cumulative `cow_put_page` count per table frame.
    pub puts: Map<int, int>,
    /// `PageMeta` refcount per table frame (all holders).
    pub refs: Map<int, int>,
    /// Frames appended to the caller's post-shootdown `to_free` batch.
    pub batch: Set<int>,
    /// Detached frames whose put did not drop refcount to 0 (`AS_TABLES_HELD`).
    pub held: Set<int>,
    /// Frames released to the buddy allocator by `flush_then_free`.
    pub freed: Set<int>,
    /// `AS_SHARES` owner count for this PML4 root (`<= 1` means sole owner).
    pub shares: int,
    /// True once the post-unmap TLB shootdown completed (`flush_then_free`).
    pub flush_ok: bool,
}

// ── Predicates mirroring space.rs:5192-5217 ─────────────────────────────
pub open spec fn entry_reclaimable(e: int) -> bool {
    e == E_EMPTY
}

pub open spec fn entry_present(e: int) -> bool {
    e == E_PRESENT || e == E_HUGE
}

pub open spec fn table_reclaimable(t: Table) -> bool {
    forall|i: int| 0 <= i < t.entries.len() ==> #[trigger] entry_reclaimable(t.entries[i])
}

/// Mirrors `as_sole_owner` (space.rs:5211): absent (0) or 1 is sole owner;
/// `shares > 1` blocks reclaim.
pub open spec fn sole_owner(s: State) -> bool {
    s.shares <= 1
}

pub open spec fn can_reclaim(s: State, tid: int) -> bool {
    &&& s.tables.dom().contains(tid)
    &&& s.attached.contains(tid)
    &&& !s.detached.contains(tid)
    &&& table_reclaimable(s.tables[tid])
    &&& sole_owner(s)
}

// ── Invariants ──────────────────────────────────────────────────────────
pub open spec fn frames_unique(s: State) -> bool {
    forall|a: int, b: int|
        s.tables.dom().contains(a) && s.tables.dom().contains(b) && a != b
            ==> #[trigger] s.tables[a].frame != #[trigger] s.tables[b].frame
}

pub open spec fn attached_detached_disjoint(s: State) -> bool {
    forall|tid: int| !(#[trigger] s.attached.contains(tid) && s.detached.contains(tid))
}

pub open spec fn domain_ok(s: State) -> bool {
    forall|tid: int| #[trigger] s.tables.dom().contains(tid) ==>
        s.puts.dom().contains(s.tables[tid].frame)
        && s.refs.dom().contains(s.tables[tid].frame)
        && s.refs[s.tables[tid].frame] >= 0
        && (s.attached.contains(tid) || s.detached.contains(tid))
}

pub open spec fn puts_exact(s: State) -> bool {
    forall|tid: int| #[trigger] s.tables.dom().contains(tid) ==>
        if s.detached.contains(tid) {
            s.puts[s.tables[tid].frame] == 1
        } else {
            s.puts[s.tables[tid].frame] == 0
        }
}

pub open spec fn attached_live(s: State) -> bool {
    forall|tid: int|
        s.tables.dom().contains(tid) && #[trigger] s.attached.contains(tid)
            ==> s.refs[s.tables[tid].frame] >= 1
                && !s.batch.contains(s.tables[tid].frame)
                && !s.held.contains(s.tables[tid].frame)
                && !s.freed.contains(s.tables[tid].frame)
}

pub open spec fn batch_and_held_sound(s: State) -> bool {
    &&& forall|f: int| #[trigger] s.batch.contains(f) ==>
        s.refs.dom().contains(f) && s.refs[f] == 0 && !s.held.contains(f)
    &&& forall|f: int| #[trigger] s.held.contains(f) ==>
        s.refs.dom().contains(f) && s.refs[f] >= 1 && !s.batch.contains(f) && !s.freed.contains(f)
}

pub open spec fn freed_sound(s: State) -> bool {
    forall|f: int| #[trigger] s.freed.contains(f) ==>
        s.flush_ok && s.batch.contains(f) && s.refs.dom().contains(f) && s.refs[f] == 0
}

pub open spec fn inv(s: State) -> bool {
    &&& frames_unique(s)
    &&& attached_detached_disjoint(s)
    &&& domain_ok(s)
    &&& puts_exact(s)
    &&& attached_live(s)
    &&& batch_and_held_sound(s)
    &&& freed_sound(s)
}

// ── Transitions ─────────────────────────────────────────────────────────
/// Detach an empty sole-owned table and run `put_table_frame` once
/// (space.rs:5225-5233, :5294-5316, :5325-5340).
pub open spec fn reclaim(s: State, tid: int) -> State {
    if can_reclaim(s, tid) {
        let f = s.tables[tid].frame;
        let new_ref = s.refs[f] - 1;
        State {
            tables: s.tables,
            attached: s.attached.remove(tid),
            detached: s.detached.insert(tid),
            puts: s.puts.insert(f, s.puts[f] + 1),
            refs: s.refs.insert(f, new_ref),
            batch: if new_ref == 0 { s.batch.insert(f) } else { s.batch },
            held: if new_ref > 0 { s.held.insert(f) } else { s.held },
            freed: s.freed,
            shares: s.shares,
            flush_ok: s.flush_ok,
        }
    } else {
        s
    }
}

/// Complete the post-unmap TLB shootdown (`flush_then_free`).
pub open spec fn finish_flush(s: State, ok: bool) -> State {
    State {
        flush_ok: ok,
        ..s
    }
}

/// Free one frame from the post-shootdown batch (`free_frame_batch`).
pub open spec fn batch_free(s: State, f: int) -> State {
    if s.flush_ok && s.batch.contains(f) && s.refs.dom().contains(f) && s.refs[f] == 0 {
        State {
            freed: s.freed.insert(f),
            ..s
        }
    } else {
        s
    }
}

// ── Invariant preservation proofs ───────────────────────────────────────
pub proof fn proof_reclaim_preserves_inv(s: State, tid: int)
    requires
        inv(s),
    ensures
        inv(reclaim(s, tid)),
{
    let s2 = reclaim(s, tid);
    if can_reclaim(s, tid) {
        let f = s.tables[tid].frame;
        let new_ref = s.refs[f] - 1;
        assert(s.puts[f] == 0);
        assert(s.refs[f] >= 1);
        assert(new_ref >= 0);

        // frames_unique unchanged
        assert forall|a: int, b: int|
            s2.tables.dom().contains(a) && s2.tables.dom().contains(b) && a != b
                implies #[trigger] s2.tables[a].frame != #[trigger] s2.tables[b].frame by {
            assert(s.tables[a].frame != s.tables[b].frame);
        }

        // attached_detached_disjoint
        assert forall|x: int| !(#[trigger] s2.attached.contains(x) && s2.detached.contains(x)) by {
            if x == tid {
                assert(!s2.attached.contains(tid));
            } else {
                assert(!(s.attached.contains(x) && s.detached.contains(x)));
            }
        }

        // domain_ok
        assert forall|x: int| #[trigger] s2.tables.dom().contains(x) implies
            s2.puts.dom().contains(s2.tables[x].frame)
            && s2.refs.dom().contains(s2.tables[x].frame)
            && s2.refs[s2.tables[x].frame] >= 0
            && (s2.attached.contains(x) || s2.detached.contains(x)) by {
            assert(s.tables.dom().contains(x));
            if x != tid {
                assert(s.tables[x].frame != f);
            }
        }

        // puts_exact
        assert forall|x: int| #[trigger] s2.tables.dom().contains(x) implies
            if s2.detached.contains(x) {
                s2.puts[s2.tables[x].frame] == 1
            } else {
                s2.puts[s2.tables[x].frame] == 0
            } by {
            if x == tid {
                assert(s2.detached.contains(tid));
                assert(s2.puts[f] == 1);
            } else {
                assert(s.tables[x].frame != f);
                assert(s2.puts[s2.tables[x].frame] == s.puts[s.tables[x].frame]);
            }
        }

        // attached_live
        assert forall|x: int|
            s2.tables.dom().contains(x) && #[trigger] s2.attached.contains(x)
                implies s2.refs[s2.tables[x].frame] >= 1
                    && !s2.batch.contains(s2.tables[x].frame)
                    && !s2.held.contains(s2.tables[x].frame)
                    && !s2.freed.contains(s2.tables[x].frame) by {
            assert(x != tid);
            assert(s.tables[x].frame != f);
            assert(s.attached.contains(x));
        }

        // batch_and_held_sound
        assert forall|x: int| #[trigger] s2.batch.contains(x) implies
            s2.refs.dom().contains(x) && s2.refs[x] == 0 && !s2.held.contains(x) by {
            if x == f {
                assert(new_ref == 0);
                assert(!s.held.contains(f));
            } else {
                assert(s.batch.contains(x));
            }
        }
        assert forall|x: int| #[trigger] s2.held.contains(x) implies
            s2.refs.dom().contains(x) && s2.refs[x] >= 1 && !s2.batch.contains(x) && !s2.freed.contains(x) by {
            if x == f {
                assert(new_ref > 0);
                assert(!s.batch.contains(f));
                assert(!s.freed.contains(f));
            } else {
                assert(s.held.contains(x));
            }
        }

        // freed_sound: f was attached, hence not freed
        assert forall|x: int| #[trigger] s2.freed.contains(x) implies
            s2.flush_ok && s2.batch.contains(x) && s2.refs.dom().contains(x) && s2.refs[x] == 0 by {
            assert(s.freed.contains(x));
            assert(x != f);
        }
    }
}

pub proof fn proof_finish_flush_preserves_inv(s: State, ok: bool)
    requires
        inv(s),
        ok || s.freed == Set::<int>::empty(),
    ensures
        inv(finish_flush(s, ok)),
{
    let s2 = finish_flush(s, ok);
    assert forall|x: int| #[trigger] s2.freed.contains(x) implies
        s2.flush_ok && s2.batch.contains(x) && s2.refs.dom().contains(x) && s2.refs[x] == 0 by {
        assert(s.freed.contains(x));
    }
}

pub proof fn proof_batch_free_preserves_inv(s: State, f: int)
    requires
        inv(s),
    ensures
        inv(batch_free(s, f)),
{
    let s2 = batch_free(s, f);
    if s.flush_ok && s.batch.contains(f) && s.refs.dom().contains(f) && s.refs[f] == 0 {
        assert(!s.held.contains(f));
        assert forall|tid: int|
            s2.tables.dom().contains(tid) && #[trigger] s2.attached.contains(tid)
                implies s2.refs[s2.tables[tid].frame] >= 1
                    && !s2.batch.contains(s2.tables[tid].frame)
                    && !s2.held.contains(s2.tables[tid].frame)
                    && !s2.freed.contains(s2.tables[tid].frame) by {
            assert(s.tables[tid].frame != f);
        }
        assert forall|x: int| #[trigger] s2.freed.contains(x) implies
            s2.flush_ok && s2.batch.contains(x) && s2.refs.dom().contains(x) && s2.refs[x] == 0 by {
            if x != f {
                assert(s.freed.contains(x));
            }
        }
    }
}

// ── P1–P5: Required table-reclaim properties ────────────────────────────

/// P1: Reclaim is the identity on translations — no present leaf/child entry
/// is ever lost, and every other table's entries are untouched.
pub proof fn proof_p1_identity_on_translations(s: State, tid: int)
    requires
        inv(s),
    ensures
        ({
            let s2 = reclaim(s, tid);
            &&& s2.tables == s.tables
            &&& (s2.detached != s.detached ==>
                forall|i: int| 0 <= i < s.tables[tid].entries.len() ==>
                    !entry_present(#[trigger] s.tables[tid].entries[i])
                    && s.tables[tid].entries[i] != E_SENTINEL)
        }),
{
    let s2 = reclaim(s, tid);
    if can_reclaim(s, tid) {
        assert forall|i: int| 0 <= i < s.tables[tid].entries.len() implies
            !entry_present(#[trigger] s.tables[tid].entries[i])
            && s.tables[tid].entries[i] != E_SENTINEL by {
            assert(entry_reclaimable(s.tables[tid].entries[i]));
        }
    }
}

/// P2: Exactly-once put — detaching a table increments `puts[frame]` from 0 to 1,
/// and a second `reclaim` on the same table is a no-op (never double-detaches or double-puts).
pub proof fn proof_p2_exactly_once_put(s: State, tid: int)
    requires
        inv(s),
        can_reclaim(s, tid),
    ensures
        ({
            let s1 = reclaim(s, tid);
            let s2 = reclaim(s1, tid);
            let f = s.tables[tid].frame;
            &&& s1.puts[f] == 1
            &&& s1.detached.contains(tid)
            &&& !s1.attached.contains(tid)
            &&& s2 == s1
            &&& s2.puts[f] == 1
        }),
{
    let s1 = reclaim(s, tid);
    assert(s.puts[s.tables[tid].frame] == 0);
    assert(!can_reclaim(s1, tid));
    assert(reclaim(s1, tid) == s1);
}

/// P3: No reclaim while shared (`AS_SHARES` count > 1 leaves the table in place).
pub proof fn proof_p3_no_reclaim_while_shared(s: State, tid: int)
    requires
        inv(s),
        s.shares > 1,
    ensures
        reclaim(s, tid) == s,
{
    assert(!sole_owner(s));
    assert(!can_reclaim(s, tid));
}

/// P4: Batch free never frees a frame with a live reference, a held frame,
/// an attached table's frame, or any frame before shootdown completion.
pub proof fn proof_p4_batch_free_never_frees_live(s: State, f: int)
    requires
        inv(s),
    ensures
        ({
            let s2 = batch_free(s, f);
            &&& ((s.refs.dom().contains(f) && s.refs[f] > 0) ==> s2.freed == s.freed)
            &&& (s.held.contains(f) ==> s2.freed == s.freed)
            &&& (!s.flush_ok ==> s2.freed == s.freed)
            &&& (forall|tid: int|
                s.tables.dom().contains(tid) && #[trigger] s.attached.contains(tid)
                    ==> !s2.freed.contains(s.tables[tid].frame))
        }),
{
    let s2 = batch_free(s, f);
    if s.flush_ok && s.batch.contains(f) && s.refs.dom().contains(f) && s.refs[f] == 0 {
        assert(!s.held.contains(f));
        assert forall|tid: int|
            s.tables.dom().contains(tid) && #[trigger] s.attached.contains(tid)
                implies !s2.freed.contains(s.tables[tid].frame) by {
            assert(s.tables[tid].frame != f);
        }
    }
}

/// P5: Huge-PMD (and present / sentinel) invariant — any table with an `E_HUGE`
/// entry (or any `E_PRESENT` / `E_SENTINEL` entry) is never reclaimable.
pub proof fn proof_p5_huge_pmd_blocks_reclaim(s: State, tid: int, idx: int)
    requires
        inv(s),
        s.tables.dom().contains(tid),
        0 <= idx < s.tables[tid].entries.len(),
        s.tables[tid].entries[idx] == E_HUGE
            || s.tables[tid].entries[idx] == E_PRESENT
            || s.tables[tid].entries[idx] == E_SENTINEL,
    ensures
        !table_reclaimable(s.tables[tid]),
        reclaim(s, tid) == s,
{
    assert(!entry_reclaimable(s.tables[tid].entries[idx]));
    assert(!can_reclaim(s, tid));
}

fn main() {}

} // verus!
