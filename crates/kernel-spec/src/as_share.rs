//! AS_SHARES address-space ownership: the CLONE_VM|CLONE_VFORK sharing
//! protocol of `share_address_space` / `claim_address_space`
//! (memory/space.rs) and its callers (`Process::drop`, the deferred-destroy
//! queue, the exec tail); see artifacts/oom-fixes/FORK-COST.md.
//!
//! Standalone abstract model (AGENTS.md §13: not compiled or linked against
//! the kernel). A root is one PML4 physical address. `reg` is AS_SHARES as
//! the kernel stores it (pml4 -> share count, absent = no entry); `owners`
//! is the semantic truth it only counts: the set of Process owner tokens.
//! One owner exists before any share; each successful share adds one; every
//! claim removes the caller's own. `pending` is a last claim whose teardown
//! is owed (DEFERRED_DESTROY's stored `owns_destroy` decision, or the exec
//! tail's immediate destroy); `torn` is the freed PML4. Ghost
//! `shares`/`claims` histories make P1 a conservation identity.
//!
//! Not modelled: concurrency (the AS_SHARES SpinLock, the mm-WRITE
//! exclusion between the fork share path and the exec-tail claim, Process
//! reference counting), address reuse/epochs, TLB, real frame teardown and
//! liveness. Operations are atomic state transitions.

use vstd::prelude::*;

