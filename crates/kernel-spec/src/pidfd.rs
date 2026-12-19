//! Formal verification of the pidfd / child-watch protocol (AGENTS.md §13).
//! Standalone abstract model (audit C1: unlinked to the kernel binary) of
//! `fs/pidfd.rs` and the pidfd arms in `syscalls/proc.rs`, `epoll.rs`,
//! `fsio/poll.rs`. `PROCESS_TABLE` is `Map<int, ProcState>`: `Running` = any
//! present non-Zombie status (epoll.rs:1571), `Zombie(code)` = exited but
//! retained (pidfd_open resolves it, proc.rs:252-264), `Reaped` = removed at
//! reap (proc.rs:1564, :1302); `state_of` maps absence to `Reaped`,
//! `well_formed` forbids storing one. `pidfd_open` (proc.rs:255-283) = ESRCH
//! iff pid <= 0 or absent. `pidfd_exited` (epoll.rs:1565-1576; poll.rs:339-
//! 347) = readable iff ABSENT (reaped) or Zombie: "exited", NOT "status
//! unconsumed" -- reaping removes the pid and poll stays readable. `waitid`
//! on the pidfd parks on a live target (PendingBlock::ChildWait,
//! proc.rs:1629), delivers a Zombie's status exactly once while reaping,
//! ECHILD otherwise (proc.rs:1486-1488, :1538-1539). NOTE: shipped waitid
//! rejects idtype > P_PGID with EINVAL (proc.rs:1455-1460; Linux P_PIDFD =
//! 3): the P_PIDFD half is the intended protocol, not current behaviour.

use vstd::prelude::*;

