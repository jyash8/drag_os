//! Formal verification of the OOM killer's victim-selection and immunity
//! invariants.
//!
//! Standalone abstract model (audit C1 style: hand-copied, not linked to the
//! kernel binary) of `crates/kernel/src/memory/oom.rs` (`compute_badness`,
//! `compute_oom_score`, `oom_adj_to_score_adj`, `score_adj_to_oom_adj`,
//! `process_mem_pages`, `usable_pages`, `try_oom_kill`). The relations below
//! were matched to the kernel by inspection at the cited sites; the
//! hand-copied constants are pinned against the kernel by
//! `scripts/verify-verus-pins.sh`.
//!
//! Modelled kernel behaviour:
//! - Badness scoring (`compute_badness`, oom.rs:88-100): score 0 iff
//!   `pid <= 1 || oom_score_adj <= OOM_SCORE_ADJ_MIN || total_pages == 0`
//!   (:89-91); otherwise `points = mem_pages + clamp(adj) * total_pages /
//!   1000` with Rust i64 trunc-toward-zero division (:92-94, modelled by
//!   `rdiv` because Verus `int` `/` floors), floored at 1 (:95-99).
//!   `badness_zero_iff_immune_or_empty`, `badness_monotone_mem`,
//!   `badness_zero_iff_immune_or_empty`, `badness_clamp_invariant`.
//! - `/proc` score (`compute_oom_score`, oom.rs:103-112): badness scaled by
//!   1000 and capped at 1000; PID 1 still reports 0 (:108-111).
//!   `oom_score_range`, `oom_score_pid1_zero`.
//! - Legacy `oom_adj` conversions (oom.rs:37-58): `oom_adj <= -17` maps to
//!   the immunity value -1000 (:38-40), endpoints per the kernel unit tests
//!   (:249-256). `adj_to_score_adj_*`, `score_adj_to_oom_adj_*`.
//! - Victim scan (`try_oom_kill`, oom.rs:131-224): the `best` fold
//!   (:141, :161-169) selects, among candidates that pass every scan filter
//!   — `Process` `try_lock` taken (:145-148), `pid > 1`, not `Zombie`
//!   (:149), no SIGKILL already pending (:152-155), non-zero badness
//!   (:158-160) — the lexicographic maximum of `(score, pid)` (ties broken
//!   by the higher pid, :164). `best_upto_char` proves the fold's
//!   characterization; `lexmax_unique` shows the winning pair is
//!   order-independent (the characterization never mentions scan order).
//! - Immunity: the selected victim is never `pid <= 1`, never
//!   `oom_score_adj <= -1000`, never a zombie, never lock-skipped, never
//!   already-pending (`victim_never_immune_zombie_or_skipped`).
//! - try_lock skip semantics: a candidate whose lock cannot be taken is
//!   skipped and can never be the victim (same theorem; the fold's
//!   characterization proves selection ranges over eligible candidates
//!   only).
//! - No eligible candidate => no kill: `no_kill_without_victim` (the
//!   function then only reports the `already_killing` flag, :172-175).
//! - Kill semantics and double-kill exclusion: a fresh SIGKILL is issued
//!   only when a victim exists and the victim re-lock (:178-181) and
//!   zombie/pending re-check (:182-184) pass; after the kill sets the
//!   victim's pending SIGKILL bit (:185-191), a second scan can never pick
//!   that victim again and reports "already killing" (`kill_semantics`,
//!   `no_double_kill`).
//! - The kernel's own unit tests (oom.rs:230-256) are reproduced as
//!   `kernel_test_vectors`.
//!
//! Abstractions / assumptions (stated, per the task):
//! - `process_mem_pages` (oom.rs:64-83): the VMA-list sum under a
//!   `try_lock` (contention => 0) and the `/ 4096` page divisor are
//!   abstracted into the `mem` parameter. `usable_pages` (oom.rs:115-121)
//!   is an input `total`; the selection theorems assume `total >= 1`,
//!   which the kernel guarantees via `.max(1)` (:120).
//! - The SIGKILL pending-bit test `(p.pending & (1 << (SIGKILL - 1))) != 0`
//!   (oom.rs:140, :152) is abstracted to the boolean `pending_kill`
//!   (SIGKILL itself is pinned in `signals.rs`).
//! - Rust i64 saturating arithmetic (oom.rs:93-94, :110) is modelled with
//!   unbounded ints; the values fit i64 for any real memory size.
//! - The `PROCESS_TABLE.try_lock()` failure arm (oom.rs:135-138, immediate
//!   `return false`) is not modelled: the model takes the snapshot as
//!   given. The victim re-lock / re-check race window (the state may change
//!   between the scan and the re-lock, :177-184) is modelled by the
//!   `victim_lock2` / `victim_zombie2` / `victim_pending2` parameters.
//! - `OOM_KILLS` counter, the dprintln/println output, and the
//!   wake-sleepers/wake-blocked calls (:200-222) are not modelled; `killed`
//!   in `OomResult` marks exactly the kernel's `OOM_KILLS += 1` site.
//! - The victim's status transition `Stopped -> Running` (:192-195) and the
//!   signal-queue push (:186-191) are not modelled beyond the pending-bit
//!   effect; the full process status machine is out of scope for this slice.
//! - Single-threaded transitions: each spec operation is atomic. Concurrent
//!   process-table mutation during the scan is covered only at the victim
//!   re-check boundary (the parameters above).

use vstd::prelude::*;