verus! {

/// AS_SHARES slots (space.rs:518 `const AS_SHARE_SLOTS: usize = 64;`).
pub spec const AS_SHARE_SLOTS: int = 64;

pub struct State {
    /// AS_SHARES: pml4 -> stored share count. Present entries are >= 1
    /// (space.rs:507: "shares 0 is never stored"); absent = no entry.
    pub reg: Map<int, int>,
    /// Owner tokens (Process ids) per used root. The key survives the last
    /// claim (empty set) so the ghost histories stay addressable.
    pub owners: Map<int, Set<int>>,
    /// Roots whose last owner claimed: teardown owed.
    pub pending: Set<int>,
    /// Roots whose PML4 was torn down.
    pub torn: Set<int>,
    /// Ghost history: successful shares per root.
    pub shares: Map<int, int>,
    /// Ghost history: claims that removed an owner per root.
    pub claims: Map<int, int>,
}

// ── Derived views ──────────────────────────────────────────────────────

pub open spec fn tokens(s: State, a: int) -> Set<int> {
    if s.owners.dom().contains(a) { s.owners[a] } else { Set::empty() }
}

pub open spec fn ocount(s: State, a: int) -> nat { tokens(s, a).len() }

/// Lookup with a 0 default: the ghost counters are absent before a create.
pub open spec fn mcount(m: Map<int, int>, k: int) -> int {
    if m.dom().contains(k) { m[k] } else { 0 }
}

pub open spec fn nshares(s: State, a: int) -> int { mcount(s.shares, a) }

pub open spec fn nclaims(s: State, a: int) -> int { mcount(s.claims, a) }

/// The root has a registry/owner history (it was created).
pub open spec fn used(s: State, a: int) -> bool { s.owners.dom().contains(a) }

/// The address space still exists: not last-claimed, not torn down.
pub open spec fn alive(s: State, a: int) -> bool {
    used(s, a) && !s.pending.contains(a) && !s.torn.contains(a)
}

/// Some Process still names this CR3 (the exec tail's `cr3_shared` scan).
pub open spec fn names_cr3(s: State, a: int) -> bool { ocount(s, a) >= 1 }

// ── Invariants ─────────────────────────────────────────────────────────

/// The registry entry is exactly the owner count when present; an absent
/// entry on a live root means exactly one owner (space.rs:503-507).
pub open spec fn reg_sound(s: State) -> bool {
    &&& forall|a: int| #[trigger] s.reg.dom().contains(a) ==>
            alive(s, a) && s.reg[a] >= 1 && s.reg[a] == ocount(s, a)
    &&& forall|a: int| #[trigger] alive(s, a) && !s.reg.dom().contains(a) ==>
            ocount(s, a) == 1
}

/// Owner ledger: every owner token is the initial owner or a successful
/// share, and every claim consumed exactly one token (P1), so the count is
/// never negative (P4).
pub open spec fn ledger(s: State) -> bool {
    forall|a: int| #[trigger] used(s, a) ==>
        s.shares.dom().contains(a) && s.claims.dom().contains(a)
        && ocount(s, a) == 1 + s.shares[a] - s.claims[a]
}

/// Lifecycle: a root is live, awaiting teardown, or torn down -- never two.
pub open spec fn lifecycle(s: State) -> bool {
    &&& forall|a: int| #[trigger] s.pending.contains(a) ==>
            used(s, a) && !s.torn.contains(a) && ocount(s, a) == 0
            && !s.reg.dom().contains(a)
    &&& forall|a: int| #[trigger] s.torn.contains(a) ==>
            used(s, a) && !s.pending.contains(a) && ocount(s, a) == 0
            && !s.reg.dom().contains(a)
    &&& forall|a: int| #[trigger] alive(s, a) ==> ocount(s, a) >= 1
}

pub open spec fn wf(s: State) -> bool {
    reg_sound(s) && ledger(s) && lifecycle(s)
}

// ── Operations (the kernel's AS_SHARES protocol) ───────────────────────

/// space.rs:533-555 `share_address_space`: the caller is an owner of a live
/// root; the registry fails (state unchanged) when it is full.
pub open spec fn share_pre(s: State, a: int, p: int) -> bool {
    alive(s, a) && !tokens(s, a).contains(p)
        && (s.reg.dom().contains(a) || s.reg.dom().len() < AS_SHARE_SLOTS)
}

pub open spec fn share(s: State, a: int, p: int) -> State {
    if share_pre(s, a, p) {
        State {
            reg: if s.reg.dom().contains(a) {
                s.reg.insert(a, s.reg[a] + 1)
            } else {
                s.reg.insert(a, 2)
            },
            owners: s.owners.insert(a, tokens(s, a).insert(p)),
            pending: s.pending,
            torn: s.torn,
            shares: s.shares.insert(a, nshares(s, a) + 1),
            claims: s.claims,
        }
    } else {
        s
    }
}

/// The caller owns the root and claims exactly once.
pub open spec fn claim_pre(s: State, a: int, p: int) -> bool {
    tokens(s, a).contains(p)
}

/// This claim empties the root: the kernel's claim returned true and the
/// caller is the single destroyer.
pub open spec fn claim_last(s: State, a: int, p: int) -> bool {
    claim_pre(s, a, p) && ocount(s, a) == 1
}

/// space.rs:560-576 `claim_address_space`.
pub open spec fn claim(s: State, a: int, p: int) -> State {
    if claim_pre(s, a, p) {
        if ocount(s, a) == 1 {
            State {
                reg: s.reg.remove(a),
                owners: s.owners.insert(a, tokens(s, a).remove(p)),
                pending: s.pending.insert(a),
                torn: s.torn,
                shares: s.shares,
                claims: s.claims.insert(a, nclaims(s, a) + 1),
            }
        } else {
            State {
                reg: s.reg.insert(a, s.reg[a] - 1),
                owners: s.owners.insert(a, tokens(s, a).remove(p)),
                pending: s.pending,
                torn: s.torn,
                shares: s.shares,
                claims: s.claims.insert(a, nclaims(s, a) + 1),
            }
        }
    } else {
        s
    }
}

/// The teardown a last claim authorized (the drain's `owns_destroy`).
pub open spec fn destroy_pre(s: State, a: int) -> bool { s.pending.contains(a) }

pub open spec fn destroy(s: State, a: int) -> State {
    if destroy_pre(s, a) {
        State {
            reg: s.reg,
            owners: s.owners,
            pending: s.pending.remove(a),
            torn: s.torn.insert(a),
            shares: s.shares,
            claims: s.claims,
        }
    } else {
        s
    }
}

/// `Process::drop` direct path / `destroy_address_space_with_vmas`
/// (space.rs:1192-1203): claim, then destroy iff last.
pub open spec fn drop_path(s: State, a: int, p: int) -> State {
    let s1 = claim(s, a, p);
    if claim_last(s, a, p) { destroy(s1, a) } else { s1 }
}

/// The exec tail (proc.rs:2177-2230), atomic under the shared mm WRITE:
/// claim, then destroy iff last and no Process still names the CR3.
pub open spec fn exec_tail(s: State, a: int, p: int) -> State {
    let s1 = claim(s, a, p);
    if claim_last(s, a, p) && !names_cr3(s1, a) { destroy(s1, a) } else { s1 }
}

// ── Initial / new roots ───────────────────────────────────────────────

/// A live root with one Process owner and no registry entry.
pub open spec fn initial(a: int, p: int) -> State {
    State {
        reg: Map::empty(),
        owners: Map::empty().insert(a, Set::empty().insert(p)),
        pending: Set::empty(),
        torn: Set::empty(),
        shares: Map::empty().insert(a, 0),
        claims: Map::empty().insert(a, 0),
    }
}

pub open spec fn create_pre(s: State, a: int) -> bool { !used(s, a) }

/// A new address space at a never-used address (recycling a torn address
/// is out of scope: epochs are not modelled).
pub open spec fn create(s: State, a: int, p: int) -> State {
    if create_pre(s, a) {
        State {
            reg: s.reg,
            owners: s.owners.insert(a, Set::empty().insert(p)),
            pending: s.pending,
            torn: s.torn,
            shares: s.shares.insert(a, 0),
            claims: s.claims.insert(a, 0),
        }
    } else {
        s
    }
}

// ── Helper lemmas ─────────────────────────────────────────────────────

proof fn claim_alive(s: State, a: int, p: int)
    requires wf(s), claim_pre(s, a, p)
    ensures alive(s, a), ocount(s, a) >= 1
{
    assert(tokens(s, a).contains(p));
    assert(ocount(s, a) >= 1);
    assert(used(s, a));
    if s.pending.contains(a) {
        assert(ocount(s, a) == 0);
    }
    if s.torn.contains(a) {
        assert(ocount(s, a) == 0);
    }
}

proof fn alive_reg_present(s: State, a: int)
    requires wf(s), alive(s, a), ocount(s, a) >= 2
    ensures s.reg.dom().contains(a), s.reg[a] == ocount(s, a)
{
    if !s.reg.dom().contains(a) {
        assert(ocount(s, a) == 1);
    }
}

/// A map insert does not change a lookup at another key. Stated over
/// `mcount` so the SMT sees the whole lookup, not a bare index.
proof fn lemma_mcount_insert_other(m: Map<int, int>, k: int, v: int, b: int)
    requires b != k
    ensures mcount(m.insert(k, v), b) == mcount(m, b)
{
}

/// The ledger clause of `share` at one owner, factored out of the
/// quantified preservation proof.
proof fn lemma_share_ledger(s: State, a: int, p: int, b: int)
    requires wf(s), used(s, b), share_pre(s, a, p)
    ensures share(s, a, p).shares.dom().contains(b),
        share(s, a, p).claims.dom().contains(b),
        ocount(share(s, a, p), b)
            == 1 + nshares(share(s, a, p), b) - nclaims(share(s, a, p), b)
{
    assert(share(s, a, p).shares.dom().contains(b));
    assert(share(s, a, p).claims.dom().contains(b));
    if b == a {
        assert(share(s, a, p).shares[a] == nshares(s, a) + 1);
        assert(share(s, a, p).claims[a] == nclaims(s, a));
    } else {
        assert(share(s, a, p).shares[b] == s.shares[b]);
        assert(share(s, a, p).claims[b] == s.claims[b]);
    }
}

// ── Preservation ─────────────────────────────────────────────────────

proof fn initial_wf(a: int, p: int)
    ensures wf(initial(a, p))
{
    let s = initial(a, p);
    assert(tokens(s, a) == Set::empty().insert(p));
    assert(ocount(s, a) == 1);
    assert forall|b: int| #[trigger] used(s, b) implies
        s.shares.dom().contains(b) && s.claims.dom().contains(b)
        && ocount(s, b) == 1 + s.shares[b] - s.claims[b] by {
        assert(b == a);
    }
    assert forall|b: int| #[trigger] alive(s, b) implies ocount(s, b) >= 1 by {
        assert(b == a);
    }
}