verus! {

/// Exit-relevant process state (see the module header).
pub enum ProcState { Running, Zombie(int), Reaped }
/// What one waitid on the pidfd did.
pub enum WaitOutcome { Parked, Status(int), Echild }
pub struct WaitStep { pub table: Map<int, ProcState>, pub outcome: WaitOutcome }

/// Table state of `pid`; absence is `Reaped` (the kernel removes the entry).
pub open spec fn state_of(table: Map<int, ProcState>, pid: int) -> ProcState {
    if table.dom().contains(pid) { table[pid] } else { ProcState::Reaped }
}

/// The kernel never stores an explicit `Reaped` entry: reaping removes.
pub open spec fn well_formed(table: Map<int, ProcState>) -> bool {
    forall|pid: int| #[trigger] table.dom().contains(pid) ==> table[pid] != ProcState::Reaped
}

/// `pidfd_open` (proc.rs:255-283): `None` = ESRCH (bad pid or absent);
/// flags != 0 (EINVAL) is not modelled.
pub open spec fn pidfd_open(table: Map<int, ProcState>, pid: int) -> Option<int> {
    if pid <= 0 || !table.dom().contains(pid) { Option::None } else { Option::Some(pid) }
}

/// Poll readiness: exited iff Zombie or Reaped (:1565-1576).
pub open spec fn pidfd_exited(table: Map<int, ProcState>, pid: int) -> bool {
    match state_of(table, pid) {
        ProcState::Running => false,
        ProcState::Zombie(_) => true,
        ProcState::Reaped => true,
    }
}

/// One waitid on the pidfd: park on a live target, deliver+reap a Zombie's
/// status, ECHILD otherwise.
pub open spec fn waitid(table: Map<int, ProcState>, pid: int) -> WaitStep {
    if !table.dom().contains(pid) {
        WaitStep { table: table, outcome: WaitOutcome::Echild }
    } else {
        match table[pid] {
            ProcState::Zombie(code) => WaitStep {
                table: table.remove(pid), outcome: WaitOutcome::Status(code),
            },
            ProcState::Running => WaitStep { table: table, outcome: WaitOutcome::Parked },
            ProcState::Reaped => WaitStep { table: table.remove(pid), outcome: WaitOutcome::Echild },
        }
    }
}

/// Number of exit statuses delivered by `n` successive waits on `pid`.
pub open spec fn delivered_count(table: Map<int, ProcState>, pid: int, n: int) -> nat
    decreases n,
{
    if n <= 0 {
        0
    } else {
        let step = waitid(table, pid);
        let rest = delivered_count(step.table, pid, n - 1);
        match step.outcome {
            WaitOutcome::Status(_) => 1 + rest,
            _ => rest,
        }
    }
}

// ── Proofs ──────────────────────────────────────────────────────────────
/// INVARIANT 1: waitid on a live target parks -- no status, no change.
pub proof fn waitid_parks_on_live(table: Map<int, ProcState>, pid: int)
    requires state_of(table, pid) == ProcState::Running,
    ensures waitid(table, pid).outcome == WaitOutcome::Parked,
        waitid(table, pid).table == table,
{
    assert(table.dom().contains(pid));
    assert(table[pid] == ProcState::Running);
}

/// INVARIANT 4: a reaped pid is absent, so pidfd_open fails it.
pub proof fn pidfd_open_reaped_fails(table: Map<int, ProcState>, pid: int)
    requires well_formed(table), pid > 0,
        state_of(table, pid) == ProcState::Reaped,
    ensures pidfd_open(table, pid) == Option::None,
{
    if table.dom().contains(pid) {
        assert(table[pid] != ProcState::Reaped);
        assert(false);
    }
}

/// INVARIANT 2 (step): a delivered status reaps the process (Zombie ->
/// Reaped), so the very next wait returns ECHILD.
pub proof fn second_wait_echild(table: Map<int, ProcState>, pid: int, code: int)
    requires waitid(table, pid).outcome == WaitOutcome::Status(code),
    ensures waitid(waitid(table, pid).table, pid).outcome == WaitOutcome::Echild,
{
    broadcast use vstd::map::group_map_lemmas;
    let step = waitid(table, pid);
    if !table.dom().contains(pid) {
        assert(step.outcome == WaitOutcome::Echild);
        assert(false);
    }
    match table[pid] {
        ProcState::Zombie(c) => {
            assert(step.outcome == WaitOutcome::Status(c));
            assert(step.table == table.remove(pid));
            assert(!step.table.dom().contains(pid));
        }
        ProcState::Running => { assert(step.outcome == WaitOutcome::Parked); assert(false); }
        ProcState::Reaped => { assert(step.outcome == WaitOutcome::Echild); assert(false); }
    }
}

/// Once absent, every further wait is ECHILD and changes nothing.
pub proof fn delivered_count_absent(table: Map<int, ProcState>, pid: int, n: int)
    requires n >= 0, !table.dom().contains(pid),
    ensures delivered_count(table, pid, n) == 0,
    decreases n,
{
    if n > 0 {
        delivered_count_absent(table, pid, n - 1);
    }
}

/// INVARIANT 2 (total form): across any number of waits, at most one status
/// is ever returned for one process.
pub proof fn delivered_count_le_one(table: Map<int, ProcState>, pid: int, n: int)
    requires n >= 0,
    ensures delivered_count(table, pid, n) <= 1,
    decreases n,
{
    broadcast use vstd::map::group_map_lemmas;
    if n > 0 {
        let step = waitid(table, pid);
        delivered_count_le_one(step.table, pid, n - 1);
        match step.outcome {
            WaitOutcome::Status(code) => {
                assert(table.dom().contains(pid));
                assert(table[pid] == ProcState::Zombie(code));
                assert(step.table == table.remove(pid));
                assert(!step.table.dom().contains(pid));
                delivered_count_absent(step.table, pid, n - 1);
            }
            _ => {}
        }
    }
}

/// INVARIANT 3: consuming the status does not clear poll readiness -- the
/// pidfd is readable iff the target is exited, before and after the wait
/// (level-triggered on exit: after the reap the target is `Reaped` and poll
/// still reports readable, `None => true`).
pub proof fn poll_readiness_survives_wait(table: Map<int, ProcState>, pid: int)
    requires well_formed(table),
    ensures pidfd_exited(waitid(table, pid).table, pid) == pidfd_exited(table, pid),
{
    broadcast use vstd::map::group_map_lemmas;
    if table.dom().contains(pid) {
        match table[pid] {
            ProcState::Zombie(code) => {
                assert(waitid(table, pid).table == table.remove(pid));
                assert(!table.remove(pid).dom().contains(pid));
                assert(state_of(table.remove(pid), pid) == ProcState::Reaped);
                assert(pidfd_exited(table, pid));
                assert(pidfd_exited(table.remove(pid), pid));
            }
            ProcState::Running => {
                assert(waitid(table, pid).table == table);
                assert(!pidfd_exited(table, pid));
            }
            ProcState::Reaped => { assert(table[pid] != ProcState::Reaped); assert(false); }
        }
    } else {
        assert(state_of(table, pid) == ProcState::Reaped);
        assert(waitid(table, pid).table == table);
        assert(pidfd_exited(table, pid));
    }
}

fn main() {}

} // verus!
