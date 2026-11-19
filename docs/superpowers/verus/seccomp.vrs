use vstd::prelude::*;

verus! {

// Seccomp filter stack model — fail-closed semantics.
//
// This is the Verus model of the DragOS seccomp stack:
//   * crates/kernel/src/arch/x86_64/syscalls/seccomp.rs (`SeccompFilter::evaluate`,
//     `SeccompAction::from_ret`, `install` validation)
//   * the dispatcher loop in crates/kernel/src/arch/x86_64/syscalls/mod.rs:501-518
//     ("Evaluate all installed seccomp filters before dispatching. Fail-closed:
//     any non-ALLOW result short-circuits the syscall.")
//   * the stack itself: `Process::seccomp: Vec<Arc<SeccompFilter>>`
//     (crates/kernel/src/tasks.rs:306).
//
// Properties proven here (plan Task V.3):
//   1. `non_allow_blocks` — if any filter returns non-ALLOW, the syscall
//      does not proceed (the dispatcher short-circuits on the first
//      non-ALLOW result).
//   2. `unknown_kills` — unknown action bits kill: `from_ret` maps them to
//      KillProcess, so they are non-ALLOW and block the syscall.
//   3. `proceed` — the syscall proceeds iff every filter returns Allow.

// ── Action ──────────────────────────────────────────────────────────────────

/// One evaluated action. `kind` is the action class:
///   0 = ALLOW, 1 = ERRNO, 2 = TRAP, 3 = KILL_PROCESS, 4 = KILL_THREAD,
///   5 = UNKNOWN (conservative fallback for filters that do not cover a
///   syscall number).
struct Action {
    kind: u32,
    /// Payload: the errno data for ERRNO.
    data: u32,
}

spec fn is_allow(a: Action) -> bool {
    a.kind == 0
}

/// A kill action: KILL_PROCESS, KILL_THREAD, or the UNKNOWN kind 5 — the
/// dispatcher treats all of them as kill (`SeccompAction::from_ret` maps
/// unknown action bits to `KillProcess`).
spec fn is_kill(a: Action) -> bool {
    a.kind == 3 || a.kind == 4 || a.kind == 5
}

spec fn is_unknown(a: Action) -> bool {
    a.kind == 5
}

/// `SeccompAction::from_ret`: any unrecognized action bits → kill.
spec fn from_ret(ret: u32) -> Action {
    let action = ret & 0xffff_0000;
    let data = ret & 0x0000_ffff;
    if action == 0x7fff_0000 {
        // SECCOMP_RET_ALLOW
        Action { kind: 0, data: 0 }
    } else if action == 0x0005_0000 {
        // SECCOMP_RET_ERRNO
        Action { kind: 1, data }
    } else if action == 0x0003_0000 {
        // SECCOMP_RET_TRAP
        Action { kind: 2, data: 0 }
    } else if action == 0x8000_0000 {
        // SECCOMP_RET_KILL_PROCESS
        Action { kind: 3, data: 0 }
    } else if action == 0x0000_0000 {
        // SECCOMP_RET_KILL_THREAD
        Action { kind: 4, data: 0 }
    } else {
        // Unknown action bits: fail closed (kernel maps to KillProcess).
        Action { kind: 5, data: 0 }
    }
}

/// Whether the action bits of a raw return value are one of the known
/// actions.
spec fn action_bits_known(bits: u32) -> bool {
    bits == 0x7fff_0000 || bits == 0x0005_0000 || bits == 0x0003_0000
        || bits == 0x8000_0000 || bits == 0x0000_0000
}

// ── Filter stack ────────────────────────────────────────────────────────────

/// A filter, modeled as the action it returns per syscall number.
struct Filter {
    actions: Seq<Action>,
}

/// A filter's action for syscall number `nr`. A filter that does not cover
/// `nr` returns the UNKNOWN action (fail-closed conservative fallback).
spec fn filter_action(f: Filter, nr: u32) -> Action {
    if (nr as int) < f.actions.len() {
        f.actions[nr as int]
    } else {
        Action { kind: 5, data: 0 }
    }
}

/// The dispatcher's stack evaluation, from index `i`: the syscall proceeds
/// only when every filter from `i` on returns Allow — the dispatcher loop
/// `for filter in p.seccomp.iter()` continues to the next filter only on
/// `Allow`; the first non-ALLOW result short-circuits.
spec fn proceed(filters: Seq<Filter>, nr: u32, i: int) -> bool
    decreases filters.len() - i
{
    if i >= filters.len() {
        true
    } else {
        is_allow(filter_action(filters[i], nr)) && proceed(filters, nr, i + 1)
    }
}

/// The dispatcher's stack evaluation: the syscall proceeds for `nr`.
spec fn proceeds(filters: Seq<Filter>, nr: u32) -> bool {
    proceed(filters, nr, 0)
}

// ── Properties ──────────────────────────────────────────────────────────────

// `from_ret` maps unknown action bits to kill.
proof fn from_ret_unknown_kills(ret: u32)
    requires !action_bits_known(ret & 0xffff_0000)
    ensures is_kill(from_ret(ret))
{
    assert(is_kill(from_ret(ret)));
}

/// Whether some filter at index >= `k` returns non-ALLOW.
spec fn exists_non_allow_from(filters: Seq<Filter>, nr: u32, k: int) -> bool
    decreases filters.len() - k
{
    if k >= filters.len() {
        false
    } else {
        !is_allow(filter_action(filters[k], nr)) || exists_non_allow_from(filters, nr, k + 1)
    }
}

// If filter `i` returns non-ALLOW, then some filter at index >= `k` does.
proof fn non_allow_at_implies_exists(filters: Seq<Filter>, nr: u32, k: int, i: int)
    requires 0 <= k <= i < filters.len(), !is_allow(filter_action(filters[i], nr))
    ensures exists_non_allow_from(filters, nr, k)
    decreases i - k
{
    if k == i {
        // exists_non_allow_from(filters, nr, k) = !allow(f_k) || ...
        assert(exists_non_allow_from(filters, nr, k));
    } else {
        if !is_allow(filter_action(filters[k], nr)) {
            assert(exists_non_allow_from(filters, nr, k));
        } else {
            non_allow_at_implies_exists(filters, nr, k + 1, i);
            assert(exists_non_allow_from(filters, nr, k + 1));
            assert(exists_non_allow_from(filters, nr, k));
        }
    }
}

// If some filter at index >= `k` is non-ALLOW, the dispatcher's evaluation
// from `k` is false — `proceed(k)` requires every filter from `k` on to be
// Allow.
proof fn exists_non_allow_from_blocks(filters: Seq<Filter>, nr: u32, k: int)
    requires exists_non_allow_from(filters, nr, k)
    ensures !proceed(filters, nr, k)
    decreases filters.len() - k
{
    if !is_allow(filter_action(filters[k], nr)) {
        // proceed(k) = is_allow(f_k) && proceed(k+1) → false
        assert(!proceed(filters, nr, k));
    } else {
        assert(exists_non_allow_from(filters, nr, k + 1));
        exists_non_allow_from_blocks(filters, nr, k + 1);
        assert(!proceed(filters, nr, k + 1));
        assert(!proceed(filters, nr, k));
    }
}

// Plan property (Task V.3): if any filter returns non-ALLOW, the syscall
// does not proceed.
proof fn non_allow_blocks(filters: Seq<Filter>, nr: u32, i: int)
    requires 0 <= i < filters.len(), !is_allow(filter_action(filters[i], nr))
    ensures !proceeds(filters, nr)
{
    non_allow_at_implies_exists(filters, nr, 0, i);
    assert(exists_non_allow_from(filters, nr, 0));
    exists_non_allow_from_blocks(filters, nr, 0);
    assert(!proceed(filters, nr, 0));
}

// Plan property (Task V.3): unknown actions kill.
proof fn unknown_kills(filters: Seq<Filter>, nr: u32, i: int)
    requires 0 <= i < filters.len(), is_unknown(filter_action(filters[i], nr))
    ensures is_kill(filter_action(filters[i], nr)) && !proceeds(filters, nr)
{
    assert(!is_allow(filter_action(filters[i], nr)));
    non_allow_blocks(filters, nr, i);
    // The unknown kind is in `is_kill`.
    assert(is_kill(filter_action(filters[i], nr)));
}

} // verus!

// Standalone-file entry point so `verus seccomp.vrs` can verify the file.
fn main() {}