proof fn create_preserves(s: State, a: int, p: int)
    requires wf(s)
    ensures wf(create(s, a, p))
{
    if create_pre(s, a) {
        let s2 = create(s, a, p);
        assert(s2.owners.dom() == s.owners.dom().insert(a));
        assert(!s.owners.dom().contains(a));
        assert(s2.reg == s.reg && s2.pending == s.pending && s2.torn == s.torn);
        assert(tokens(s2, a) == Set::empty().insert(p));
        assert(ocount(s2, a) == 1);
        assert(s2.shares == s.shares.insert(a, 0));
        assert(s2.claims == s.claims.insert(a, 0));
        assert(nshares(s2, a) == 0 && nclaims(s2, a) == 0);
        assert forall|b: int| b != a implies #[trigger] tokens(s2, b) == tokens(s, b) by {};
        assert forall|b: int| b != a implies #[trigger] ocount(s2, b) == ocount(s, b) by {};
        assert forall|b: int| b != a implies #[trigger] nshares(s2, b) == nshares(s, b) by {
            lemma_mcount_insert_other(s.shares, a, 0, b);
        };
        assert forall|b: int| b != a implies #[trigger] nclaims(s2, b) == nclaims(s, b) by {
            lemma_mcount_insert_other(s.claims, a, 0, b);
        };
        assert forall|b: int| #[trigger] s2.reg.dom().contains(b) implies
            alive(s2, b) && s2.reg[b] >= 1 && s2.reg[b] == ocount(s2, b) by {
            assert(b != a);
            assert(alive(s, b));
            assert(ocount(s2, b) == ocount(s, b));
        }
        assert forall|b: int| #[trigger] alive(s2, b) && !s2.reg.dom().contains(b) implies
            ocount(s2, b) == 1 by {
            if b == a {
            } else {
                assert(alive(s, b));
                assert(!s.reg.dom().contains(b));
                assert(ocount(s, b) == 1);
                assert(ocount(s2, b) == ocount(s, b));
            }
        }
        assert forall|b: int| #[trigger] used(s2, b) implies
            s2.shares.dom().contains(b) && s2.claims.dom().contains(b)
            && ocount(s2, b) == 1 + s2.shares[b] - s2.claims[b] by {
            if b == a {
            } else {
                assert(used(s, b));
            }
        }
        assert forall|b: int| #[trigger] alive(s2, b) implies ocount(s2, b) >= 1 by {
            if b == a {
            } else {
                assert(alive(s, b));
            }
        }
    } else {
        assert(create(s, a, p) == s);
    }
}