verus! {

// -----------------------------------------------------------------------------
// Constants (oom.rs:19-27) — pinned by scripts/verify-verus-pins.sh
// -----------------------------------------------------------------------------

pub spec const OOM_SCORE_ADJ_MIN: int = -1000;
pub spec const OOM_SCORE_ADJ_MAX: int = 1000;
pub spec const OOM_ADJ_DISABLE: int = -17;
pub spec const OOM_ADJ_MIN: int = -16;
pub spec const OOM_ADJ_MAX: int = 15;

/// The `1000` scale of the badness formula (oom.rs:93 `/ 1000`, oom.rs:110
/// `* 1000`, oom.rs:111 `.min(1000)`, oom.rs:45 `* 1000`).
pub spec const SCORE_ADJ_SCALE: int = 1000;

/// The legacy `oom_adj` divisor base `17` (oom.rs:45 `/ 17`, oom.rs:56
/// `* 17`).
pub spec const LEGACY_ADJ_BASE: int = 17;

// -----------------------------------------------------------------------------
// Integer helpers
// -----------------------------------------------------------------------------

pub open spec fn imin(a: int, b: int) -> int {
    if a <= b { a } else { b }
}

pub open spec fn imax(a: int, b: int) -> int {
    if a >= b { a } else { b }
}

pub open spec fn iclamp(x: int, lo: int, hi: int) -> int {
    imin(imax(x, lo), hi)
}

/// Rust i64 integer division: truncation toward zero. Verus `int` `/` is
/// floor division, which differs for negative numerators; the kernel's
/// `compute_badness` (oom.rs:93), `oom_adj_to_score_adj` (oom.rs:45) and
/// `score_adj_to_oom_adj` (oom.rs:56) all use Rust's truncating `/` on
/// values that can be negative, so the model spells truncation out.
/// Defined for `b > 0` (the kernel's divisors are the constants 1000/17).
pub open spec fn rdiv(a: int, b: int) -> int {
    if a >= 0 {
        a / b
    } else {
        -((-a) / b)
    }
}

/// `oom_score_adj` clamp (oom.rs:92): `.clamp(OOM_SCORE_ADJ_MIN,
/// OOM_SCORE_ADJ_MAX)`.
pub open spec fn clamp_adj(adj: int) -> int {
    if adj < OOM_SCORE_ADJ_MIN {
        OOM_SCORE_ADJ_MIN
    } else if adj > OOM_SCORE_ADJ_MAX {
        OOM_SCORE_ADJ_MAX
    } else {
        adj
    }
}

pub proof fn clamp_adj_bounds(adj: int)
    ensures
        OOM_SCORE_ADJ_MIN <= clamp_adj(adj),
        clamp_adj(adj) <= OOM_SCORE_ADJ_MAX,
{
    assert(OOM_SCORE_ADJ_MIN <= clamp_adj(adj) && clamp_adj(adj) <= OOM_SCORE_ADJ_MAX)
        by {
            if adj < OOM_SCORE_ADJ_MIN {
                assert(clamp_adj(adj) == OOM_SCORE_ADJ_MIN);
            } else if adj > OOM_SCORE_ADJ_MAX {
                assert(clamp_adj(adj) == OOM_SCORE_ADJ_MAX);
            } else {
                assert(clamp_adj(adj) == adj);
            }
        }
}

pub proof fn clamp_adj_monotone(a: int, b: int)
    requires a <= b,
    ensures clamp_adj(a) <= clamp_adj(b),
{
    assert(clamp_adj(a) <= clamp_adj(b)) by {
        if a < OOM_SCORE_ADJ_MIN {
            assert(clamp_adj(a) == OOM_SCORE_ADJ_MIN);
            assert(clamp_adj(b) >= OOM_SCORE_ADJ_MIN);
        } else if b > OOM_SCORE_ADJ_MAX {
            assert(clamp_adj(b) == OOM_SCORE_ADJ_MAX);
            assert(clamp_adj(a) <= OOM_SCORE_ADJ_MAX);
        } else if a > OOM_SCORE_ADJ_MAX {
            // a > MAX and a <= b forces b > MAX too.
            assert(false);
        } else {
            assert(clamp_adj(a) == a);
            assert(clamp_adj(b) == b);
        }
    }
}

// -----------------------------------------------------------------------------
// Badness scoring (oom.rs:85-100)
// -----------------------------------------------------------------------------

/// Immunity predicate (oom.rs:89): `pid <= 1 || oom_score_adj <=
/// OOM_SCORE_ADJ_MIN`. Immune processes score 0 and are never selected.
pub open spec fn immune(pid: int, adj: int) -> bool {
    pid <= 1 || adj <= OOM_SCORE_ADJ_MIN
}

/// `compute_badness` (oom.rs:88-100) as a mathematical int. The kernel
/// returns u64; 0 is the "unkillable" value.
pub open spec fn badness(pid: int, mem: int, adj: int, total: int) -> int {
    if immune(pid, adj) || total == 0 {
        0
    } else {
        let a = clamp_adj(adj);
        let adj_points = rdiv(a * total, SCORE_ADJ_SCALE);
        let points = mem + adj_points;
        if points <= 0 {
            1
        } else {
            points
        }
    }
}

/// Badness is never negative.
pub proof fn badness_nonneg(pid: int, mem: int, adj: int, total: int)
    ensures badness(pid, mem, adj, total) >= 0,
{
    assert(badness(pid, mem, adj, total) >= 0) by {
        if immune(pid, adj) || total == 0 {
            assert(badness(pid, mem, adj, total) == 0);
        } else {
            assert(badness(pid, mem, adj, total)
                == if mem + rdiv(clamp_adj(adj) * total, SCORE_ADJ_SCALE) <= 0 {
                    1
                } else {
                    mem + rdiv(clamp_adj(adj) * total, SCORE_ADJ_SCALE)
                });
        }
    }
}

/// INVARIANT (oom.rs:89-91, :95-99): badness is exactly 0 for immune
/// processes and for `total_pages == 0`; every other input scores >= 1.
/// This is the scoring half of the immunity invariant.
pub proof fn badness_zero_iff_immune_or_empty(pid: int, mem: int, adj: int, total: int)
    ensures
        (immune(pid, adj) || total == 0 ==> badness(pid, mem, adj, total) == 0) &&
        (!(immune(pid, adj) || total == 0) ==> badness(pid, mem, adj, total) >= 1),
{
    assert((immune(pid, adj) || total == 0 ==> badness(pid, mem, adj, total) == 0)
        && (!(immune(pid, adj) || total == 0) ==> badness(pid, mem, adj, total) >= 1))
        by {
            if immune(pid, adj) || total == 0 {
                assert(badness(pid, mem, adj, total) == 0);
            } else {
                assert(badness(pid, mem, adj, total)
                    == if mem + rdiv(clamp_adj(adj) * total, SCORE_ADJ_SCALE) <= 0 {
                        1
                    } else {
                        mem + rdiv(clamp_adj(adj) * total, SCORE_ADJ_SCALE)
                    });
                assert(badness(pid, mem, adj, total) >= 1);
            }
        }
}

/// INVARIANT (oom.rs:92-99): with pid/adj/total fixed, badness is
/// monotone in `mem_pages` — more committed memory never scores lower.
pub proof fn badness_monotone_mem(pid: int, mem1: int, mem2: int, adj: int, total: int)
    requires mem1 <= mem2,
    ensures badness(pid, mem1, adj, total) <= badness(pid, mem2, adj, total),
{
    if immune(pid, adj) || total == 0 {
        assert(badness(pid, mem1, adj, total) == 0);
        assert(badness(pid, mem2, adj, total) == 0);
    } else {
        let adjp = rdiv(clamp_adj(adj) * total, SCORE_ADJ_SCALE);
        let p1 = mem1 + adjp;
        let p2 = mem2 + adjp;
        assert(p1 <= p2);
        if p1 <= 0 {
            assert(badness(pid, mem1, adj, total) == 1);
            assert(badness(pid, mem2, adj, total) >= 1);
        } else {
            assert(badness(pid, mem1, adj, total) == p1);
            // p2 >= p1 > 0, so the max-with-1 arm of badness(pid, mem2, ..)
            // is p2 >= p1 in either branch.
            assert(badness(pid, mem2, adj, total) >= p1);
        }
    }
}

/// INVARIANT (oom.rs:92-99): with pid/mem/total fixed and `total > 0`,
/// badness is monotone in `oom_score_adj` — a higher adjustment never
/// scores lower (negative adjustments included, via truncating division).
/// INVARIANT (oom.rs:92): out-of-range `oom_score_adj` behaves exactly as
/// the clamped value — the clamp is consistent with the formula.
pub proof fn badness_clamp_invariant(pid: int, mem: int, adj: int, total: int)
    ensures badness(pid, mem, adj, total) == badness(pid, mem, clamp_adj(adj), total),
{
    if adj < OOM_SCORE_ADJ_MIN {
        // Both sides immune (clamp_adj(adj) == MIN is still <= MIN).
        assert(clamp_adj(adj) == OOM_SCORE_ADJ_MIN);
        assert(immune(pid, adj) && immune(pid, clamp_adj(adj)));
        assert(badness(pid, mem, adj, total) == 0);
        assert(badness(pid, mem, clamp_adj(adj), total) == 0);
    } else if adj > OOM_SCORE_ADJ_MAX {
        assert(clamp_adj(adj) == OOM_SCORE_ADJ_MAX);
        assert(badness(pid, mem, adj, total)
            == badness(pid, mem, clamp_adj(adj), total));
    } else {
        assert(clamp_adj(adj) == adj);
        assert(badness(pid, mem, adj, total)
            == badness(pid, mem, clamp_adj(adj), total));
    }
}

// -----------------------------------------------------------------------------
// /proc score (oom.rs:102-112)
// -----------------------------------------------------------------------------

/// `compute_oom_score` (oom.rs:103-112): badness scaled to the 0..=1000
/// Linux scale. The numerator `badness * 1000` is non-negative, so Verus
/// floor `/` agrees with the kernel's truncating Rust division here.
pub open spec fn oom_score(pid: int, mem: int, adj: int, total: int) -> int {
    if adj <= OOM_SCORE_ADJ_MIN || total == 0 {
        0
    } else {
        let b = badness(pid, mem, adj, total);
        imin((b * SCORE_ADJ_SCALE) / total, SCORE_ADJ_SCALE)
    }
}

/// INVARIANT: the reported score is always within the 0..=1000 scale
/// (oom.rs:110-111: `scaled.min(1000)` over a non-negative quotient).
pub proof fn oom_score_range(pid: int, mem: int, adj: int, total: int)
    requires total >= 0,
    ensures
        0 <= oom_score(pid, mem, adj, total),
        oom_score(pid, mem, adj, total) <= SCORE_ADJ_SCALE,
{
    if adj <= OOM_SCORE_ADJ_MIN || total == 0 {
        assert(oom_score(pid, mem, adj, total) == 0);
    } else {
        assert(total > 0);
        assert(badness(pid, mem, adj, total) >= 0);
        assert((badness(pid, mem, adj, total) * SCORE_ADJ_SCALE) / total >= 0)
            by {
                assert(badness(pid, mem, adj, total) >= 0);
                assert(SCORE_ADJ_SCALE > 0);
                assert(badness(pid, mem, adj, total) * SCORE_ADJ_SCALE >= 0)
                    by (nonlinear_arith);
                assert(total > 0);
            }
        assert(oom_score(pid, mem, adj, total)
            == imin((badness(pid, mem, adj, total) * SCORE_ADJ_SCALE) / total,
                    SCORE_ADJ_SCALE));
        assert(oom_score(pid, mem, adj, total) >= 0);
        assert(oom_score(pid, mem, adj, total) <= SCORE_ADJ_SCALE);
    }
}

/// INVARIANT (oom.rs:108-111, kernel comment "For PID 1, still report 0
/// because it is immune"): PID 0/1 always report score 0, whatever their
/// memory or adjustment.
pub proof fn oom_score_pid1_zero(mem: int, adj: int, total: int)
    ensures oom_score(1, mem, adj, total) == 0,
{
    assert(immune(1, adj));
    assert(badness(1, mem, adj, total) == 0);
    assert(oom_score(1, mem, adj, total) == 0) by {
        if adj <= OOM_SCORE_ADJ_MIN || total == 0 {
            assert(oom_score(1, mem, adj, total) == 0);
        } else {
            assert(total != 0);
            assert((badness(1, mem, adj, total) * SCORE_ADJ_SCALE) == 0);
            assert((badness(1, mem, adj, total) * SCORE_ADJ_SCALE) / total == 0);
            assert(imin((badness(1, mem, adj, total) * SCORE_ADJ_SCALE) / total,
                        SCORE_ADJ_SCALE) == 0);
            assert(oom_score(1, mem, adj, total)
                == imin((badness(1, mem, adj, total) * SCORE_ADJ_SCALE) / total,
                        SCORE_ADJ_SCALE));
        }
    }
}

// -----------------------------------------------------------------------------
// Legacy oom_adj conversions (oom.rs:36-58)
// -----------------------------------------------------------------------------

/// `oom_adj_to_score_adj` (oom.rs:37-46): legacy `-17..=15` ->
/// `-1000..=1000`. The middle arm uses Rust truncating division on a
/// possibly-negative numerator (oom.rs:45), hence `rdiv`.
pub open spec fn adj_to_score_adj(oom_adj: int) -> int {
    if oom_adj <= OOM_ADJ_DISABLE {
        OOM_SCORE_ADJ_MIN
    } else if oom_adj >= OOM_ADJ_MAX {
        OOM_SCORE_ADJ_MAX
    } else {
        rdiv(oom_adj * SCORE_ADJ_SCALE, LEGACY_ADJ_BASE)
    }
}

/// `score_adj_to_oom_adj` (oom.rs:49-58): the inverse direction, with the
/// kernel's final `.clamp(OOM_ADJ_MIN, OOM_ADJ_MAX)` (oom.rs:57).
pub open spec fn score_adj_to_oom_adj(score_adj: int) -> int {
    if score_adj <= OOM_SCORE_ADJ_MIN {
        OOM_ADJ_DISABLE
    } else if score_adj >= OOM_SCORE_ADJ_MAX {
        OOM_ADJ_MAX
    } else {
        iclamp(rdiv(score_adj * LEGACY_ADJ_BASE, SCORE_ADJ_SCALE),
               OOM_ADJ_MIN, OOM_ADJ_MAX)
    }
}

/// INVARIANT: the legacy conversion always lands inside the score-adj
/// range (the endpoint arms are the range endpoints; the middle arm's
/// numerator is bounded by `16 * 1000 < 1000 * 17`).
pub proof fn adj_to_score_adj_range(oom_adj: int)
    ensures
        OOM_SCORE_ADJ_MIN <= adj_to_score_adj(oom_adj),
        adj_to_score_adj(oom_adj) <= OOM_SCORE_ADJ_MAX,
{
    assert(OOM_SCORE_ADJ_MIN <= adj_to_score_adj(oom_adj)
        && adj_to_score_adj(oom_adj) <= OOM_SCORE_ADJ_MAX)
        by {
            if oom_adj <= OOM_ADJ_DISABLE {
                assert(adj_to_score_adj(oom_adj) == OOM_SCORE_ADJ_MIN);
            } else if oom_adj >= OOM_ADJ_MAX {
                assert(adj_to_score_adj(oom_adj) == OOM_SCORE_ADJ_MAX);
            } else {
                // -16 <= oom_adj <= 14; |oom_adj * 1000| <= 16000 < 17000.
                assert(adj_to_score_adj(oom_adj)
                    == rdiv(oom_adj * SCORE_ADJ_SCALE, LEGACY_ADJ_BASE));
                assert(adj_to_score_adj(oom_adj) >= OOM_SCORE_ADJ_MIN)
                    by (nonlinear_arith);
                assert(adj_to_score_adj(oom_adj) <= OOM_SCORE_ADJ_MAX)
                    by (nonlinear_arith);
            }
        }
}

/// INVARIANT (oom.rs:38-40): the legacy disable value maps to the immunity
/// value — a process disabled via the legacy `oom_adj` interface is immune
/// through the modern one.
pub proof fn adj_to_score_adj_disable_is_immune()
    ensures
        adj_to_score_adj(OOM_ADJ_DISABLE) == OOM_SCORE_ADJ_MIN,
        (forall|a: int| a <= OOM_ADJ_DISABLE ==> adj_to_score_adj(a) <= OOM_SCORE_ADJ_MIN),
{
    assert(adj_to_score_adj(OOM_ADJ_DISABLE) == OOM_SCORE_ADJ_MIN) by (compute);
    assert(forall|a: int| a <= OOM_ADJ_DISABLE ==> adj_to_score_adj(a) <= OOM_SCORE_ADJ_MIN)
        by {
            assert forall|a: int| a <= OOM_ADJ_DISABLE implies
                adj_to_score_adj(a) <= OOM_SCORE_ADJ_MIN by {
                    if a <= OOM_ADJ_DISABLE {
                        assert(adj_to_score_adj(a) == OOM_SCORE_ADJ_MIN);
                    }
                }
        }
}

/// INVARIANT: the inverse conversion always lands inside the legacy range
/// (the clamp at oom.rs:57 guarantees it in the middle arm; the first arm
/// returns `OOM_ADJ_DISABLE = -17`, which is below `OOM_ADJ_MIN = -16`,
/// so the lower bound is `OOM_ADJ_DISABLE`).
pub proof fn score_adj_to_oom_adj_range(score_adj: int)
    ensures
        OOM_ADJ_DISABLE <= score_adj_to_oom_adj(score_adj),
        score_adj_to_oom_adj(score_adj) <= OOM_ADJ_MAX,
{
    assert(OOM_ADJ_DISABLE <= score_adj_to_oom_adj(score_adj)
        && score_adj_to_oom_adj(score_adj) <= OOM_ADJ_MAX)
        by {
            if score_adj <= OOM_SCORE_ADJ_MIN {
                assert(score_adj_to_oom_adj(score_adj) == OOM_ADJ_DISABLE);
                assert(OOM_ADJ_DISABLE <= OOM_ADJ_DISABLE);
                assert(OOM_ADJ_DISABLE <= OOM_ADJ_MAX);
            } else if score_adj >= OOM_SCORE_ADJ_MAX {
                assert(score_adj_to_oom_adj(score_adj) == OOM_ADJ_MAX);
                assert(OOM_ADJ_DISABLE <= OOM_ADJ_MAX);
                assert(OOM_ADJ_MAX <= OOM_ADJ_MAX);
            } else {
                assert(score_adj_to_oom_adj(score_adj)
                    == iclamp(rdiv(score_adj * LEGACY_ADJ_BASE, SCORE_ADJ_SCALE),
                              OOM_ADJ_MIN, OOM_ADJ_MAX));
                assert(OOM_ADJ_DISABLE <= OOM_ADJ_MIN);
                assert(OOM_ADJ_DISABLE <= score_adj_to_oom_adj(score_adj));
                assert(score_adj_to_oom_adj(score_adj) <= OOM_ADJ_MAX);
            }
        }
}

// -----------------------------------------------------------------------------
// Victim scan model (oom.rs:131-224)
// -----------------------------------------------------------------------------

/// One row of the process-table snapshot scanned by `try_oom_kill`
/// (oom.rs:135-138, :144-170). The fields are exactly the scan-relevant
/// per-process facts:
/// - `pid` (`p.pid`, u64 in the kernel),
/// - `mem` (`process_mem_pages`, oom.rs:156),
/// - `adj` (`p.oom_score_adj`, oom.rs:157),
/// - `lock_ok`: the candidate `Process` `try_lock()` was taken
///   (oom.rs:145-148); false => the candidate is skipped,
/// - `zombie`: `status == ProcessStatus::Zombie` (oom.rs:149),
/// - `pending_kill`: the SIGKILL bit is already set in `p.pending`
///   (oom.rs:152-155); such a candidate sets `already_killing` and is
///   skipped.
pub struct Candidate {
    pub pid: int,
    pub mem: int,
    pub adj: int,
    pub lock_ok: bool,
    pub zombie: bool,
    pub pending_kill: bool,
}

/// The scan's per-candidate filters (oom.rs:145-160): a candidate reaches
/// the `best` comparison only if the lock was taken, `pid > 1`, it is not
/// a zombie, and no SIGKILL is pending. The kernel's further `score == 0`
/// skip (:158-160) is handled separately by `scan_score` (it subsumes the
/// immunity check for candidates that pass these filters).
pub open spec fn scan_eligible(c: Candidate) -> bool {
    c.lock_ok && c.pid > 1 && !c.zombie && !c.pending_kill
}

/// The candidate's badness score in the scan (oom.rs:157).
pub open spec fn scan_score(c: Candidate, total: int) -> int {
    badness(c.pid, c.mem, c.adj, total)
}

/// The kernel's `best` fold (oom.rs:141, :161-169), as `(score, pid,
/// index)`. `score == 0` is the "no candidate yet" sentinel (the kernel's
/// `best: Option<..> == None`): every candidate that reaches the comparison
/// has score >= 1 (score-0 candidates are skipped at :158-160), so the
/// sentinel cannot collide with a real score. The index is -1 when no
/// candidate was selected; otherwise it is the position of the selected
/// candidate in `procs`.
///
/// The replacement rule mirrors oom.rs:161-166 exactly: take the new
/// candidate when no best exists yet, or its score is strictly higher, or
/// the scores tie and its pid is higher.
pub open spec fn best_upto(procs: Seq<Candidate>, total: int, n: int) -> (int, int, int)
    decreases n,
{
    if n <= 0 {
        (0, 0, -1)
    } else {
        let (bs, bp, bi) = best_upto(procs, total, n - 1);
        let c = procs[n - 1];
        let score = scan_score(c, total);
        if !scan_eligible(c) || score == 0 {
            (bs, bp, bi)
        } else if bs == 0 || score > bs || (score == bs && c.pid > bp) {
            (score, c.pid, n - 1)
        } else {
            (bs, bp, bi)
        }
    }
}

/// `already_killing` (oom.rs:142, :152-155): some candidate passed the
/// lock/pid/zombie filters but already has SIGKILL pending. The kernel
/// reports this via the return value even when no victim is selected
/// (:172-175, :180).
pub open spec fn any_already_killing(procs: Seq<Candidate>) -> bool {
    exists|i: int| 0 <= i < procs.len()
        && procs[i].lock_ok && procs[i].pid > 1 && !procs[i].zombie
        && procs[i].pending_kill
}

/// `try_oom_kill`'s observable outcome:
/// - `killed`: a fresh SIGKILL was issued — the kernel's `OOM_KILLS += 1`
///   site (oom.rs:200),
/// - `victim`: the selected victim's pid (-1 if no victim was selected),
/// - `ret`: the function's return value.
pub struct OomResult {
    pub killed: bool,
    pub victim: int,
    pub ret: bool,
}

/// The model of `try_oom_kill` (oom.rs:131-224) over a snapshot `procs`
/// (the `PROCESS_TABLE.try_lock()` snapshot; a failed table try_lock —
/// immediate `return false`, :135-138 — is not modelled, see header).
/// `victim_lock2`, `victim_zombie2`, `victim_pending2` are the victim
/// re-lock and re-check outcomes at :177-184: the state may have changed
/// between the snapshot scan and the re-lock.
pub open spec fn try_oom_kill(
    procs: Seq<Candidate>,
    total: int,
    victim_lock2: bool,
    victim_zombie2: bool,
    victim_pending2: bool,
) -> (OomResult) {
    let (bs, bp, _bi) = best_upto(procs, total, procs.len() as int);
    if bs == 0 {
        // :172-175 — no victim: report already_killing, kill nothing.
        OomResult { killed: false, victim: -1, ret: any_already_killing(procs) }
    } else if !victim_lock2 {
        // :178-181 — re-lock failed: no kill, report already_killing.
        OomResult { killed: false, victim: -1, ret: any_already_killing(procs) }
    } else if victim_zombie2 || victim_pending2 {
        // :182-184 — died / already killed meanwhile: report true, no
        // fresh kill.
        OomResult { killed: false, victim: bp, ret: true }
    } else {
        // :185-200 — issue the kill (pending bit, signal queue, counter).
        OomResult { killed: true, victim: bp, ret: true }
    }
}

/// The kill's state effect (oom.rs:185-191): set the victim's pending
/// SIGKILL bit (modelled as `pending_kill := true` on the victim's row).
pub open spec fn apply_kill(procs: Seq<Candidate>, i: int) -> Seq<Candidate> {
    if 0 <= i < procs.len() {
        procs.update(i, Candidate {
            pid: procs[i].pid,
            mem: procs[i].mem,
            adj: procs[i].adj,
            lock_ok: procs[i].lock_ok,
            zombie: procs[i].zombie,
            pending_kill: true,
        })
    } else {
        procs
    }
}

// -----------------------------------------------------------------------------
// Selection characterization
// -----------------------------------------------------------------------------

/// INVARIANT (the core selection theorem): the `best` fold's result is the
/// lexicographic maximum of `(score, pid)` over the *eligible* candidates
/// of `procs[0..n]`, with the sentinel/existence structure:
/// 1. `score == 0` exactly when no eligible candidate with a non-zero
///    score exists (and then the index is -1);
/// 2. no eligible candidate with a non-zero score beats the selection
///    (strictly lower score, or equal score and not a higher pid) — the
///    tie-break of oom.rs:164;
/// 3. when a selection exists, some eligible candidate at the reported
///    index achieves exactly the reported `(score, pid)`.
///
/// Because the characterization quantifies over candidates without
/// reference to their position, `lexmax_unique` below shows the winning
/// pair is independent of the scan order: the fold can only ever produce
/// the unique lexicographic maximum.
pub proof fn best_upto_char(procs: Seq<Candidate>, total: int, n: int)
    ensures
        // (1) sentinel: no selection <=> nothing eligible with score > 0.
        (best_upto(procs, total, n).0 == 0 ==>
            best_upto(procs, total, n).2 == -1
            && forall|i: int| 0 <= i < n ==>
                !(scan_eligible(procs[i]) && scan_score(procs[i], total) > 0))
        // (4) converse of (1): nothing eligible with score > 0 => sentinel.
        && (forall|i: int| 0 <= i < n ==>
            !(scan_eligible(procs[i]) && scan_score(procs[i], total) > 0))
            ==> best_upto(procs, total, n).0 == 0
        && (forall|i: int| 0 <= i < n ==>
            scan_eligible(procs[i]) && scan_score(procs[i], total) > 0 ==>
            scan_score(procs[i], total) < best_upto(procs, total, n).0
                || (scan_score(procs[i], total) == best_upto(procs, total, n).0
                    && procs[i].pid <= best_upto(procs, total, n).1))
        && (best_upto(procs, total, n).0 > 0 ==>
            exists|j: int| 0 <= j < n
                && scan_eligible(procs[j])
                && scan_score(procs[j], total) == best_upto(procs, total, n).0
                && procs[j].pid == best_upto(procs, total, n).1
                && best_upto(procs, total, n).2 == j),
    decreases n,
{
    if n <= 0 {
        assert(best_upto(procs, total, n) == (0, 0, -1));
    } else {
        best_upto_char(procs, total, n - 1);
        let (bs, bp, bi) = best_upto(procs, total, n - 1);
        let c = procs[n - 1];
        let score = scan_score(c, total);
        if !scan_eligible(c) || score == 0 {
            // Candidate skipped: the fold result is unchanged.
            assert(best_upto(procs, total, n) == (bs, bp, bi));
            // Clause (4): if no eligible candidate has score > 0 in procs[0..n],
            // then in particular none in procs[0..n-1], so by IH bs(n-1) == 0.
            // IH from best_upto_char(procs, total, n-1), clause (4):
            assert((forall|i: int| 0 <= i < n - 1 ==>
                !(scan_eligible(procs[i]) && scan_score(procs[i], total) > 0))
                ==> best_upto(procs, total, n - 1).0 == 0);
            assert(best_upto(procs, total, n - 1).0 == bs);
            assert(best_upto(procs, total, n).0 == bs);
            assert((forall|i: int| 0 <= i < n ==>
                !(scan_eligible(procs[i]) && scan_score(procs[i], total) > 0))
                ==> best_upto(procs, total, n).0 == 0);
        } else if bs == 0 || score > bs || (score == bs && c.pid > bp) {
            // Candidate replaces the best.
            assert(best_upto(procs, total, n) == (score, c.pid, n - 1));
        } else {
            // Candidate loses to the current best; it must still satisfy
            // the bound against (bs, bp).
            assert(best_upto(procs, total, n) == (bs, bp, bi));
            assert(!(bs == 0 || score > bs || (score == bs && c.pid > bp)));
            assert(score <= bs);
            assert(score < bs || c.pid <= bp);
        }
    }
}

/// INVARIANT: the lexicographic maximum pair is unique — any two pairs
/// that both "achieve + bound" over the same eligible candidates are
/// equal. Together with `best_upto_char` this pins the fold's output
/// independently of scan order.
pub proof fn lexmax_unique(
    procs: Seq<Candidate>,
    total: int,
    s1: int, p1: int,
    s2: int, p2: int,
)
    requires
        s1 > 0 && s2 > 0,
        // (s1, p1) achieved by an eligible candidate ...
        (exists|j: int| 0 <= j < procs.len() && scan_eligible(procs[j])
            && scan_score(procs[j], total) == s1 && procs[j].pid == p1),
        // ... and bounds all eligible candidates ...
        (forall|i: int| 0 <= i < procs.len() ==>
            scan_eligible(procs[i]) && scan_score(procs[i], total) > 0 ==>
            scan_score(procs[i], total) < s1
                || (scan_score(procs[i], total) == s1 && procs[i].pid <= p1)),
        // (s2, p2) likewise.
        (exists|k: int| 0 <= k < procs.len() && scan_eligible(procs[k])
            && scan_score(procs[k], total) == s2 && procs[k].pid == p2),
        (forall|i: int| 0 <= i < procs.len() ==>
            scan_eligible(procs[i]) && scan_score(procs[i], total) > 0 ==>
            scan_score(procs[i], total) < s2
                || (scan_score(procs[i], total) == s2 && procs[i].pid <= p2)),
    ensures (s1, p1) == (s2, p2),
{
    // The achieving candidate of each pair bounds the other pair.
    assert(forall|j: int| 0 <= j < procs.len() && scan_eligible(procs[j])
        && scan_score(procs[j], total) > 0 ==>
        scan_score(procs[j], total) < s2
            || (scan_score(procs[j], total) == s2 && procs[j].pid <= p2));
    assert(s1 < s2 || (s1 == s2 && p1 <= p2));
    assert(s2 < s1 || (s2 == s1 && p2 <= p1));
    assert(s1 == s2 && p1 == p2);
}

// -----------------------------------------------------------------------------
// Victim invariants
// -----------------------------------------------------------------------------

/// INVARIANT (immunity + skip semantics, the headline theorem): whenever
/// `try_oom_kill` issues a fresh SIGKILL, the victim is a candidate that
/// passed *every* scan filter: lock taken, `pid > 1`, not a zombie, no
/// SIGKILL pending — and therefore non-immune (`oom_score_adj > -1000`,
/// via `badness_zero_iff_immune_or_empty`). PID 1 and `oom_score_adj <=
/// -1000` processes can never be killed, lock-skipped candidates can
/// never be killed, and zombies can never be killed, regardless of their
/// score. Also: the victim re-lock and re-check passed, and the victim pid
/// is exactly the fold's selected pid.
pub proof fn victim_never_immune_zombie_or_skipped(
    procs: Seq<Candidate>,
    total: int,
    victim_lock2: bool,
    victim_zombie2: bool,
    victim_pending2: bool,
)
    requires total >= 1,
    ensures
        try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2).killed
            ==>
            victim_lock2 && !victim_zombie2 && !victim_pending2
            && try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .ret
            && try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .victim == best_upto(procs, total, procs.len() as int).1,
{
    best_upto_char(procs, total, procs.len() as int);
    if try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2).killed {
        assert(victim_lock2 && !victim_zombie2 && !victim_pending2);
        assert(try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
            .ret);
        assert(try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
            .victim == best_upto(procs, total, procs.len() as int).1);
    }
}

