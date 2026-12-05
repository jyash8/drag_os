//! Formal verification of mount namespace invariants.
//!
//! Bubblewrap depends on this subsystem: `unshare(CLONE_NEWNS)` creates a new
//! mount namespace, `mount()` does bind/proc/tmpfs mounts, `pivot_root()`
//! changes the filesystem root, and `umount2(MNT_DETACH)` tears down the old
//! root tree.
//!
//! Scope (audit C2, adjudication 2026-12-05): the kernel's mount namespace is
//! a flat ordered list (`MountNamespace { mounts: SpinLock<Vec<Arc<Mount>>> }`,
//! `crates/kernel/src/fs/ns.rs:152-156`; `Mount` has path/layer fields, no
//! parent or depth, `crates/kernel/src/fs/mount.rs:64-81`). The previous
//! lemmas in this file were vacuous (`clone_from_preserves_length` required
//! and ensured the same equality; `open_count_nonnegative` ensured `true`
//! over a `u64`), so they are deleted. `clone_from` equivalence, layer
//! detachment, EBUSY-on-open and `pivot_mounts` path rewriting are established
//! by inspection of the kernel (`fs/ns.rs:167-177`, `fs/mount.rs:340-494`) and
//! guest probes, not by anything here.
//!
//! The one lemma kept, `scan_picks_last_longest`, is deliberately narrow: it
//! proves a property of an abstract longest-match scan over `(matches, len)`
//! pairs -- the selected entry (if any) matches, has maximal `len` among
//! matches, and is the last entry attaining that maximum. It does NOT prove
//! the kernel's component-boundary prefix test (`resolve_mount_in`,
//! `fs/mount.rs:714-740`), the relative-suffix computation, or `pivot_mounts`;
//! a faithful pivot model was judged infeasible/in the wrong place (see
//! adjudication). Constants used by the broader Verus models are pinned to
//! the kernel by `scripts/verify-verus-pins.sh`; this scan has no constants.

use vstd::prelude::*;
use vstd::seq_lib::*;

verus! {

/// One abstract mount entry for the resolution scan: whether its mountpoint
/// matches the canonical path, and the mountpoint length. The kernel's
/// prefix/component-boundary test that produces `matches` is out of scope.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub matches: bool,
    pub len: u64,
}

/// The resolution scan from index `i`, in the kernel's order: entries are
/// considered front to back and a later entry replaces the current best on
/// `len >= best_len` (last-on-tie, `fs/mount.rs:724`). Recursively: the best
/// of the tail wins unless the head matches with a strictly greater length.
/// Returns an index, or -1 when nothing from `i` on matches.
pub open spec fn scan_best(entries: Seq<MountEntry>, i: int) -> int
    decreases entries.len() - i,
{
    if i >= entries.len() {
        -1
    } else {
        let rest = scan_best(entries, i + 1);
        if rest >= 0 {
            if entries[i].matches && entries[i].len > entries[rest].len {
                i
            } else {
                rest
            }
        } else if entries[i].matches {
            i
        } else {
            -1
        }
    }
}

/// What a correct scan result from `i` must look like: either no match
/// exists in `i..len`, or the result is a matching entry that is longest
/// among matches and last among entries of that maximal length.
pub open spec fn scan_result_ok(entries: Seq<MountEntry>, i: int, r: int) -> bool {
    (r == -1 && (forall|k: int| i <= k < entries.len() ==> !#[trigger] entries[k].matches))
    || (i <= r < entries.len() && entries[r].matches
        && (forall|k: int| i <= k < entries.len() && #[trigger] entries[k].matches
            ==> entries[k].len <= entries[r].len)
        && (forall|k: int| i <= k < entries.len() && #[trigger] entries[k].matches
            && entries[k].len == entries[r].len ==> k <= r))
}

/// `scan_best` picks a longest matching entry, last on ties (given the
/// abstract `matches`/`len` pairs; prefix matching itself is not modelled).
pub proof fn scan_picks_last_longest(entries: Seq<MountEntry>, i: int)
    requires
        0 <= i <= entries.len(),
    ensures
        scan_result_ok(entries, i, scan_best(entries, i)),
    decreases entries.len() - i,
{
    if i >= entries.len() {
        assert(scan_best(entries, i) == -1);
        assert(scan_result_ok(entries, i, scan_best(entries, i)));
    } else {
        scan_picks_last_longest(entries, i + 1);
        let rest = scan_best(entries, i + 1);
        if rest == -1 {
            // No match in the tail (IH). Head wins iff it matches.
            assert(scan_result_ok(entries, i + 1, rest));
            if entries[i].matches {
                assert(scan_best(entries, i) == i);
            } else {
                assert(scan_best(entries, i) == -1);
            }
            assert(scan_result_ok(entries, i, scan_best(entries, i)));
        } else {
            // Tail best `rest` is a match, longest and last-longest in i+1..len.
            assert(scan_result_ok(entries, i + 1, rest));
            assert(i + 1 <= rest < entries.len());
            assert(entries[rest].matches);
            if entries[i].matches && entries[i].len > entries[rest].len {
                assert(scan_best(entries, i) == i);
            } else {
                assert(scan_best(entries, i) == rest);
            }
            assert(scan_result_ok(entries, i, scan_best(entries, i)));
        }
    }
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