proof fn share_preserves(s: State, a: int, p: int)
    requires wf(s)
    ensures wf(share(s, a, p))
{
    if share_pre(s, a, p) {
        let s2 = share(s, a, p);
        assert(s2.owners.dom() == s.owners.dom());
        assert(s2.pending == s.pending && s2.torn == s.torn);
        assert(tokens(s2, a) == tokens(s, a).insert(p));
        assert(!tokens(s, a).contains(p));
        assert(ocount(s2, a) == ocount(s, a) + 1);
        assert(nshares(s2, a) == nshares(s, a) + 1);
        assert(nclaims(s2, a) == nclaims(s, a));
        assert forall|b: int| b != a implies #[trigger] tokens(s2, b) == tokens(s, b) by {
            assert(s2.owners.dom().contains(b) == s.owners.dom().contains(b));
            if s2.owners.dom().contains(b) {
                assert(s2.owners[b] == s.owners[b]);
            }
        };
        assert forall|b: int| b != a implies #[trigger] ocount(s2, b) == ocount(s, b) by {};
        assert forall|b: int| b != a implies #[trigger] nshares(s2, b) == nshares(s, b) by {};
        assert forall|b: int| b != a implies #[trigger] nclaims(s2, b) == nclaims(s, b) by {};
        assert forall|b: int| b != a implies
            #[trigger] s2.reg.dom().contains(b) == s.reg.dom().contains(b) by {};
        assert forall|b: int| b != a && s.reg.dom().contains(b) implies
            #[trigger] s2.reg[b] == s.reg[b] by {};
        // reg_sound
        assert forall|b: int| #[trigger] s2.reg.dom().contains(b) implies
            alive(s2, b) && s2.reg[b] >= 1 && s2.reg[b] == ocount(s2, b) by {
            if b == a {
                assert(alive(s2, a));
                if s.reg.dom().contains(a) {
                    assert(s2.reg[a] == s.reg[a] + 1);
                    assert(s.reg[a] == ocount(s, a));
                } else {
                    assert(s2.reg[a] == 2);
                    assert(ocount(s, a) == 1);
                    assert(ocount(s2, a) == 2);
                }
            } else {
                assert(s.reg.dom().contains(b));
                assert(s2.reg[b] == s.reg[b]);
                assert(ocount(s2, b) == ocount(s, b));
            }
        }
        assert forall|b: int| #[trigger] alive(s2, b) && !s2.reg.dom().contains(b) implies
            ocount(s2, b) == 1 by {
            assert(b != a);
            assert(alive(s, b));
            assert(!s.reg.dom().contains(b));
            assert(ocount(s, b) == 1);
        }
        // ledger
        assert(s2.shares == s.shares.insert(a, nshares(s, a) + 1));
        assert(s2.claims == s.claims);
        assert forall|b: int| #[trigger] used(s2, b) implies
            s2.shares.dom().contains(b) && s2.claims.dom().contains(b)
            && ocount(s2, b) == 1 + s2.shares[b] - s2.claims[b] by {
            assert(used(s, b));
            lemma_share_ledger(s, a, p, b);
        }
        // lifecycle
        assert forall|b: int| #[trigger] s2.pending.contains(b) implies
            used(s2, b) && !s2.torn.contains(b) && ocount(s2, b) == 0
            && !s2.reg.dom().contains(b) by {
            assert(b != a);
            assert(used(s, b) && ocount(s, b) == 0 && !s.reg.dom().contains(b));
        }
        assert forall|b: int| #[trigger] s2.torn.contains(b) implies
            used(s2, b) && !s2.pending.contains(b) && ocount(s2, b) == 0
            && !s2.reg.dom().contains(b) by {
            assert(b != a);
            assert(used(s, b) && ocount(s, b) == 0 && !s.reg.dom().contains(b));
        }
        assert forall|b: int| #[trigger] alive(s2, b) implies ocount(s2, b) >= 1 by {
            if b == a {
                assert(ocount(s2, a) == ocount(s, a) + 1);
            } else {
                assert(ocount(s2, b) == ocount(s, b));
            }
        }
    } else {
        assert(share(s, a, p) == s);
    }
}