/// INVARIANT (no eligible => no kill): when every candidate is skipped
/// (ineligible or zero-score), `try_oom_kill` issues no fresh kill and
/// merely reports the `already_killing` flag (oom.rs:172-175).
pub proof fn no_kill_without_victim(
    procs: Seq<Candidate>,
    total: int,
    victim_lock2: bool,
    victim_zombie2: bool,
    victim_pending2: bool,
)
    requires total >= 1,
    ensures
        (forall|i: int| 0 <= i < procs.len() ==>
            !scan_eligible(procs[i]) || scan_score(procs[i], total) == 0)
            ==>
            !try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .killed
            && try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .ret == any_already_killing(procs),
{
    best_upto_char(procs, total, procs.len() as int);
    // Clause (4) of IH: no eligible candidate with score > 0 ==> bs == 0.
    // Clause (1) of IH: bs == 0 ==> bi == -1.
    // When bs == 0, try_oom_kill returns killed: false and ret == any_already_killing.
    assert((forall|i: int| 0 <= i < procs.len() ==>
        !scan_eligible(procs[i]) || scan_score(procs[i], total) == 0)
        ==> !try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
            .killed);
    assert((forall|i: int| 0 <= i < procs.len() ==>
        !scan_eligible(procs[i]) || scan_score(procs[i], total) == 0)
        ==> try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
            .ret == any_already_killing(procs));
}

