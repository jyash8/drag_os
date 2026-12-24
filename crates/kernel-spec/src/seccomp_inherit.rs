//! Formal model of seccomp filter inheritance with per-thread filter lists.
//!
//! Standalone abstract model (AGENTS.md §13, audit C1: hand-copied, not
//! linked against the kernel binary) of the ownership of seccomp filters now
//! that they live on `Thread.seccomp` (`crates/kernel/src/tasks.rs:1096`)
//! instead of on the process: a filter installed by one thread gates only
//! that thread unless `SECCOMP_FILTER_FLAG_TSYNC` widens it.
//!
//! Kernel sites modelled (full map: artifacts/abi/SECCOMP-INHERIT-MODEL.md):
//!   * dispatcher evaluation of the calling thread's list:
//!     arch/x86_64/syscalls/mod.rs:719-759 (snapshot at :725)
//!   * clone(CLONE_THREAD) inheritance: syscalls/proc.rs:586 and :902
//!   * clone/fork without CLONE_THREAD: proc.rs:586 and :774; fork :1034 and
//!     :1071
//!   * execve keeps the calling thread's list: proc.rs:1682 (siblings purged
//!     at :1720-1761, no seccomp touch)
//!   * seccomp(2)/prctl installs: syscalls/misc.rs:1720, :1884, :1960; the
//!     TSYNC pre-lock loop :1867-1882 and :1946-1958
//!
//! Proved:
//!   S1  per-thread gating -- `install_frame` (an install on one thread
//!       changes no other thread's gate) and `install_never_ungates`
//!       (installs only add gating; nothing is ever removed).
//!   S2  TSYNC atomicity -- `tsync_committed_all`, `tsync_failed_none`,
//!       `tsync_all_or_none` (a partial push is impossible).
//!   S3  inheritance -- `clone_inherits`, `clone_preserves_existing`,
//!       `fork_inherits`, `exec_keeps_caller`.
//!   S4  no move/removal -- the frame lemmas above plus `tsync_tail`: every
//!       operation either leaves a list identical or appends; only TSYNC
//!       touches lists other than the caller's, and it appends the same `f`
//!       to every one.
//!   Witness -- `old_design_witness` (process-wide list: a loader thread's
//!       sandbox gates the app's main thread) vs `new_design_witness`
//!       (per-thread list: main spared, loader gated).
//!
//! Unmodelled: actual cBPF evaluation (`seccomp.rs`), USER_NOTIF and the
//! listener-fd lifecycle, the `no_new_privs`/CAP_SYS_ADMIN install gate, the
//! EBUSY errno plumbing and lock ordering of the TSYNC pre-lock loop, and
//! races between a concurrent syscall's filter snapshot and TSYNC's pushes.

use vstd::prelude::*;
use vstd::seq_lib::*;