proof fn lemma_claim_ledger(s: State, a: int, p: int, b: int)
    requires wf(s), claim_pre(s, a, p), used(claim(s, a, p), b)
    ensures claim(s, a, p).shares.dom().contains(b),
        claim(s, a, p).claims.dom().contains(b),
        ocount(claim(s, a, p), b)
            == 1 + nshares(claim(s, a, p), b) - nclaims(claim(s, a, p), b)
{
    claim_alive(s, a, p);
    if b == a {
        assert(claim(s, a, p).shares[a] == nshares(s, a));
        assert(claim(s, a, p).claims[a] == nclaims(s, a) + 1);
    } else {
        assert(used(s, b));
        lemma_mcount_insert_other(s.claims, a, nclaims(s, a) + 1, b);
        assert(claim(s, a, p).shares[b] == s.shares[b]);
        assert(claim(s, a, p).claims[b] == s.claims[b]);
    }
}

proof fn claim_preserves(s: State, a: int, p: int)
    requires wf(s)
    ensures wf(claim(s, a, p))
{
    if claim_pre(s, a, p) {
        let s2 = claim(s, a, p);
        claim_alive(s, a, p);
        assert(s2.owners.dom() == s.owners.dom());
        assert(s2.torn == s.torn);
        assert(tokens(s2, a) == tokens(s, a).remove(p));
        assert(ocount(s2, a) == ocount(s, a) - 1);
        assert(nclaims(s2, a) == nclaims(s, a) + 1);
        assert(nshares(s2, a) == nshares(s, a));
        assert forall|b: int| b != a implies #[trigger] tokens(s2, b) == tokens(s, b) by {
            assert(s2.owners.dom().contains(b) == s.owners.dom().contains(b));
            if s2.owners.dom().contains(b) {
                assert(s2.owners[b] == s.owners[b]);
            }
        };
        assert forall|b: int| b != a implies #[trigger] ocount(s2, b) == ocount(s, b) by {};
        assert forall|b: int| b != a implies #[trigger] nclaims(s2, b) == nclaims(s, b) by {};
        assert forall|b: int| b != a implies
            #[trigger] s2.reg.dom().contains(b) == s.reg.dom().contains(b) by {};
        if ocount(s, a) == 1 {
            assert(s2.pending == s.pending.insert(a));
            assert(s2.reg == s.reg.remove(a));
            assert(ocount(s2, a) == 0);
            // reg_sound
            assert forall|b: int| #[trigger] s2.reg.dom().contains(b) implies
                alive(s2, b) && s2.reg[b] >= 1 && s2.reg[b] == ocount(s2, b) by {
                assert(s.reg.dom().contains(b));
                assert(b != a);
                assert(alive(s, b));
                assert(s2.reg[b] == s.reg[b]);
                assert(ocount(s2, b) == ocount(s, b));
            }
            assert forall|b: int| #[trigger] alive(s2, b) && !s2.reg.dom().contains(b) implies
                ocount(s2, b) == 1 by {
                assert(b != a);
                assert(alive(s, b));
                assert(!s.reg.dom().contains(b));
                assert(ocount(s, b) == 1);
            }
            // ledger
            assert forall|b: int| #[trigger] used(s2, b) implies
                s2.shares.dom().contains(b) && s2.claims.dom().contains(b)
                && ocount(s2, b) == 1 + s2.shares[b] - s2.claims[b] by {
                lemma_claim_ledger(s, a, p, b);
            }
            // lifecycle
            assert forall|b: int| #[trigger] s2.pending.contains(b) implies
                used(s2, b) && !s2.torn.contains(b) && ocount(s2, b) == 0
                && !s2.reg.dom().contains(b) by {
                if b == a {
                    assert(ocount(s2, a) == 0);
                    assert(!s2.reg.dom().contains(a));
                } else {
                    assert(used(s, b) && ocount(s, b) == 0 && !s.reg.dom().contains(b));
                }
            }
            assert forall|b: int| #[trigger] s2.torn.contains(b) implies
                used(s2, b) && !s2.pending.contains(b) && ocount(s2, b) == 0
                && !s2.reg.dom().contains(b) by {
                assert(b != a);
                assert(used(s, b) && ocount(s, b) == 0 && !s.reg.dom().contains(b));
                assert(!s.pending.contains(b));
            }
            assert forall|b: int| #[trigger] alive(s2, b) implies ocount(s2, b) >= 1 by {
                assert(b != a);
                assert(alive(s, b));
                assert(ocount(s2, b) == ocount(s, b));
            }
        } else {
            alive_reg_present(s, a);
            assert(s2.reg == s.reg.insert(a, s.reg[a] - 1));
            assert(s2.pending == s.pending);
            assert(s2.reg[a] == s.reg[a] - 1);
            assert(s2.reg[a] == ocount(s2, a));
            assert(ocount(s2, a) >= 1);
            // reg_sound
            assert forall|b: int| #[trigger] s2.reg.dom().contains(b) implies
                alive(s2, b) && s2.reg[b] >= 1 && s2.reg[b] == ocount(s2, b) by {
                if b == a {
                    assert(alive(s2, a));
                } else {
                    assert(s.reg.dom().contains(b));
                    assert(s2.reg[b] == s.reg[b]);
                    assert(ocount(s2, b) == ocount(s, b));
                }
            }
            assert forall|b: int| #[trigger] alive(s2, b) && !s2.reg.dom().contains(b) implies
                ocount(s2, b) == 1 by {
                assert(b != a);
                assert(alive(s, b));
                assert(!s.reg.dom().contains(b));
                assert(ocount(s, b) == 1);
            }
            // ledger
            assert forall|b: int| #[trigger] used(s2, b) implies
                s2.shares.dom().contains(b) && s2.claims.dom().contains(b)
                && ocount(s2, b) == 1 + s2.shares[b] - s2.claims[b] by {
                lemma_claim_ledger(s, a, p, b);
            }
            // lifecycle
            assert forall|b: int| #[trigger] s2.pending.contains(b) implies
                used(s2, b) && !s2.torn.contains(b) && ocount(s2, b) == 0
                && !s2.reg.dom().contains(b) by {
                assert(b != a);
                assert(used(s, b) && ocount(s, b) == 0 && !s.reg.dom().contains(b));
            }
            assert forall|b: int| #[trigger] s2.torn.contains(b) implies
                used(s2, b) && !s2.pending.contains(b) && ocount(s2, b) == 0
                && !s2.reg.dom().contains(b) by {
                assert(b != a);
                assert(used(s, b) && ocount(s, b) == 0 && !s.reg.dom().contains(b));
            }
            assert forall|b: int| #[trigger] alive(s2, b) implies ocount(s2, b) >= 1 by {
                if b == a {
                } else {
                    assert(ocount(s2, b) == ocount(s, b));
                }
            }
        }
    } else {
        assert(claim(s, a, p) == s);
    }
}