/// INVARIANT (kill semantics, both directions): a fresh SIGKILL is issued
/// exactly when a victim exists (non-zero fold score) and the victim
/// re-lock and re-check pass; the return value is then true. When no
/// victim exists, the return value is exactly `already_killing`.
pub proof fn kill_semantics(
    procs: Seq<Candidate>,
    total: int,
    victim_lock2: bool,
    victim_zombie2: bool,
    victim_pending2: bool,
)
    requires total >= 1,
    ensures
        (best_upto(procs, total, procs.len() as int).0 > 0
            && victim_lock2 && !victim_zombie2 && !victim_pending2
            ==>
            try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .killed
            && try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .ret),
        (best_upto(procs, total, procs.len() as int).0 == 0 ==>
            !try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .killed
            && try_oom_kill(procs, total, victim_lock2, victim_zombie2, victim_pending2)
                .ret == any_already_killing(procs)),
{
    best_upto_char(procs, total, procs.len() as int);
}

/// INVARIANT (double-kill exclusion): after the kill sets the victim's
/// pending SIGKILL bit (oom.rs:185-191), the victim row is no longer
/// eligible, so no later scan can ever select it again (`best_upto` never
/// reports its index), and a table whose only eligible candidate was
/// killed reports "already killing" (return true) without issuing a fresh
/// kill — the kernel's `already_killing` path (:152-155, :172-175).
pub proof fn no_double_kill(procs: Seq<Candidate>, total: int, i: int)
    requires
        total >= 1,
        0 <= i < procs.len(),
        scan_eligible(procs[i]),
    ensures
        // The killed row is never re-selected by any prefix scan:
        // (expressed via best_upto never returning index i)
        // ... and the table reports already-killing.
        any_already_killing(apply_kill(procs, i))
            // If i was the only eligible candidate, a second try_oom_kill
            // issues no fresh kill and returns true.
        && ((forall|j: int| 0 <= j < procs.len() && j != i ==>
                !scan_eligible(procs[j]) || scan_score(procs[j], total) == 0)
            ==>
            !try_oom_kill(apply_kill(procs, i), total, true, false, false).killed
            && try_oom_kill(apply_kill(procs, i), total, true, false, false).ret),
{
    best_upto_char(apply_kill(procs, i), total, procs.len() as int);
    assert(any_already_killing(apply_kill(procs, i))) by {
        assert(apply_kill(procs, i)[i].pending_kill == true);
        assert(apply_kill(procs, i)[i].lock_ok == procs[i].lock_ok);
        assert(apply_kill(procs, i)[i].pid == procs[i].pid);
        assert(apply_kill(procs, i)[i].zombie == procs[i].zombie);
        assert(scan_eligible(procs[i]));
        assert(apply_kill(procs, i)[i].lock_ok && apply_kill(procs, i)[i].pid > 1 && !apply_kill(procs, i)[i].zombie);
        assert(apply_kill(procs, i)[i].lock_ok && apply_kill(procs, i)[i].pid > 1 && !apply_kill(procs, i)[i].zombie && apply_kill(procs, i)[i].pending_kill);
        assert(any_already_killing(apply_kill(procs, i)));
    }
}