verus! {

// ── Filters ────────────────────────────────────────────────────────────────

/// A seccomp filter, abstracted to what inheritance reasoning needs: an
/// opaque value plus the syscall numbers it denies. The cBPF interpreter is
/// modelled separately in `seccomp.rs`; `deny_lo..deny_hi` stands for "this
/// filter denies (e.g. returns KILL_PROCESS for) these syscall numbers".
/// Only identity and the deny predicate matter here.
#[derive(PartialEq, Eq)]
pub struct Filter {
    pub deny_lo: int,
    pub deny_hi: int,
}

/// One filter's deny decision for syscall number `nr`.
pub open spec fn filter_denies(f: Filter, nr: int) -> bool {
    f.deny_lo <= nr < f.deny_hi
}

/// The filter stack's decision: a syscall is blocked iff SOME installed
/// filter denies it. (The dispatcher evaluates the calling thread's list and
/// short-circuits on the first non-ALLOW verdict, mod.rs:729-759.)
pub open spec fn filter_list_denies(fs: Seq<Filter>, nr: int) -> bool {
    exists|i: int| 0 <= i < fs.len() && #[trigger] filter_denies(fs[i], nr)
}

// ── Threads and processes ───────────────────────────────────────────────────

pub struct Thread {
    /// Kernel tid (`Thread.id`).
    pub id: int,
    /// `Thread.seccomp` (tasks.rs:1096): the filters gating this thread.
    pub filters: Seq<Filter>,
}

pub struct Process {
    /// `Process::threads` (a BTreeMap tid -> ThreadHandle) as an indexed list.
    pub threads: Seq<Thread>,
}

/// The gating decision for a syscall made by the thread at index `i`.
pub open spec fn gate(p: Process, i: int, nr: int) -> bool {
    filter_list_denies(p.threads[i].filters, nr)
}

// ── Operations ─────────────────────────────────────────────────────────────

/// `seccomp(SECCOMP_SET_MODE_FILTER, 0, ...)`, `seccomp(...STRICT...)`
/// without TSYNC, or `prctl(PR_SET_SECCOMP)`: append `f` to the calling
/// thread only (misc.rs:1720, :1884, :1960). `i` is the caller.
pub open spec fn install_at(p: Process, q: Process, i: int, f: Filter) -> bool {
    0 <= i < p.threads.len()
        && q.threads.len() == p.threads.len()
        && (forall|j: int| 0 <= j < p.threads.len()
            ==> #[trigger] q.threads[j].id == p.threads[j].id)
        && q.threads[i].filters == p.threads[i].filters.push(f)
        && (forall|j: int| 0 <= j < p.threads.len() && j != i
            ==> #[trigger] q.threads[j].filters == p.threads[j].filters)
}

/// The set of thread handles the TSYNC pre-lock loop managed to `try_lock`.
pub open spec fn all_lockable(p: Process, locked: Set<int>) -> bool {
    forall|i: int| 0 <= i < p.threads.len()
        ==> #[trigger] locked.contains(p.threads[i].id)
}

/// `seccomp(..., SECCOMP_FILTER_FLAG_TSYNC, ...)`: all-or-nothing over the
/// process's threads (misc.rs:1867-1882 and :1946-1958). If every handle was
/// locked, every thread receives `f`; if any was not, nothing is pushed.
pub open spec fn tsync_post(p: Process, q: Process, f: Filter, locked: Set<int>) -> bool {
    q.threads.len() == p.threads.len()
        && (forall|j: int| 0 <= j < p.threads.len()
            ==> #[trigger] q.threads[j].id == p.threads[j].id)
        && (if all_lockable(p, locked) {
            forall|j: int| 0 <= j < p.threads.len()
                ==> #[trigger] q.threads[j].filters == p.threads[j].filters.push(f)
        } else {
            forall|j: int| 0 <= j < p.threads.len()
                ==> #[trigger] q.threads[j].filters == p.threads[j].filters
        })
}

/// clone(CLONE_THREAD): append a new thread carrying exactly the caller's
/// list (proc.rs:586 snapshots, :902 installs).
pub open spec fn clone_thread_post(p: Process, q: Process, i: int, new_tid: int) -> bool {
    0 <= i < p.threads.len()
        && q.threads.len() == p.threads.len() + 1
        && (forall|j: int| 0 <= j < p.threads.len()
            ==> #[trigger] q.threads[j].id == p.threads[j].id)
        && (forall|j: int| 0 <= j < p.threads.len()
            ==> #[trigger] q.threads[j].filters == p.threads[j].filters)
        && q.threads[p.threads.len() as int].id == new_tid
        && q.threads[p.threads.len() as int].filters == p.threads[i].filters
}

/// fork/clone without CLONE_THREAD: the child process starts as one thread
/// carrying exactly the parent's list (proc.rs:774; fork :1034, :1071).
/// The parent process is untouched -- fork produces the child alongside it,
/// so `p` has no post-state here.
pub open spec fn fork_post(p: Process, i: int, c: Process) -> bool {
    0 <= i < p.threads.len()
        && c.threads.len() == 1
        && c.threads[0].filters == p.threads[i].filters
}

/// execve: the calling thread survives (siblings are purged, proc.rs:1720-
/// 1761) with its filter list unchanged -- exec touches no seccomp state.
pub open spec fn exec_post(p: Process, q: Process, i: int) -> bool {
    0 <= i < p.threads.len()
        && q.threads.len() == 1
        && q.threads[0].id == p.threads[i].id
        && q.threads[0].filters == p.threads[i].filters
}

// ── S1/S4: per-thread gating, monotone accumulation ─────────────────────────

/// A denying filter in the list blocks the syscall.
pub proof fn denies_witness(fs: Seq<Filter>, nr: int, i: int)
    requires 0 <= i < fs.len(), filter_denies(fs[i], nr)
    ensures filter_list_denies(fs, nr)
{
}

/// An empty list blocks nothing.
pub proof fn denies_empty(nr: int)
    ensures !filter_list_denies(Seq::empty(), nr)
{
}

/// A list only ever grows: a denying filter stays denying after a push.
pub proof fn denies_monotone_push(fs: Seq<Filter>, f: Filter, nr: int)
    requires filter_list_denies(fs, nr)
    ensures filter_list_denies(fs.push(f), nr)
{
    broadcast use group_seq_properties;
    let k = choose|k: int| 0 <= k < fs.len() && filter_denies(fs[k], nr);
    assert(fs.push(f)[k] == fs[k]);
    assert(0 <= k < fs.push(f).len());
    assert(filter_denies(fs.push(f)[k], nr));
}

/// An install on thread `i` leaves every other thread's list, id and gating
/// decision untouched: a filter gates only the thread that owns it.
pub proof fn install_frame(p: Process, q: Process, i: int, f: Filter, j: int, nr: int)
    requires install_at(p, q, i, f), 0 <= j < p.threads.len(), j != i
    ensures
        q.threads[j].id == p.threads[j].id,
        q.threads[j].filters == p.threads[j].filters,
        gate(q, j, nr) == gate(p, j, nr)
{
}

/// The install lands on thread `i`: `f` is appended and is the new tail.
pub proof fn install_extends(p: Process, q: Process, i: int, f: Filter)
    requires install_at(p, q, i, f)
    ensures
        q.threads[i].filters == p.threads[i].filters.push(f),
        q.threads[i].filters.len() == p.threads[i].filters.len() + 1,
        q.threads[i].filters[p.threads[i].filters.len() as int] == f
{
    broadcast use group_seq_properties;
    assert(p.threads[i].filters.push(f).len() == p.threads[i].filters.len() + 1);
    assert((p.threads[i].filters.push(f))[p.threads[i].filters.len() as int] == f);
    assert(q.threads[i].filters.len() == p.threads[i].filters.len() + 1);
    assert(q.threads[i].filters[p.threads[i].filters.len() as int] == f);
}

/// An install cannot un-gate its target: filters accumulate, none is removed.
pub proof fn install_never_ungates(p: Process, q: Process, i: int, f: Filter, nr: int)
    requires install_at(p, q, i, f), gate(p, i, nr)
    ensures gate(q, i, nr)
{
    denies_monotone_push(p.threads[i].filters, f, nr);
    assert(q.threads[i].filters == p.threads[i].filters.push(f));
}

/// A denying filter gates its thread once installed.
pub proof fn install_gates(p: Process, q: Process, i: int, f: Filter, nr: int)
    requires install_at(p, q, i, f), filter_denies(f, nr)
    ensures gate(q, i, nr)
{
    broadcast use group_seq_properties;
    assert(q.threads[i].filters == p.threads[i].filters.push(f));
    assert((p.threads[i].filters.push(f))[p.threads[i].filters.len() as int] == f);
    assert(filter_denies((p.threads[i].filters.push(f))[p.threads[i].filters.len() as int], nr));
    assert(p.threads[i].filters.push(f).len() == p.threads[i].filters.len() + 1);
    assert(p.threads[i].filters.len() < q.threads[i].filters.len());
    denies_witness(q.threads[i].filters, nr, p.threads[i].filters.len() as int);
}

// ── S2: TSYNC is all-or-nothing ─────────────────────────────────────────────

/// Committed path (every handle locked): every thread receives `f`.
pub proof fn tsync_committed_all(p: Process, q: Process, f: Filter, locked: Set<int>, i: int)
    requires
        tsync_post(p, q, f, locked),
        all_lockable(p, locked),
        0 <= i < p.threads.len(),
    ensures q.threads[i].filters == p.threads[i].filters.push(f)
{
}

/// EBUSY path (some handle was not lockable): no thread receives `f`.
pub proof fn tsync_failed_none(p: Process, q: Process, f: Filter, locked: Set<int>, i: int)
    requires
        tsync_post(p, q, f, locked),
        !all_lockable(p, locked),
        0 <= i < p.threads.len(),
    ensures q.threads[i].filters == p.threads[i].filters
{
}

/// Atomicity: if ANY thread received `f`, EVERY thread did. There is no
/// state in which the pre-lock loop pushed to some threads and then EBUSYed.
pub proof fn tsync_all_or_none(
    p: Process,
    q: Process,
    f: Filter,
    locked: Set<int>,
    i: int,
    j: int,
)
    requires
        tsync_post(p, q, f, locked),
        0 <= i < p.threads.len(),
        0 <= j < p.threads.len(),
        q.threads[i].filters == p.threads[i].filters.push(f),
    ensures q.threads[j].filters == p.threads[j].filters.push(f)
{
    broadcast use group_seq_properties;
    if all_lockable(p, locked) {
    } else {
        assert(q.threads[i].filters == p.threads[i].filters);
        assert(p.threads[i].filters.push(f).len() == p.threads[i].filters.len() + 1);
        assert(q.threads[i].filters.len() == p.threads[i].filters.len() + 1);
        assert(false);
    }
}

/// The committed path appends `f`, so every thread's list ends with `f`.
pub proof fn tsync_tail(p: Process, q: Process, f: Filter, locked: Set<int>, i: int)
    requires
        tsync_post(p, q, f, locked),
        all_lockable(p, locked),
        0 <= i < p.threads.len(),
    ensures q.threads[i].filters[p.threads[i].filters.len() as int] == f
{
    broadcast use group_seq_properties;
    tsync_committed_all(p, q, f, locked, i);
    assert(p.threads[i].filters.push(f).len() == p.threads[i].filters.len() + 1);
    assert((p.threads[i].filters.push(f))[p.threads[i].filters.len() as int] == f);
    assert(q.threads[i].filters[p.threads[i].filters.len() as int] == f);
}

// ── S3: fork/clone inheritance ──────────────────────────────────────────────

/// clone(CLONE_THREAD): the new thread starts with exactly the caller's
/// list, so it is gated identically.
pub proof fn clone_inherits(p: Process, q: Process, i: int, new_tid: int, nr: int)
    requires clone_thread_post(p, q, i, new_tid)
    ensures
        q.threads[p.threads.len() as int].id == new_tid,
        q.threads[p.threads.len() as int].filters == p.threads[i].filters,
        gate(q, p.threads.len() as int, nr) == gate(p, i, nr)
{
}

/// clone(CLONE_THREAD) leaves existing threads alone: the parent keeps its
/// filters, the child got a copy.
pub proof fn clone_preserves_existing(
    p: Process,
    q: Process,
    i: int,
    new_tid: int,
    j: int,
    nr: int,
)
    requires clone_thread_post(p, q, i, new_tid), 0 <= j < p.threads.len()
    ensures
        q.threads[j].filters == p.threads[j].filters,
        gate(q, j, nr) == gate(p, j, nr)
{
}

/// fork/clone without CLONE_THREAD: the child's only thread starts with
/// exactly the parent's list and is gated identically.
pub proof fn fork_inherits(p: Process, c: Process, i: int, nr: int)
    requires fork_post(p, i, c)
    ensures
        c.threads[0].filters == p.threads[i].filters,
        gate(c, 0, nr) == gate(p, i, nr)
{
}

/// execve: the surviving caller keeps its list and therefore its gate.
pub proof fn exec_keeps_caller(p: Process, q: Process, i: int, nr: int)
    requires exec_post(p, q, i)
    ensures
        q.threads[0].filters == p.threads[i].filters,
        gate(q, 0, nr) == gate(p, i, nr)
{
}

// ── Witness: the historical process-wide design ────────────────────────────

pub spec const MAIN_TID: int = 1;
pub spec const LOADER_TID: int = 2;
pub spec const SYS_READ: int = 0;

/// A filter that kills on `read` and allows everything else.
pub open spec fn deny_read_filter() -> Filter {
    Filter { deny_lo: SYS_READ, deny_hi: SYS_READ + 1 }
}

/// The pre-fix design: one filter list on the Process, shared by all threads
/// (before `Thread.seccomp` existed the list lived on `Process`).
pub struct OldProcess {
    pub filters: Seq<Filter>,
}

pub open spec fn old_install(p: OldProcess, f: Filter) -> OldProcess {
    OldProcess { filters: p.filters.push(f) }
}

/// Every thread is gated by the one process-wide list -- `_tid` cannot
/// matter, which is exactly the bug: a loader thread's sandbox gates the
/// whole application.
pub open spec fn old_gate(p: OldProcess, _tid: int, nr: int) -> bool {
    filter_list_denies(p.filters, nr)
}

/// Fixed-design starting state: two threads (main, loader), no filters.
pub open spec fn two_thread_process() -> Process {
    Process {
        threads: seq![
            Thread { id: MAIN_TID, filters: Seq::empty() },
            Thread { id: LOADER_TID, filters: Seq::empty() },
        ],
    }
}

/// After the loader thread (index 1) installs `deny_read_filter`.
pub open spec fn loader_sandboxed() -> Process {
    Process {
        threads: seq![
            Thread { id: MAIN_TID, filters: Seq::empty() },
            Thread { id: LOADER_TID, filters: seq![deny_read_filter()] },
        ],
    }
}

/// OLD design: the loader's install gates BOTH threads -- the historical
/// "image loader's sandbox kills its host application" (tasks.rs:1092-1095).
pub proof fn old_design_witness()
    ensures
        old_gate(
            old_install(OldProcess { filters: Seq::empty() }, deny_read_filter()),
            MAIN_TID,
            SYS_READ,
        ),
        old_gate(
            old_install(OldProcess { filters: Seq::empty() }, deny_read_filter()),
            LOADER_TID,
            SYS_READ,
        ),
{
    assert(Seq::empty().push(deny_read_filter()).len() == 1);
    assert(Seq::empty().push(deny_read_filter())[0] == deny_read_filter());
    denies_witness(Seq::empty().push(deny_read_filter()), SYS_READ, 0);
}

/// FIXED design: the same install lands on the loader thread only -- the
/// main thread is not gated, the loader is.
pub proof fn new_design_witness()
    ensures
        loader_sandboxed().threads[1].filters
            == two_thread_process().threads[1].filters.push(deny_read_filter()),
        loader_sandboxed().threads[0].filters == two_thread_process().threads[0].filters,
        gate(loader_sandboxed(), 1, SYS_READ),
        !gate(loader_sandboxed(), 0, SYS_READ),
{
    broadcast use group_seq_properties;
    assert(loader_sandboxed().threads[0].filters == Seq::<Filter>::empty());
    assert(loader_sandboxed().threads[1].filters == Seq::empty().push(deny_read_filter()));
    assert(loader_sandboxed().threads[1].filters.len() == 1);
    assert(loader_sandboxed().threads[1].filters[0] == deny_read_filter());
    denies_empty(SYS_READ);
    denies_witness(loader_sandboxed().threads[1].filters, SYS_READ, 0);
}

fn main() {}

} // verus!