proof fn destroy_preserves(s: State, a: int)
    requires wf(s)
    ensures wf(destroy(s, a))
{
    if destroy_pre(s, a) {
        let s2 = destroy(s, a);
        assert(s2.reg == s.reg && s2.owners == s.owners && s2.shares == s.shares
            && s2.claims == s.claims);
        assert(s2.pending == s.pending.remove(a));
        assert(s2.torn == s.torn.insert(a));
        assert forall|b: int| #[trigger] s2.pending.contains(b) implies
            used(s2, b) && !s2.torn.contains(b) && ocount(s2, b) == 0
            && !s2.reg.dom().contains(b) by {
            assert(b != a);
            assert(s.pending.contains(b));
            assert(!s.torn.contains(b));
        }
        assert forall|b: int| #[trigger] s2.torn.contains(b) implies
            used(s2, b) && !s2.pending.contains(b) && ocount(s2, b) == 0
            && !s2.reg.dom().contains(b) by {
            if b == a {
                assert(s.pending.contains(a));
                assert(ocount(s, a) == 0);
                assert(!s2.pending.contains(a));
                assert(!s.reg.dom().contains(a));
            } else {
                assert(s.torn.contains(b));
                assert(!s.pending.contains(b));
            }
        }
        assert forall|b: int| #[trigger] s2.reg.dom().contains(b) implies
            alive(s2, b) && s2.reg[b] >= 1 && s2.reg[b] == ocount(s2, b) by {
            assert(alive(s, b));
            assert(b != a);
        }
        assert forall|b: int| #[trigger] alive(s2, b) && !s2.reg.dom().contains(b) implies
            ocount(s2, b) == 1 by {
            assert(b != a);
            assert(alive(s, b));
            assert(!s.reg.dom().contains(b));
        }
        assert forall|b: int| #[trigger] used(s2, b) implies
            s2.shares.dom().contains(b) && s2.claims.dom().contains(b)
            && ocount(s2, b) == 1 + s2.shares[b] - s2.claims[b] by {
            assert(used(s, b));
        }
        assert forall|b: int| #[trigger] alive(s2, b) implies ocount(s2, b) >= 1 by {
            if b != a {
                assert(alive(s, b));
            }
        }
    } else {
        assert(destroy(s, a) == s);
    }
}