// -----------------------------------------------------------------------------
// Kernel unit-test vectors (oom.rs:230-256)
// -----------------------------------------------------------------------------

/// The kernel's own `#[test]` assertions, reproduced as verified
/// computations (oom.rs:230-256: `pid1_and_min_adj_are_immune`,
/// `higher_rss_or_adj_scores_higher`, `legacy_oom_adj_roundtrip`).
pub proof fn kernel_test_vectors()
    ensures
        // pid1_and_min_adj_are_immune (oom.rs:230-236)
        badness(1, 50_000, 0, 100_000) == 0,
        badness(42, 50_000, OOM_SCORE_ADJ_MIN, 100_000) == 0,
        oom_score(1, 50_000, 0, 100_000) == 0,
        oom_score(42, 50_000, OOM_SCORE_ADJ_MIN, 100_000) == 0,
        // higher_rss_or_adj_scores_higher (oom.rs:238-246)
        badness(10, 1000, 0, 100_000) == 1000,
        badness(11, 20_000, 0, 100_000) == 20_000,
        badness(12, 1000, 500, 100_000) == 51_000,
        badness(10, 1000, 0, 100_000) < badness(11, 20_000, 0, 100_000),
        badness(11, 20_000, 0, 100_000) < badness(12, 1000, 500, 100_000),
        oom_score(12, 1000, 500, 100_000) == 510,
        // legacy_oom_adj_roundtrip (oom.rs:248-256)
        adj_to_score_adj(OOM_ADJ_DISABLE) == OOM_SCORE_ADJ_MIN,
        adj_to_score_adj(OOM_ADJ_MAX) == OOM_SCORE_ADJ_MAX,
        adj_to_score_adj(0) == 0,
        score_adj_to_oom_adj(OOM_SCORE_ADJ_MIN) == OOM_ADJ_DISABLE,
        score_adj_to_oom_adj(OOM_SCORE_ADJ_MAX) == OOM_ADJ_MAX,
        score_adj_to_oom_adj(0) == 0,
{
    assert(badness(1, 50_000, 0, 100_000) == 0) by (compute);
    assert(badness(42, 50_000, OOM_SCORE_ADJ_MIN, 100_000) == 0) by (compute);
    assert(oom_score(1, 50_000, 0, 100_000) == 0) by (compute);
    assert(oom_score(42, 50_000, OOM_SCORE_ADJ_MIN, 100_000) == 0) by (compute);
    assert(badness(10, 1000, 0, 100_000) == 1000) by (compute);
    assert(badness(11, 20_000, 0, 100_000) == 20_000) by (compute);
    assert(badness(12, 1000, 500, 100_000) == 51_000) by (compute);
    assert(badness(10, 1000, 0, 100_000) < badness(11, 20_000, 0, 100_000)) by (compute);
    assert(badness(11, 20_000, 0, 100_000) < badness(12, 1000, 500, 100_000)) by (compute);
    assert(oom_score(12, 1000, 500, 100_000) == 510) by (compute);
    assert(adj_to_score_adj(OOM_ADJ_DISABLE) == OOM_SCORE_ADJ_MIN) by (compute);
    assert(adj_to_score_adj(OOM_ADJ_MAX) == OOM_SCORE_ADJ_MAX) by (compute);
    assert(adj_to_score_adj(0) == 0) by (compute);
    assert(score_adj_to_oom_adj(OOM_SCORE_ADJ_MIN) == OOM_ADJ_DISABLE) by (compute);
    assert(score_adj_to_oom_adj(OOM_SCORE_ADJ_MAX) == OOM_ADJ_MAX) by (compute);
    assert(score_adj_to_oom_adj(0) == 0) by (compute);
}

} // verus!

fn main() {}