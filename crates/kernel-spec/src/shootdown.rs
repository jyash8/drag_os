//! Formal verification of the TLB-shootdown generation (PCID) protocol.
//!
//! Standalone abstract model (AGENTS.md §13: unlinked to the kernel binary) of
//! `shootdown_others`/`switch_mm_locked` (`crates/kernel/src/smp.rs`) and the
//! PCID slots (`crates/kernel/src/memory/space.rs`): `gen` is
//! `Process.tlb_gen`, `active` the active-CPU mask, `slot[c]` CPU `c`'s
//! `pcid_gen` word for this Mm's PCID (`clean` is the NOFLUSH test), and
//! `entries[c]` abstracts the PCID's TLB entries over the shot-down range as
//! `va -> epoch` (the generation they were installed under; `stale` iff
//! `epoch < gen`). `switch` is `switch_mm_locked`, `shootdown` is
//! `shootdown_others`, and `ack` is `tlb_shootdown_handler` (`interrupts.rs`)
//! with the CR3 reload's flush effect as a parameter: `Full`, `CurrentContext`
//! (`flush_current_context`: reload carrying the running PCID tag) or
//! `Pcid0Only` (the masked `read_cr3` reload: flushes only PCID 0, yet the
//! handler still marks the slot clean -- the H1 hole). `sound_flush` excludes
//! only the last.
//!
//! Safety argument across a shootdown round: after the bump a previously
//! clean CPU is no longer NOFLUSH-eligible (`shootdown_forces_flush`), and the
//! only paths back to `clean` are `switch` and `ack`, both proved to preserve
//! the invariant when they flush (`switch_preserves`, `ack_preserves`).
use vstd::prelude::*;
verus! {
pub struct State { pub gen: int, pub active: Set<int>, pub slot: Map<int, int>, pub entries: Map<int, Map<int, int>> }
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum FlushKind { Full, CurrentContext, Pcid0Only }
/// NOFLUSH-eligible: in the active-CPU mask and holding the current gen.
pub open spec fn clean(s: State, c: int) -> bool {
    s.active.contains(c) && s.slot[c] == s.gen
}
/// A held entry installed under an older generation.
pub open spec fn stale(s: State, c: int, va: int) -> bool {
    s.entries[c].dom().contains(va) && s.entries[c][va] < s.gen
}
/// KEY SAFETY INVARIANT: a CPU that may take a NOFLUSH switch (`clean`)
/// holds only entries installed under the CURRENT generation.
pub open spec fn entries_current(s: State) -> bool {
    forall|c: int, va: int|
        clean(s, c) && #[trigger] s.entries[c].dom().contains(va)
            ==> s.entries[c][va] == s.gen
}
pub open spec fn sound_flush(kind: FlushKind) -> bool {
    kind != FlushKind::Pcid0Only
}
/// `switch_mm_locked`: NOFLUSH iff already running the Mm with a current
/// slot; otherwise a flushing CR3 load that refreshes the slot.
pub open spec fn switch(s: State, cpu: int) -> State {
    if clean(s, cpu) {
        s
    } else {
        State {
            gen: s.gen,
            active: s.active.insert(cpu),
            slot: s.slot.insert(cpu, s.gen),
            entries: s.entries.insert(cpu, Map::empty()),
        }
    }
}
/// `shootdown_others`: bump the generation, flush and refresh the
/// initiator's own context, IPI the other active CPUs (their `ack`s follow).
pub open spec fn shootdown(s: State, init: int) -> State {
    if s.active.contains(init) {
        State {
            gen: s.gen + 1,
            active: s.active,
            slot: s.slot.insert(init, s.gen + 1),
            entries: s.entries.insert(init, Map::empty()),
        }
    } else {
        State { gen: s.gen + 1, active: s.active, slot: s.slot, entries: s.entries }
    }
}
/// The shootdown IPI handler: flush per `kind`, then mark the slot clean.
pub open spec fn ack(s: State, cpu: int, kind: FlushKind) -> State {
    if s.active.contains(cpu) {
        State {
            gen: s.gen,
            active: s.active,
            slot: s.slot.insert(cpu, s.gen),
            entries: s.entries.insert(cpu,
                if sound_flush(kind) { Map::empty() } else { s.entries[cpu] }),
        }
    } else {
        s
    }
}
// ── Proofs ──────────────────────────────────────────────────────────────
/// The ack handler with a sound flush keeps the invariant: the acked CPU ends
/// clean with an empty context, every other CPU is untouched.
pub proof fn ack_preserves(s: State, cpu: int, kind: FlushKind)
    requires entries_current(s), s.active.contains(cpu), sound_flush(kind),
    ensures entries_current(ack(s, cpu, kind)),
{
    let s2 = ack(s, cpu, kind);
    assert(s2 == State {
        gen: s.gen, active: s.active, slot: s.slot.insert(cpu, s.gen),
        entries: s.entries.insert(cpu, Map::empty()),
    });
    assert forall|c: int, va: int|
        clean(s2, c) && #[trigger] s2.entries[c].dom().contains(va)
        implies s2.entries[c][va] == s2.gen
    by {
        if c == cpu {
            assert(s2.entries[c] == Map::empty());
        } else {
            assert(s2.slot[c] == s.slot[c]);
            assert(s2.entries[c] == s.entries[c]);
            assert(s.entries[c].dom().contains(va));
            assert(clean(s, c));
            assert(s.entries[c][va] == s.gen);
        }
    }
}
/// A NOFLUSH switch keeps the invariant; a flushing load restores it.
pub proof fn switch_preserves(s: State, cpu: int)
    requires entries_current(s),
    ensures entries_current(switch(s, cpu)),
{
    if clean(s, cpu) {
        assert(switch(s, cpu) == s);
    } else {
        let s2 = switch(s, cpu);
        assert(s2 == State {
            gen: s.gen, active: s.active.insert(cpu), slot: s.slot.insert(cpu, s.gen),
            entries: s.entries.insert(cpu, Map::empty()),
        });
        assert forall|c: int, va: int|
            clean(s2, c) && #[trigger] s2.entries[c].dom().contains(va)
            implies s2.entries[c][va] == s2.gen
        by {
            if c == cpu {
                assert(s2.entries[c] == Map::empty());
            } else {
                assert(s2.active.contains(c) == s.active.contains(c));
                assert(s2.slot[c] == s.slot[c]);
                assert(s2.entries[c] == s.entries[c]);
                assert(s.entries[c].dom().contains(va));
                assert(clean(s, c));
                assert(s.entries[c][va] == s.gen);
            }
        }
    }
}
/// Corollary: after the generation bump a previously clean CPU cannot take a
/// NOFLUSH switch: its slot still names the old generation until a flushing
/// load (switch or ack) refreshes it.
pub proof fn shootdown_forces_flush(s: State, init: int, c: int)
    requires clean(s, c), c != init,
    ensures !clean(shootdown(s, init), c),
{
    let s2 = shootdown(s, init);
    assert(s2.gen == s.gen + 1);
    assert(s2.slot[c] == s.slot[c]);
    assert(s.slot[c] == s.gen);
}
// ── The H1 hole: the reload's flush effect decides the invariant ────────
/// Two CPUs both running the Mm, both clean at generation 1, each holding
/// one entry installed under generation 1.
pub open spec fn two_cpu_state() -> State {
    State {
        gen: 1,
        active: Set::empty().insert(0).insert(1),
        slot: Map::empty().insert(0, 1).insert(1, 1),
        entries: Map::empty()
            .insert(0, Map::empty().insert(0x1000, 1))
            .insert(1, Map::empty().insert(0x2000, 1)),
    }
}
/// Shoot down the Mm from CPU 0, then CPU 1 acks with flush `kind`.
pub open spec fn h1_after_ack(kind: FlushKind) -> State {
    ack(shootdown(two_cpu_state(), 0), 1, kind)
}
/// H1, broken shape: the masked reload flushes PCID 0 only, so CPU 1's tagged
/// entry survives while its slot is marked clean -- a NOFLUSH switch can now
/// reuse a stale entry.
pub proof fn h1_pcid0_reload_leaves_stale()
    ensures
        !entries_current(h1_after_ack(FlushKind::Pcid0Only)),
        stale(h1_after_ack(FlushKind::Pcid0Only), 1, 0x2000),
{
    let s2 = h1_after_ack(FlushKind::Pcid0Only);
    assert(s2.gen == 2);
    assert(clean(s2, 1));
    assert(s2.entries[1].dom().contains(0x2000));
    assert(s2.entries[1][0x2000] == 1);
    assert(s2.entries[1][0x2000] != s2.gen);
}
/// H1, fixed shape: reloading CR3 with the running PCID tag flushes exactly
/// the entries the slot refresh claims are clean, restoring the invariant.
pub proof fn h1_current_context_reload_restores()
    ensures entries_current(h1_after_ack(FlushKind::CurrentContext)),
{
    let s1 = shootdown(two_cpu_state(), 0);
    assert(entries_current(s1));
    assert(s1.active.contains(1));
    ack_preserves(s1, 1, FlushKind::CurrentContext);
}

// ═══ Part II: the completion protocol (coherence audit F14) ═══════════════
// Kernel map: smp.rs TLB_SD_SEQ/TLB_SHOOTDOWN_ACK_BITS/TLB_SD_DIRTY (491-602),
// sd_publish/sd_read_round/shootdown_ack_bits (3719-3792), the
// shootdown_common wait + TIMEOUT-PROCEED decision (3905-4090),
// shootdown_others (4100-4127), switch_mm_locked (1089-1150);
// interrupts.rs tlb_shootdown_handler (465-559); memory/space.rs
// alloc_pcid (4434-4566). Invariants, known gaps and the run command:
// artifacts/coherence-audit/SHOOTDOWN-MODEL2.md.

// ── II.1 round-tagged sticky acks + dirty slots ───────────────────────────

/// One `pcid_gen` slot word for an Mm's PCID (`CPUS[c].pcid_gen[p & 63]`):
/// `pcid` is the 12-bit tag, `gen` the stored (already 48-bit) generation.
pub struct Slot { pub pcid: int, pub gen: int }

/// Per-CPU shootdown view of one Mm: `me` is the CPU; `dirty`/`slot` its
/// TLB_SD_DIRTY bit and pcid_gen slot; `round`/`tag`/`acked` the shared ack
/// word (published round, its 32-bit tag, its sticky bits).
pub struct Proto { pub me: int, pub gen: int, pub pcid: int, pub round: int, pub tag: int, pub acked: Set<int>, pub dirty: bool, pub slot: Slot }

/// The slot a NOFLUSH load requires.
pub open spec fn want(p: Proto) -> Slot { Slot { pcid: p.pcid, gen: p.gen } }

/// NOFLUSH-eligible: running the Mm (documented), slot names this PCID at
/// the current generation, and no timed-out round owes this CPU a flush.
pub open spec fn noflush_ok(p: Proto) -> bool {
    p.pcid != 0 && !p.dirty && p.slot == want(p)
}

pub enum Ev {
    /// One round under TLB_SHOOTDOWN_LOCK: gen bump + payload publish (tag
    /// replaced, sticky bits cleared) + IPI to the round's targets.
    Begin { round: int },
    /// The IPI handler on `cpu` with a consistent snapshot of `round`
    /// (it flushed that round's range; the range itself is abstracted).
    Handler { round: int, cpu: int, gen: int },
    /// TIMEOUT-PROCEED: the unacked targets, each positively halted.
    Timeout { unacked: Set<int> },
    /// A flushing CR3 load on `cpu` (`switch_mm_locked`'s else branch).
    Switch { cpu: int },
}

/// Explicit-field constructor (the models avoid struct-update syntax).
pub open spec fn mk(p: Proto, gen: int, round: int, tag: int, acked: Set<int>, dirty: bool, slot: Slot) -> Proto {
    Proto { me: p.me, gen: gen, pcid: p.pcid, round: round, tag: tag, acked: acked, dirty: dirty, slot: slot }
}

pub open spec fn step(p: Proto, ev: Ev) -> Proto {
    match ev {
        Ev::Begin { round } => mk(p, p.gen + 1, round, round, Set::empty(), p.dirty, p.slot),
        Ev::Handler { round, cpu, gen } => mk(
            p,
            p.gen,
            p.round,
            p.tag,
            if round == p.tag { p.acked.insert(cpu) } else { p.acked },
            p.dirty,
            if cpu == p.me && p.pcid != 0 && !p.dirty { Slot { pcid: p.pcid, gen: gen } } else { p.slot },
        ),
        Ev::Timeout { unacked } => mk(p, p.gen, p.round, p.tag, p.acked, p.dirty || unacked.contains(p.me), p.slot),
        Ev::Switch { cpu } => if cpu == p.me { mk(p, p.gen, p.round, p.tag, p.acked, false, want(p)) } else { p },
    }
}

/// Execute a trace from `p`.
pub open spec fn run(p: Proto, evs: Seq<Ev>) -> Proto
    decreases evs.len()
{
    if evs.len() == 0 { p } else { run(step(p, evs[0]), evs.subrange(1, evs.len() as int)) }
}

/// This event is the flushing CR3 load on `c`.
pub open spec fn switches(ev: Ev, c: int) -> bool {
    match ev { Ev::Switch { cpu } => cpu == c, _ => false }
}

/// No flushing CR3 load on `c` anywhere in the trace.
pub open spec fn no_switch(evs: Seq<Ev>, c: int) -> bool
    decreases evs.len()
{
    if evs.len() == 0 { true }
    else { !switches(evs[0], c) && no_switch(evs.subrange(1, evs.len() as int), c) }
}

/// F2: once round r2 is published, a handler whose snapshot names an older
/// round r1 cannot set its sticky bit: the tag is replaced before the
/// payload is republished, so the late ack is dropped. (Rounds are modelled
/// untruncated; the kernel tag is `round & 0xffff_ffff`, so this is a bound
/// for rounds less than 2^32 apart.)
pub proof fn late_ack_dropped(p: Proto, r1: int, r2: int, cpu: int, gen: int)
    requires r1 != r2,
    ensures
        step(step(p, Ev::Begin { round: r2 }), Ev::Handler { round: r1, cpu: cpu, gen: gen }).acked
            == step(p, Ev::Begin { round: r2 }).acked,
{
    let p2 = step(p, Ev::Begin { round: r2 });
    assert(p2.tag == r2);
    assert(r1 != p2.tag);
    assert(step(p2, Ev::Handler { round: r1, cpu: cpu, gen: gen }).acked == p2.acked);
}

/// Every target has its sticky bit set.
pub open spec fn all_acked(p: Proto, targets: Set<int>) -> bool {
    forall|t: int| #[trigger] targets.contains(t) ==> p.acked.contains(t)
}

/// Round completion: the tag names this round and every target acked.
pub open spec fn complete(p: Proto, targets: Set<int>) -> bool {
    p.tag == p.round && all_acked(p, targets)
}

/// Sticky bits: a duplicate ack (a resend serviced twice) keeps completion
/// and only ever grows `acked` -- it cannot double-count a target.
pub proof fn reack_keeps_complete(p: Proto, targets: Set<int>, r: int, cpu: int, gen: int)
    requires complete(p, targets),
    ensures complete(step(p, Ev::Handler { round: r, cpu: cpu, gen: gen }), targets),
{
    let p1 = step(p, Ev::Handler { round: r, cpu: cpu, gen: gen });
    assert(p1.tag == p.tag && p1.round == p.round);
    assert forall|t: int| targets.contains(t) implies p1.acked.contains(t) by {
        assert(p.acked.contains(t));
        if r == p.tag {
            assert(p1.acked == p.acked.insert(cpu));
            assert(p1.acked.contains(t));
        } else {
            assert(p1.acked == p.acked);
        }
    }
    assert(complete(p1, targets));
}

/// Only a switch on `c` clears `c`'s owed flush; no other event touches its
/// slot while the flush is owed.
pub proof fn step_keeps_dirty(p: Proto, ev: Ev, c: int)
    requires p.me == c, p.dirty, !switches(ev, c),
    ensures step(p, ev).dirty, step(p, ev).slot == p.slot,
{
    match ev {
        Ev::Begin { .. } => {},
        Ev::Handler { .. } => {},
        Ev::Timeout { .. } => {},
        Ev::Switch { cpu } => { assert(cpu != c); },
    }
}

/// F2/F6: a dirty CPU stays dirty (and its slot frozen) until its flushing
/// CR3 load, so it can never take a NOFLUSH switch in between.
pub proof fn dirty_until_switch(p: Proto, evs: Seq<Ev>, c: int)
    requires p.me == c, p.dirty, no_switch(evs, c),
    ensures run(p, evs).dirty, run(p, evs).slot == p.slot, !noflush_ok(run(p, evs)),
    decreases evs.len(),
{
    if evs.len() > 0 {
        let rest = evs.subrange(1, evs.len() as int);
        assert(no_switch(evs, c) == (!switches(evs[0], c) && no_switch(rest, c)));
        step_keeps_dirty(p, evs[0], c);
        assert(step(p, evs[0]).me == c);
        dirty_until_switch(step(p, evs[0]), rest, c);
        assert(run(p, evs) == run(step(p, evs[0]), rest));
    } else {
        assert(!noflush_ok(p));
    }
}

/// The flushing CR3 load is the only clean exit: it drops the owed flush,
/// installs the current-generation slot, and makes NOFLUSH legal again.
pub proof fn switch_restores(p: Proto, c: int)
    requires p.me == c, p.pcid != 0,
    ensures
        !step(p, Ev::Switch { cpu: c }).dirty,
        step(p, Ev::Switch { cpu: c }).slot == want(p),
        noflush_ok(step(p, Ev::Switch { cpu: c })),
{
    assert(want(step(p, Ev::Switch { cpu: c })) == want(p));
}

// ── II.2 F6 decision: proceed only for positively halted targets ─────────

/// Every unacked target is halted (its CPU_ONLINE_MASK bit cleared by the
/// panic path before halting forever).
pub open spec fn all_halted(unacked: Set<int>, online: Set<int>) -> bool {
    forall|c: int| #[trigger] unacked.contains(c) ==> !online.contains(c)
}

/// shootdown_common's branch after the confirmation window (`uncertain == 0`).
pub open spec fn decide(acked: Set<int>, targets: Set<int>, online: Set<int>) -> bool {
    !targets.subset_of(acked) && all_halted(targets.difference(acked), online)
}

/// Proceed is taken only for a positively halted target: a live unacked one
/// is not "uncertain == 0" evidence.
pub proof fn proceed_target_halted(acked: Set<int>, targets: Set<int>, online: Set<int>, c: int)
    requires decide(acked, targets, online), targets.contains(c), !acked.contains(c),
    ensures !online.contains(c),
{
    assert(targets.difference(acked).contains(c));
}

// ── II.3 seqlock payload read (F7) ────────────────────────────────────────

/// Round tags a handler observed for the fields it read.
pub struct Tags { pub start: int, pub end: int, pub gen: int, pub pcid: int }

/// A field read between the two seq loads observed a round r with
/// s1 <= 2r <= s2: the single writer runs round r's stores while seq is odd.
pub open spec fn in_window(s1: int, s2: int, r: int) -> bool {
    s1 <= 2 * r && 2 * r <= s2
}

/// sd_read_round accepted (s1 == s2) => all fields came from the SAME
/// round: no torn mix of one round's range with another's generation.
pub proof fn accepted_tags_agree(s1: int, s2: int, t: Tags)
    requires
        s1 == s2,
        in_window(s1, s2, t.start),
        in_window(s1, s2, t.end),
        in_window(s1, s2, t.gen),
        in_window(s1, s2, t.pcid),
    ensures t.start == t.end && t.end == t.gen && t.gen == t.pcid,
{
    assert(2 * t.start == s1);
    assert(2 * t.end == s1);
    assert(2 * t.gen == s1);
    assert(2 * t.pcid == s1);
}

/// What the handler invalidated: a consistent snapshot flushes exactly its
/// round's [start, end); a bail flushes the whole running context.
pub open spec fn covers(got: bool, start: int, end: int, va: int) -> bool {
    if got { start <= va && va < end } else { true }
}

/// A bounded-retry bail (sd_read_round returns None) writes no slot and
/// acks nothing (interrupts.rs:520-529): it flushes the running context
/// instead, a superset of any round's range, so it can only over-flush.
pub proof fn bail_covers_any_range(start: int, end: int, va: int)
    ensures covers(false, start, end, va),
{}

// ── II.4 slot packing: 48-bit generation, pcid & 63 index ────────────────

/// Low 48 bits stored in a slot word (`(pcid << 48) | (gen & MASK)`,
/// smp.rs:1117-1118/1124-1125, interrupts.rs:515-516).
pub const GEN48: u64 = 0x0000_ffff_ffff_ffff;

/// A slot word as the kernel builds it.
pub open spec fn slot_word(pcid: u64, gen: u64) -> u64 {
    ((pcid & 0xfff) << 48) | (gen & GEN48)
}

/// Both sides index with `pcid & 63` (smp.rs:1117,1125; interrupts.rs:515):
/// two PCIDs can share a slot.
pub open spec fn slot_index(pcid: u64) -> u64 { pcid & 63 }

/// Aliasing is real: for p < 64, PCIDs p and p | 64 share an index yet
/// differ -- which is why the slot word keeps the full PCID tag.
pub proof fn slot_index_aliases(p: u64)
    requires p < 64,
    ensures slot_index(p) == slot_index(p | 64), p != (p | 64),
{
    assert(p < 64 ==> (slot_index(p) == slot_index(p | 64) && p != (p | 64))) by (bit_vector);
}

/// Equal slot words name the same PCID and the same 48-bit generation, so
/// index aliasing can only force a spurious flushing load, never a false
/// NOFLUSH.
pub proof fn slot_word_injective(pcid1: u64, pcid2: u64, gen1: u64, gen2: u64)
    requires
        pcid1 < 4096, pcid2 < 4096,
        gen1 < (1u64 << 48), gen2 < (1u64 << 48),
        slot_word(pcid1, gen1) == slot_word(pcid2, gen2),
    ensures pcid1 == pcid2, gen1 == gen2,
{
    // Self-contained implications: the bit-vector solver needs no context.
    assert(slot_word(pcid1, gen1) == slot_word(pcid2, gen2)
        && pcid1 < 4096 && pcid2 < 4096
        && gen1 < (1u64 << 48) && gen2 < (1u64 << 48)
        ==> pcid1 == pcid2) by (bit_vector);
    assert(slot_word(pcid1, gen1) == slot_word(pcid2, gen2)
        && gen1 < (1u64 << 48) && gen2 < (1u64 << 48)
        ==> gen1 == gen2) by (bit_vector);
}

/// Witness: the 48-bit field is not injective on its own -- g and g with
/// bit 48 set share it. The bound below excludes exactly this.
pub proof fn gen48_collision_witness(g: u64)
    requires g < (1u64 << 48),
    ensures
        (g & GEN48) == ((g | (1u64 << 48)) & GEN48),
        g != (g | (1u64 << 48)),
{
    assert(g < (1u64 << 48)
        ==> ((g & GEN48) == ((g | (1u64 << 48)) & GEN48)
            && g != (g | (1u64 << 48)))) by (bit_vector);
}

/// The 48-bit field is lossless while the high 16 bits agree; a collision
/// therefore needs a gap of a multiple of 2^48. Generation bases are
/// `next_mm_gen() << 24` (space.rs:4571) and tlb_gen advances by 1 per
/// shootdown, so it takes 2^48 shootdowns (or 2^24 address spaces).
pub proof fn gen48_lossless_within_window(g1: u64, g2: u64)
    requires (g1 & GEN48) == (g2 & GEN48), (g1 >> 48) == (g2 >> 48),
    ensures g1 == g2,
{
    assert((g1 & GEN48) == (g2 & GEN48) && (g1 >> 48) == (g2 >> 48)
        ==> g1 == g2) by (bit_vector);
}

// ═══ Part III: V2 in-place service (artifacts/tlb-structural-rca/V2-DESIGN.md) ═══

/// V2 protocol state extending Part II's `Proto` with EOI/ISR ownership,
/// monotonic `served` watermarks, and reentrancy/NMI guards.
pub struct ProtoV2 {
    pub p: Proto,
    pub isr: Set<int>,
    pub served: Map<int, int>,
    pub in_serve: Set<int>,
    pub nmi_active: Set<int>,
}

pub enum EvV2 {
    Begin { round: int },
    /// V2 direct call from an IF=0 spin loop (`eoi = false`).
    Service { round: int, cpu: int, gen: int },
    /// Real 0xFE IDT wrapper (`eoi = true`, retires vector 0xFE from `isr`).
    HwHandler { round: int, cpu: int, gen: int },
    /// NMI entry: sets `nmi_active`, marks `me` dirty on recovery.
    NmiEnter { cpu: int },
    /// NMI exit: clears `nmi_active`.
    NmiExit { cpu: int },
    Timeout { unacked: Set<int> },
    Switch { cpu: int },
}

pub open spec fn v2_apply_body(p: Proto, served: Map<int, int>, round: int, cpu: int, gen: int) -> (Proto, Map<int, int>) {
    let p2 = step(p, Ev::Handler { round: round, cpu: cpu, gen: gen });
    let prev = if served.dom().contains(cpu) { served[cpu] } else { 0 };
    let next_s = if round > prev { round } else { prev };
    (p2, served.insert(cpu, next_s))
}

pub open spec fn v2_served_ge(served: Map<int, int>, cpu: int, round: int) -> bool {
    served.dom().contains(cpu) && served[cpu] >= round
}

pub open spec fn step_v2(s: ProtoV2, ev: EvV2) -> ProtoV2 {
    match ev {
        EvV2::Begin { round } => ProtoV2 {
            p: step(s.p, Ev::Begin { round: round }),
            isr: s.isr,
            served: s.served,
            in_serve: s.in_serve,
            nmi_active: s.nmi_active,
        },
        EvV2::Service { round, cpu, gen } => {
            if s.in_serve.contains(cpu) || s.nmi_active.contains(cpu) || v2_served_ge(s.served, cpu, round) {
                s
            } else {
                let (p2, served2) = v2_apply_body(s.p, s.served, round, cpu, gen);
                ProtoV2 {
                    p: p2,
                    isr: s.isr, // V2 never EOIs
                    served: served2,
                    in_serve: s.in_serve,
                    nmi_active: s.nmi_active,
                }
            }
        }
        EvV2::HwHandler { round, cpu, gen } => {
            let isr2 = s.isr.remove(0xFE);
            if s.in_serve.contains(cpu) {
                // Reentrant hardware delivery: EOI only, no double body.
                ProtoV2 {
                    p: s.p,
                    isr: isr2,
                    served: s.served,
                    in_serve: s.in_serve,
                    nmi_active: s.nmi_active,
                }
            } else if v2_served_ge(s.served, cpu, round) {
                // Already served in place for this round: flush/ack idempotent, EOI retires 0xFE.
                ProtoV2 {
                    p: s.p,
                    isr: isr2,
                    served: s.served,
                    in_serve: s.in_serve,
                    nmi_active: s.nmi_active,
                }
            } else {
                let (p2, served2) = v2_apply_body(s.p, s.served, round, cpu, gen);
                ProtoV2 {
                    p: p2,
                    isr: isr2,
                    served: served2,
                    in_serve: s.in_serve,
                    nmi_active: s.nmi_active,
                }
            }
        }
        EvV2::NmiEnter { cpu } => ProtoV2 {
            p: mk(s.p, s.p.gen, s.p.round, s.p.tag, s.p.acked, s.p.dirty || cpu == s.p.me, s.p.slot),
            isr: s.isr,
            served: s.served,
            in_serve: s.in_serve,
            nmi_active: s.nmi_active.insert(cpu),
        },
        EvV2::NmiExit { cpu } => ProtoV2 {
            p: s.p,
            isr: s.isr,
            served: s.served,
            in_serve: s.in_serve,
            nmi_active: s.nmi_active.remove(cpu),
        },
        EvV2::Timeout { unacked } => ProtoV2 {
            p: step(s.p, Ev::Timeout { unacked: unacked }),
            isr: s.isr,
            served: s.served,
            in_serve: s.in_serve,
            nmi_active: s.nmi_active,
        },
        EvV2::Switch { cpu } => ProtoV2 {
            p: step(s.p, Ev::Switch { cpu: cpu }),
            isr: s.isr,
            served: s.served,
            in_serve: s.in_serve,
            nmi_active: s.nmi_active,
        },
    }
}

/// 1. V2 never EOIs: `isr` is completely unchanged by `EvV2::Service`.
pub proof fn service_never_eois(s: ProtoV2, round: int, cpu: int, gen: int)
    ensures step_v2(s, EvV2::Service { round, cpu, gen }).isr == s.isr,
{}

/// 2. Live round acked by `EvV2::Service` when unguarded and not yet served.
pub proof fn service_acks_live_round(s: ProtoV2, round: int, cpu: int, gen: int)
    requires
        round == s.p.tag,
        !s.in_serve.contains(cpu),
        !s.nmi_active.contains(cpu),
        !v2_served_ge(s.served, cpu, round),
    ensures step_v2(s, EvV2::Service { round, cpu, gen }).p.acked.contains(cpu),
{}

/// 3. Late ack from an older round is dropped by `EvV2::Service`.
pub proof fn service_late_ack_dropped(s: ProtoV2, round: int, cpu: int, gen: int)
    requires round != s.p.tag,
    ensures step_v2(s, EvV2::Service { round, cpu, gen }).p.acked == s.p.acked,
{}

/// 4. Running `EvV2::Service` twice for the same round is idempotent.
pub proof fn service_idempotent(s: ProtoV2, round: int, cpu: int, gen: int)
    requires round >= 0,
    ensures
        step_v2(step_v2(s, EvV2::Service { round, cpu, gen }), EvV2::Service { round, cpu, gen })
            == step_v2(s, EvV2::Service { round, cpu, gen }),
{
    let s1 = step_v2(s, EvV2::Service { round, cpu, gen });
    if !s.in_serve.contains(cpu) && !s.nmi_active.contains(cpu) && !v2_served_ge(s.served, cpu, round) {
        assert(v2_served_ge(s1.served, cpu, round));
    }
}

/// 5. In-place service followed by delayed hardware 0xFE produces no double effect,
/// while still retiring 0xFE from `isr`.
pub proof fn service_then_hw_no_double_effect(s: ProtoV2, round: int, cpu: int, gen: int)
    requires
        round >= 0,
        !s.in_serve.contains(cpu),
        !s.nmi_active.contains(cpu),
        !v2_served_ge(s.served, cpu, round),
    ensures ({
        let s1 = step_v2(s, EvV2::Service { round, cpu, gen });
        let s2 = step_v2(s1, EvV2::HwHandler { round, cpu, gen });
        s2.p == s1.p && s2.served == s1.served && s2.isr == s.isr.remove(0xFE)
    }),
{
    let s1 = step_v2(s, EvV2::Service { round, cpu, gen });
    assert(v2_served_ge(s1.served, cpu, round));
}

/// 6. Reentrant or NMI-active `EvV2::Service` is an exact no-op.
pub proof fn reentrant_and_nmi_service_noop(s: ProtoV2, round: int, cpu: int, gen: int)
    requires s.in_serve.contains(cpu) || s.nmi_active.contains(cpu),
    ensures step_v2(s, EvV2::Service { round, cpu, gen }) == s,
{}

/// 7. Mid-service NMI marking `me` dirty prevents a subsequent `EvV2::Service`
/// from restoring `noflush_ok` until `EvV2::Switch`.
pub proof fn nmi_mid_service_keeps_dirty(s: ProtoV2, round: int, cpu: int, gen: int)
    requires cpu == s.p.me,
    ensures ({
        let s1 = step_v2(s, EvV2::NmiEnter { cpu });
        let s2 = step_v2(s1, EvV2::NmiExit { cpu });
        let s3 = step_v2(s2, EvV2::Service { round, cpu, gen });
        s3.p.dirty && !noflush_ok(s3.p) && s3.p.slot == s.p.slot
    }),
{}
} // verus!
fn main() {}