// ── P1-P5 ─────────────────────────────────────────────────────────────

/// P1: per-owner matching as conservation -- every share adds exactly one
/// owner and every claim removes exactly one, so the count is the initial
/// owner plus shares minus claims.
proof fn p1_conservation(s: State, a: int)
    requires wf(s), used(s, a)
    ensures ocount(s, a) == 1 + nshares(s, a) - nclaims(s, a),
        nclaims(s, a) <= nshares(s, a) + 1
{}

/// P1: a claim removes the caller's own token, never another owner's.
proof fn p1_claim_removes_own(s: State, a: int, p: int)
    requires wf(s), claim_pre(s, a, p)
    ensures tokens(claim(s, a, p), a) == tokens(s, a).remove(p),
        ocount(claim(s, a, p), a) == ocount(s, a) - 1
{}

/// P1: a share adds exactly one fresh owner token.
proof fn p1_share_adds_owner(s: State, a: int, p: int)
    requires wf(s), share_pre(s, a, p)
    ensures tokens(share(s, a, p), a) == tokens(s, a).insert(p),
        !tokens(s, a).contains(p),
        ocount(share(s, a, p), a) == ocount(s, a) + 1,
        nshares(share(s, a, p), a) == nshares(s, a) + 1
{}

/// The registry-full failure (space.rs:553-554) leaves the state unchanged:
/// the caller falls back to copying the address space, which records no
/// share, so the ownership protocol is unaffected.
proof fn share_full_noop(s: State, a: int, p: int)
    requires wf(s), alive(s, a), !s.reg.dom().contains(a),
        s.reg.dom().len() >= AS_SHARE_SLOTS
    ensures share(s, a, p) == s, wf(share(s, a, p))
{}

/// P2: the registry entry is removed exactly when the last owner claims; a
/// non-last claim keeps it, one lower.
proof fn p2_entry_iff_last(s: State, a: int, p: int)
    requires wf(s), claim_pre(s, a, p)
    ensures claim_last(s, a, p) <==> !claim(s, a, p).reg.dom().contains(a),
        !claim_last(s, a, p) ==> claim(s, a, p).reg.dom().contains(a)
            && claim(s, a, p).reg[a] == s.reg[a] - 1
{
    if !claim_last(s, a, p) {
        assert(ocount(s, a) >= 2);
        alive_reg_present(s, a);
    }
}

/// P3: a last claim leaves zero owners, so no Process can install a share
/// afterwards (absent-entry=true is safe because all owners are gone).
proof fn p3_no_share_after_last(s: State, a: int, p: int, q: int)
    requires wf(s), claim_last(s, a, p)
    ensures ocount(claim(s, a, p), a) == 0,
        !alive(claim(s, a, p), a),
        share(claim(s, a, p), a, q) == claim(s, a, p)
{}

/// P3: an absent entry on a live root is exactly one owner, so the claim is
/// the last one and teardown is safe (space.rs:567-575 absent -> true).
proof fn p3_absent_is_sole_owner(s: State, a: int, p: int)
    requires wf(s), alive(s, a), !s.reg.dom().contains(a), claim_pre(s, a, p)
    ensures ocount(s, a) == 1, claim_last(s, a, p)
{}

/// P4: no double claim -- a claim consumes the caller's token, repeating it
/// is a no-op, and the owner count never underflows.
proof fn p4_no_double_claim(s: State, a: int, p: int)
    requires wf(s), claim_pre(s, a, p)
    ensures ocount(s, a) >= 1,
        !tokens(claim(s, a, p), a).contains(p),
        claim(claim(s, a, p), a, p) == claim(s, a, p),
        nclaims(claim(s, a, p), a) == nclaims(s, a) + 1
{}

/// P4: a claim with no owner token is a no-op.
proof fn p4_claim_noop_without_owner(s: State, a: int, p: int)
    requires wf(s), !tokens(s, a).contains(p)
    ensures claim(s, a, p) == s
{}

/// P5: teardown needs the pending obligation only a last claim creates.
proof fn p5_destroy_needs_last_claim(s: State, a: int)
    requires wf(s), !s.pending.contains(a)
    ensures destroy(s, a) == s
{}

proof fn p5_last_claim_arms_teardown(s: State, a: int, p: int)
    requires wf(s), claim_last(s, a, p)
    ensures claim(s, a, p).pending.contains(a)
{}

/// P5: a root is torn down at most once; the second destroy is a no-op.
proof fn p5_destroy_once(s: State, a: int)
    requires wf(s), s.pending.contains(a)
    ensures destroy(destroy(s, a), a) == destroy(s, a),
        destroy(s, a).torn.contains(a),
        !destroy(s, a).pending.contains(a)
{}

/// The kernel's claim on an absent entry returns true unconditionally
/// (space.rs:574-575), so a second, stale claim would authorize a second
/// teardown. `DEFERRED_DESTROY` therefore stores the decision taken at queue
/// time (`owns_destroy`) instead of re-claiming at drain time.
pub open spec fn raw_claim_last(s: State, a: int) -> bool {
    if s.reg.dom().contains(a) { s.reg[a] == 1 } else { true }
}

proof fn stale_claim_would_destroy_again(s: State, a: int)
    requires wf(s), s.torn.contains(a)
    ensures raw_claim_last(s, a)
{}

/// The guarded protocol cannot double-destroy: a torn root has no owner
/// token and no pending obligation, so claim and destroy are no-ops.
proof fn destroy_blocks_reclaim(s: State, a: int, p: int)
    requires wf(s), s.torn.contains(a)
    ensures claim(s, a, p) == s, destroy(s, a) == s
{}

/// The Process::drop path keeps wf and tears down exactly on the last claim.
proof fn drop_path_preserves(s: State, a: int, p: int)
    requires wf(s), claim_pre(s, a, p)
    ensures wf(drop_path(s, a, p)),
        claim_last(s, a, p) ==> drop_path(s, a, p).torn.contains(a),
        !claim_last(s, a, p) ==> drop_path(s, a, p).torn == s.torn
{
    claim_preserves(s, a, p);
    if claim_last(s, a, p) {
        destroy_preserves(claim(s, a, p), a);
        p5_last_claim_arms_teardown(s, a, p);
    } else {
        assert(claim(s, a, p).pending == s.pending);
        assert(drop_path(s, a, p) == claim(s, a, p));
    }
}

/// The exec tail is atomic under mm WRITE and, under wf, its belt-and-
/// suspenders `cr3_shared` scan agrees with the claim's return: it is the
/// drop path. A last claim always tears down (or retires); a non-last one
/// never does.
proof fn exec_tail_preserves(s: State, a: int, p: int)
    requires wf(s), claim_pre(s, a, p)
    ensures wf(exec_tail(s, a, p)),
        names_cr3(claim(s, a, p), a) <==> !claim_last(s, a, p),
        exec_tail(s, a, p) == drop_path(s, a, p),
        claim_last(s, a, p) ==> exec_tail(s, a, p).torn.contains(a),
        !claim_last(s, a, p) ==> exec_tail(s, a, p).torn == s.torn
{
    claim_preserves(s, a, p);
    if claim_last(s, a, p) {
        assert(!names_cr3(claim(s, a, p), a));
        destroy_preserves(claim(s, a, p), a);
        p5_last_claim_arms_teardown(s, a, p);
        assert(exec_tail(s, a, p) == destroy(claim(s, a, p), a));
        assert(drop_path(s, a, p) == destroy(claim(s, a, p), a));
    } else {
        assert(names_cr3(claim(s, a, p), a));
        assert(exec_tail(s, a, p) == claim(s, a, p));
        assert(drop_path(s, a, p) == claim(s, a, p));
        assert(claim(s, a, p).pending == s.pending);
    }
}

} // verus!

fn main() {}
