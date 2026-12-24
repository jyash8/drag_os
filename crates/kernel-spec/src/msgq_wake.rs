//! Formal model of the SysV message-queue block/wake path: `sys_msgsnd` /
//! `sys_msgrcv` / `msgctl(IPC_RMID)` (`crates/kernel/src/ipc/sysv.rs`) against
//! the `PIPE_WAKE_SEQ` register-then-recheck park protocol
//! (`crates/kernel/src/tasks/wait.rs`, `crates/kernel/src/smp.rs`).
//!
//! Bug class modelled: a receiver checks the queue under `q.msgs`, a sender
//! queues a matching message between that check and the park, and the wake is
//! slept through. Pre-fix `sysv.rs` had no baseline and returned EINTR on
//! resume without re-checking; the fixed path records `PIPE_WAKE_SEQ` before
//! the check and re-checks it after registering (`smp.rs:2694-2714`), so a
//! racing send either is drained by the waker or self-resumes the park.
//!
//! Also modelled: the broadcast wake (`wake_pipe_waiters`, `wait.rs:635-675`)
//! is taken only after `q.msgs` is dropped (AGENTS.md §1: `q.msgs` is a leaf),
//! and `IPC_RMID` marks the queue under the lock and then wakes everyone so a
//! retry leaves with EIDRM.
//!
//! Standalone hand-copied model (AGENTS.md §13, audit C1): it is not linked
//! against the kernel. Invariant list, kernel map, witnesses and unmodelled
//! scope are in `artifacts/abi/MSGQ-VERUS.md`.
//!
//! Run: `/home/jyash8/.cargo/bin/verus crates/kernel-spec/src/msgq_wake.rs --verify-root`

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;
use vstd::set::*;
use vstd::map::*;

verus! {

// ════════════════════════════════════════════════════════════════════════════
// Data
// ════════════════════════════════════════════════════════════════════════════

/// Default `q_qbytes` of a new queue (`sysv.rs:674`; Linux `MSGMNB`).
pub spec const MSGMNB: int = 16384;

/// One queued message (Linux `struct msg_msg` as far as the model needs it).
pub struct Msg {
    /// `m_type`; must be > 0 on send (`sysv.rs:741-743`).
    pub mtype: int,
    /// Text length in bytes (`m_ts`), charged against `q_qbytes`.
    pub len: int,
    /// Send-order stamp, strictly increasing; FIFO is stated over it.
    pub serial: int,
}

/// `MsgQueue` (`sysv.rs:611-623`): the queue plus the broadcast wait sets.
pub struct Queue {
    /// `q.msgs`: queued messages, FIFO (a `VecDeque<SysvMsg>`).
    pub msgs: Seq<Msg>,
    /// `q.qbytes` (16384 by default, `sysv.rs:674`).
    pub max_bytes: int,
    /// Count cap on queued messages (Linux `msg_fits_inqueue` also caps
    /// `q_qnum` by `q_qbytes`).
    pub max_msgs: int,
    /// Threads parked in `msgrcv`.
    pub waiters_r: Set<int>,
    /// Threads parked in `msgsnd`.
    pub waiters_w: Set<int>,
    /// `PIPE_WAKE_SEQ`: bumped by every broadcast wake (`wait.rs:643`).
    pub seq: int,
}

/// A thread's block state. `Blocked(round)` carries the wake sequence the
/// thread parked at (the baseline it recorded before its readiness check).
pub enum ThreadState {
    Running,
    Blocked(int),
}

/// The whole model state.
pub struct St {
    pub q: Queue,
    /// `q.marked`: set by `IPC_RMID` under `q.msgs` (`sysv.rs:936`).
    pub marked: bool,
    /// Ghost: is `q.msgs` held by the waker right now (M2).
    pub locked: bool,
    /// Ghost: a wake ran while `locked` (M2's violation flag).
    pub wake_under_lock: bool,
    /// `Thread.pipe_seq_baseline` per thread (`wait.rs:28-34`, `sysv.rs:711`).
    pub baseline: Map<int, int>,
    /// Delivered messages in delivery order (M3's log).
    pub log: Seq<Msg>,
    /// Next send-order stamp (freshness of the queue order).
    pub next_serial: int,
}

/// Return value of one syscall segment.
pub enum OpResult {
    Ok,
    Delivered,
    Parked,
    Eagain,
    Enomsg,
    Eidrm,
}

pub struct Step {
    pub st: St,
    pub res: OpResult,
}

// ════════════════════════════════════════════════════════════════════════════
// Constructors and accessors
// ════════════════════════════════════════════════════════════════════════════

pub open spec fn mk_q(
    msgs: Seq<Msg>,
    max_bytes: int,
    max_msgs: int,
    waiters_r: Set<int>,
    waiters_w: Set<int>,
    seq: int,
) -> Queue {
    Queue {
        msgs: msgs,
        max_bytes: max_bytes,
        max_msgs: max_msgs,
        waiters_r: waiters_r,
        waiters_w: waiters_w,
        seq: seq,
    }
}

pub open spec fn mk_st(
    q: Queue,
    marked: bool,
    locked: bool,
    wake_under_lock: bool,
    baseline: Map<int, int>,
    log: Seq<Msg>,
    next_serial: int,
) -> St {
    St {
        q: q,
        marked: marked,
        locked: locked,
        wake_under_lock: wake_under_lock,
        baseline: baseline,
        log: log,
        next_serial: next_serial,
    }
}

pub open spec fn q_with(
    q: Queue,
    msgs: Seq<Msg>,
    waiters_r: Set<int>,
    waiters_w: Set<int>,
    seq: int,
) -> Queue {
    mk_q(msgs, q.max_bytes, q.max_msgs, waiters_r, waiters_w, seq)
}

pub open spec fn q_push(q: Queue, m: Msg) -> Queue {
    q_with(q, q.msgs.push(m), q.waiters_r, q.waiters_w, q.seq)
}

pub open spec fn q_remove(q: Queue, k: int) -> Queue {
    q_with(q, remove_at(q.msgs, k), q.waiters_r, q.waiters_w, q.seq)
}

pub open spec fn q_register_r(q: Queue, t: int) -> Queue {
    q_with(q, q.msgs, q.waiters_r.insert(t), q.waiters_w, q.seq)
}

pub open spec fn q_register_w(q: Queue, t: int) -> Queue {
    q_with(q, q.msgs, q.waiters_r, q.waiters_w.insert(t), q.seq)
}

pub open spec fn q_unregister_r(q: Queue, t: int) -> Queue {
    q_with(q, q.msgs, q.waiters_r.remove(t), q.waiters_w, q.seq)
}

pub open spec fn q_unregister_w(q: Queue, t: int) -> Queue {
    q_with(q, q.msgs, q.waiters_r, q.waiters_w.remove(t), q.seq)
}

pub open spec fn q_wake(q: Queue) -> Queue {
    q_with(q, q.msgs, Set::empty(), Set::empty(), q.seq + 1)
}

pub open spec fn with_q(s: St, q: Queue) -> St {
    mk_st(q, s.marked, s.locked, s.wake_under_lock, s.baseline, s.log, s.next_serial)
}

pub open spec fn with_marked(s: St, b: bool) -> St {
    mk_st(s.q, b, s.locked, s.wake_under_lock, s.baseline, s.log, s.next_serial)
}

pub open spec fn with_locked(s: St, b: bool) -> St {
    mk_st(s.q, s.marked, b, s.wake_under_lock, s.baseline, s.log, s.next_serial)
}

pub open spec fn with_wul(s: St, b: bool) -> St {
    mk_st(s.q, s.marked, s.locked, b, s.baseline, s.log, s.next_serial)
}

pub open spec fn with_baseline(s: St, m: Map<int, int>) -> St {
    mk_st(s.q, s.marked, s.locked, s.wake_under_lock, m, s.log, s.next_serial)
}

pub open spec fn with_log(s: St, l: Seq<Msg>) -> St {
    mk_st(s.q, s.marked, s.locked, s.wake_under_lock, s.baseline, l, s.next_serial)
}

pub open spec fn with_next(s: St, n: int) -> St {
    mk_st(s.q, s.marked, s.locked, s.wake_under_lock, s.baseline, s.log, n)
}

/// A fresh queue: empty, 16384 bytes, no waiters, sequence 0.
pub open spec fn init() -> St {
    mk_st(
        mk_q(seq![], MSGMNB, MSGMNB, Set::empty(), Set::empty(), 0),
        false,
        false,
        false,
        Map::empty(),
        seq![],
        0,
    )
}

/// The baseline recorded by the thread's last check, or -1 when it never
/// checked (never equal to a real sequence number).
pub open spec fn baseline_of(s: St, t: int) -> int {
    if s.baseline.dom().contains(t) {
        s.baseline[t]
    } else {
        -1
    }
}

/// Per-thread block-state view: a thread in a wait set is `Blocked(round)`
/// with `round` the baseline it parked at; otherwise `Running`.
pub open spec fn thread_state(s: St, t: int) -> ThreadState {
    if blocked_r(s, t) || blocked_w(s, t) {
        ThreadState::Blocked(baseline_of(s, t))
    } else {
        ThreadState::Running
    }
}

pub proof fn parked_view(s: St, t: int)
    requires blocked_r(s, t),
    ensures thread_state(s, t) == ThreadState::Blocked(baseline_of(s, t)),
{
}

// ════════════════════════════════════════════════════════════════════════════
// Message selection -- Linux find_msg (`sysv.rs:825-842`)
// ════════════════════════════════════════════════════════════════════════════

pub open spec fn msg_matches(m: Msg, msgtyp: int) -> bool {
    if msgtyp == 0 {
        true
    } else if msgtyp > 0 {
        m.mtype == msgtyp
    } else {
        m.mtype <= -msgtyp
    }
}

/// `msgtyp >= 0`: first message in queue order that matches.
pub open spec fn pick_pos_at(msgs: Seq<Msg>, msgtyp: int, i: int) -> Option<int>
    decreases msgs.len() as int - i,
{
    if i >= msgs.len() {
        None
    } else if msg_matches(msgs[i], msgtyp) {
        Some(i)
    } else {
        pick_pos_at(msgs, msgtyp, i + 1)
    }
}

pub open spec fn pick_pos(msgs: Seq<Msg>, msgtyp: int) -> Option<int> {
    pick_pos_at(msgs, msgtyp, 0)
}

/// `msgtyp < 0`: first occurrence of the lowest type `<= limit`, scanned
/// right-to-left (ties keep the leftmost occurrence, exactly like find_msg's
/// left-to-right strict-`<` scan).
pub open spec fn pick_neg_from(msgs: Seq<Msg>, limit: int, i: int, best: int) -> Option<int>
    decreases i + 1,
{
    if i < 0 {
        if best < 0 {
            None
        } else {
            Some(best)
        }
    } else if msgs[i].mtype <= limit && (best < 0 || msgs[i].mtype <= msgs[best].mtype) {
        pick_neg_from(msgs, limit, i - 1, i)
    } else {
        pick_neg_from(msgs, limit, i - 1, best)
    }
}

pub open spec fn pick_neg(msgs: Seq<Msg>, limit: int) -> Option<int> {
    pick_neg_from(msgs, limit, msgs.len() as int - 1, -1)
}

pub open spec fn pick(msgs: Seq<Msg>, msgtyp: int) -> Option<int> {
    if msgtyp >= 0 {
        pick_pos(msgs, msgtyp)
    } else {
        pick_neg(msgs, -msgtyp)
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Lock, wake and park primitives
// ════════════════════════════════════════════════════════════════════════════

pub open spec fn blocked_r(s: St, t: int) -> bool {
    s.q.waiters_r.contains(t)
}

pub open spec fn blocked_w(s: St, t: int) -> bool {
    s.q.waiters_w.contains(t)
}

pub open spec fn blocked(s: St, t: int) -> bool {
    blocked_r(s, t) || blocked_w(s, t)
}

pub open spec fn take_lock(s: St) -> St {
    with_locked(s, true)
}

pub open spec fn drop_lock(s: St) -> St {
    with_locked(s, false)
}

/// `wake_pipe_waiters` (`wait.rs:635-675`): bump the sequence, drain every
/// waiter (broadcast). The `wake_under_lock` ghost records a wake that ran
/// while `q.msgs` was still held -- the lock-order inversion of M2.
pub open spec fn wake_all(s: St) -> St {
    let s1 = with_q(s, q_wake(s.q));
    with_wul(s1, s1.wake_under_lock || s1.locked)
}

/// Total queued bytes: `q.cbytes` (`sysv.rs:617`).
pub open spec fn bytes_from(msgs: Seq<Msg>, i: int) -> int
    decreases msgs.len() as int - i,
{
    if i >= msgs.len() {
        0
    } else {
        msgs[i].len + bytes_from(msgs, i + 1)
    }
}

pub open spec fn total_bytes(msgs: Seq<Msg>) -> int {
    bytes_from(msgs, 0)
}

/// `msg_fits_inqueue` (`sysv.rs:770-776`): byte budget *and* count cap.
pub open spec fn fits(s: St, len: int) -> bool {
    total_bytes(s.q.msgs) + len <= s.q.max_bytes
        && s.q.msgs.len() + 1 <= s.q.max_msgs
}

// ════════════════════════════════════════════════════════════════════════════
// Syscall segments
// ════════════════════════════════════════════════════════════════════════════

/// One `sys_msgsnd` attempt (`sysv.rs:755-800`): record the baseline, decide
/// under `q.msgs`, and if the message was queued, wake **after** unlocking.
pub open spec fn send_check(s: St, t: int, mtype: int, len: int, nb: bool) -> Step {
    if blocked(s, t) {
        // A parked thread cannot execute a syscall; the model stutters.
        Step { st: s, res: OpResult::Parked }
    } else {
        let s0 = with_baseline(s, s.baseline.insert(t, s.q.seq));
        let s1 = take_lock(s0);
        if s1.marked {
            Step { st: drop_lock(s1), res: OpResult::Eidrm }
        } else if fits(s1, len) {
            let m = Msg { mtype: mtype, len: len, serial: s1.next_serial };
            let s2 = with_q(with_next(s1, s1.next_serial + 1), q_push(s1.q, m));
            let s3 = drop_lock(s2);
            Step { st: wake_all(s3), res: OpResult::Ok }
        } else if nb {
            Step { st: drop_lock(s1), res: OpResult::Eagain }
        } else {
            Step { st: drop_lock(s1), res: OpResult::Parked }
        }
    }
}

/// One `sys_msgrcv` attempt (`sysv.rs:811-898`): record the baseline, decide
/// under `q.msgs`, then deliver-and-wake or report why not.
pub open spec fn recv_check(s: St, t: int, msgtyp: int, nb: bool) -> Step {
    if blocked(s, t) {
        Step { st: s, res: OpResult::Parked }
    } else {
        let s0 = with_baseline(s, s.baseline.insert(t, s.q.seq));
        let s1 = take_lock(s0);
        match pick(s1.q.msgs, msgtyp) {
            Some(k) => {
                let m = s1.q.msgs[k];
                let s2 = with_log(with_q(s1, q_remove(s1.q, k)), s1.log.push(m));
                let s3 = drop_lock(s2);
                Step { st: wake_all(s3), res: OpResult::Delivered }
            }
            None => {
                if s1.marked {
                    Step { st: drop_lock(s1), res: OpResult::Eidrm }
                } else if nb {
                    Step { st: drop_lock(s1), res: OpResult::Enomsg }
                } else {
                    Step { st: drop_lock(s1), res: OpResult::Parked }
                }
            }
        }
    }
}

/// The `PipeWait` park arm (`smp.rs:2694-2714`): register, then compare the
/// sequence with the recorded baseline. Equal -> sleep; changed -> the arm
/// removes itself and resumes (the caller's loop re-checks readiness).
pub open spec fn park_r(s: St, t: int) -> St {
    if blocked(s, t) {
        s
    } else {
        let s1 = with_q(s, q_register_r(s.q, t));
        if s1.q.seq == baseline_of(s1, t) {
            s1
        } else {
            with_q(s1, q_unregister_r(s1.q, t))
        }
    }
}

pub open spec fn park_w(s: St, t: int) -> St {
    if blocked(s, t) {
        s
    } else {
        let s1 = with_q(s, q_register_w(s.q, t));
        if s1.q.seq == baseline_of(s1, t) {
            s1
        } else {
            with_q(s1, q_unregister_w(s1.q, t))
        }
    }
}

/// `msgctl(IPC_RMID)` (`sysv.rs:929-946`): mark under the lock, drop it,
/// then wake so every waiter retries and observes `marked`.
pub open spec fn ctl_rmid(s: St) -> St {
    let s1 = take_lock(s);
    let s2 = with_marked(s1, true);
    let s3 = drop_lock(s2);
    wake_all(s3)
}

// ════════════════════════════════════════════════════════════════════════════
// Pre-fix counterfactuals (for the witnesses)
// ════════════════════════════════════════════════════════════════════════════

/// Pre-fix send shape: wake while `q.msgs` is still held.
pub open spec fn send_under_lock(s: St, m: Msg) -> St {
    let s1 = take_lock(s);
    let s2 = with_q(s1, q_push(s1.q, m));
    wake_all(s2)
}

/// Pre-fix park shape: register and sleep, no sequence re-check.
pub open spec fn park_r_no_recheck(s: St, t: int) -> St {
    with_q(s, q_register_r(s.q, t))
}

/// A receiver asleep while a message it would accept is queued.
pub open spec fn bad_park(s: St, t: int, msgtyp: int) -> bool {
    blocked_r(s, t) && matches!(pick(s.q.msgs, msgtyp), Some(_))
}

// ════════════════════════════════════════════════════════════════════════════
// Invariants
// ════════════════════════════════════════════════════════════════════════════

/// Two messages share a type (the trigger term of the FIFO quantifiers).
pub open spec fn same_type(a: Msg, b: Msg) -> bool {
    a.mtype == b.mtype
}

/// `a` was sent before `b` (the trigger term of the queue-order quantifier).
pub open spec fn serial_lt(a: Msg, b: Msg) -> bool {
    a.serial < b.serial
}

/// Queue order: send stamps strictly increase along the queue.
pub open spec fn ordered(msgs: Seq<Msg>) -> bool {
    forall|i: int, j: int| 0 <= i < j < msgs.len() ==> #[trigger] serial_lt(msgs[i], msgs[j])
}

/// M3: deliveries of one type have increasing send stamps.
pub open spec fn fifo_log(log: Seq<Msg>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < log.len() && #[trigger] same_type(log[i], log[j])
            ==> serial_lt(log[i], log[j])
}

/// Inductive strengthening of `fifo_log`: every queued message of a type is
/// newer than every delivered message of that type.
pub open spec fn cut_of(log: Seq<Msg>, msgs: Seq<Msg>) -> bool {
    forall|i: int, j: int|
        0 <= i < log.len() && 0 <= j < msgs.len() && #[trigger] same_type(log[i], msgs[j])
            ==> serial_lt(log[i], msgs[j])
}

/// Send stamps are below the next stamp to hand out.
pub open spec fn fresh_of(log: Seq<Msg>, msgs: Seq<Msg>, next: int) -> bool {
    &&& forall|i: int| 0 <= i < msgs.len() ==> msgs[i].serial < next
    &&& forall|i: int| 0 <= i < log.len() ==> log[i].serial < next
}

/// The state invariant: M3's FIFO obligations plus M2's no-inversion flag.
pub open spec fn wf(s: St) -> bool {
    &&& ordered(s.q.msgs)
    &&& fifo_log(s.log)
    &&& cut_of(s.log, s.q.msgs)
    &&& fresh_of(s.log, s.q.msgs, s.next_serial)
    &&& !s.wake_under_lock
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: message selection
// ════════════════════════════════════════════════════════════════════════════

pub proof fn pick_pos_at_some(msgs: Seq<Msg>, msgtyp: int, i: int, b: int)
    requires
        0 <= i <= msgs.len(),
        pick_pos_at(msgs, msgtyp, i) == Some(b),
    ensures
        0 <= b < msgs.len(),
        msg_matches(msgs[b], msgtyp),
        forall|j: int| i <= j < b ==> !msg_matches(msgs[j], msgtyp),
    decreases msgs.len() as int - i,
{
    if i >= msgs.len() {
    } else if msg_matches(msgs[i], msgtyp) {
        assert(b == i);
    } else {
        pick_pos_at_some(msgs, msgtyp, i + 1, b);
        assert forall|j: int| i <= j < b implies !msg_matches(msgs[j], msgtyp) by {
            if j != i {
                assert(i + 1 <= j);
            }
        }
    }
}

pub proof fn pick_pos_first(msgs: Seq<Msg>, msgtyp: int, b: int)
    requires
        msgtyp >= 0,
        pick_pos(msgs, msgtyp) == Some(b),
    ensures
        0 <= b < msgs.len(),
        forall|j: int| 0 <= j < b ==> msgs[j].mtype != msgs[b].mtype,
{
    pick_pos_at_some(msgs, msgtyp, 0, b);
    if msgtyp == 0 {
        if b > 0 {
            assert(!msg_matches(msgs[0], 0));
            assert(false);
        }
        assert(b == 0);
    } else {
        assert(msgs[b].mtype == msgtyp);
        assert forall|j: int| 0 <= j < b implies msgs[j].mtype != msgs[b].mtype by {
            assert(!msg_matches(msgs[j], msgtyp));
        }
    }
}

/// Carried invariant of the right-to-left negative-type scan: `best` is an
/// eligible index and nothing between the cursor and it has its type.
pub open spec fn neg_scan_ok(msgs: Seq<Msg>, limit: int, i: int, best: int) -> bool {
    &&& (best < 0 || (0 <= best < msgs.len() && msgs[best].mtype <= limit))
    &&& (best < 0 || forall|j: int| i < j < best ==> msgs[j].mtype != msgs[best].mtype)
}

pub proof fn neg_scan_step(msgs: Seq<Msg>, limit: int, i: int, best: int)
    requires
        0 <= i < msgs.len(),
        neg_scan_ok(msgs, limit, i, best),
    ensures
        neg_scan_ok(
            msgs,
            limit,
            i - 1,
            if msgs[i].mtype <= limit && (best < 0 || msgs[i].mtype <= msgs[best].mtype) {
                i
            } else {
                best
            },
        ),
{
    if msgs[i].mtype <= limit && (best < 0 || msgs[i].mtype <= msgs[best].mtype) {
        // replaced: the new best is i and the window (i-1, i) is empty
        assert(neg_scan_ok(msgs, limit, i - 1, i));
    } else {
        assert(best >= 0 ==> msgs[i].mtype != msgs[best].mtype);
        assert forall|j: int| i - 1 < j < best implies msgs[j].mtype != msgs[best].mtype by {
            if j != i {
                assert(i < j < best);
            }
        }
    }
}

pub proof fn neg_first(msgs: Seq<Msg>, limit: int, i: int, best: int, b: int)
    requires
        -1 <= i < msgs.len(),
        neg_scan_ok(msgs, limit, i, best),
        pick_neg_from(msgs, limit, i, best) == Some(b),
    ensures
        0 <= b < msgs.len(),
        msgs[b].mtype <= limit,
        forall|j: int| 0 <= j < b ==> msgs[j].mtype != msgs[b].mtype,
    decreases i + 1,
{
    if i < 0 {
        assert(b == best);
    } else if msgs[i].mtype <= limit && (best < 0 || msgs[i].mtype <= msgs[best].mtype) {
        neg_scan_step(msgs, limit, i, best);
        neg_first(msgs, limit, i - 1, i, b);
    } else {
        neg_scan_step(msgs, limit, i, best);
        neg_first(msgs, limit, i - 1, best, b);
    }
}

pub proof fn pick_neg_first(msgs: Seq<Msg>, limit: int, b: int)
    requires pick_neg(msgs, limit) == Some(b),
    ensures
        0 <= b < msgs.len(),
        msgs[b].mtype <= limit,
        forall|j: int| 0 <= j < b ==> msgs[j].mtype != msgs[b].mtype,
{
    if msgs.len() == 0 {
        assert(false);
    } else {
        neg_first(msgs, limit, msgs.len() as int - 1, -1, b);
    }
}

/// The selection returns the first occurrence of its own type -- M3's input.
pub proof fn pick_first_of_type(msgs: Seq<Msg>, msgtyp: int, b: int)
    requires pick(msgs, msgtyp) == Some(b),
    ensures
        0 <= b < msgs.len(),
        forall|j: int| 0 <= j < b ==> msgs[j].mtype != msgs[b].mtype,
{
    if msgtyp >= 0 {
        assert(pick_pos(msgs, msgtyp) == Some(b));
        pick_pos_first(msgs, msgtyp, b);
    } else {
        assert(pick_neg(msgs, -msgtyp) == Some(b));
        pick_neg_first(msgs, -msgtyp, b);
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: queue surgery
// ════════════════════════════════════════════════════════════════════════════

/// `remove_at(msgs, k)`: drop one element (the delivered message).
pub open spec fn remove_at(msgs: Seq<Msg>, k: int) -> Seq<Msg> {
    msgs.subrange(0, k) + msgs.subrange(k + 1, msgs.len() as int)
}

/// Old index of new index `j` after removing old index `k`.
pub open spec fn orig_index(k: int, j: int) -> int {
    if j < k {
        j
    } else {
        j + 1
    }
}

pub proof fn remove_at_len(msgs: Seq<Msg>, k: int)
    requires 0 <= k < msgs.len(),
    ensures remove_at(msgs, k).len() == msgs.len() - 1,
{
    let pre = msgs.subrange(0, k);
    let suf = msgs.subrange(k + 1, msgs.len() as int);
    lemma_seq_subrange_len(msgs, 0, k);
    lemma_seq_subrange_len(msgs, k + 1, msgs.len() as int);
    lemma_seq_add_len(pre, suf);
}

pub proof fn remove_at_index(msgs: Seq<Msg>, k: int, j: int)
    requires
        0 <= k < msgs.len(),
        0 <= j < msgs.len() - 1,
    ensures
        remove_at(msgs, k)[j] == msgs[orig_index(k, j)],
{
    let pre = msgs.subrange(0, k);
    let suf = msgs.subrange(k + 1, msgs.len() as int);
    lemma_seq_subrange_len(msgs, 0, k);
    lemma_seq_subrange_len(msgs, k + 1, msgs.len() as int);
    lemma_seq_add_len(pre, suf);
    if j < k {
        lemma_seq_add_index1(pre, suf, j);
        lemma_seq_subrange_index(msgs, 0, k, j);
        assert(orig_index(k, j) == j);
    } else {
        lemma_seq_add_index2(pre, suf, j);
        lemma_seq_subrange_index(msgs, k + 1, msgs.len() as int, j - k);
        assert(orig_index(k, j) == j + 1);
    }
}

pub proof fn ordered_remove(msgs: Seq<Msg>, k: int)
    requires
        ordered(msgs),
        0 <= k < msgs.len(),
    ensures ordered(remove_at(msgs, k)),
{
    remove_at_len(msgs, k);
    assert forall|i: int, j: int| 0 <= i < j < remove_at(msgs, k).len()
        implies remove_at(msgs, k)[i].serial < remove_at(msgs, k)[j].serial by {
        remove_at_index(msgs, k, i);
        remove_at_index(msgs, k, j);
        let oi = orig_index(k, i);
        let oj = orig_index(k, j);
        if i < k {
            if j < k {
                assert(oi == i && oj == j);
            } else {
                assert(oi == i && oj == j + 1);
            }
        } else {
            assert(oi == i + 1 && oj == j + 1);
        }
        assert(oi < oj);
        assert(serial_lt(msgs[oi], msgs[oj]));
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: M3 preservation helpers
// ════════════════════════════════════════════════════════════════════════════

pub proof fn ordered_push(msgs: Seq<Msg>, m: Msg)
    requires
        ordered(msgs),
        forall|i: int| 0 <= i < msgs.len() ==> msgs[i].serial < m.serial,
    ensures ordered(msgs.push(m)),
{
    broadcast use group_seq_lemmas;
    assert forall|i: int, j: int| 0 <= i < j < msgs.push(m).len()
        implies msgs.push(m)[i].serial < msgs.push(m)[j].serial by {
        lemma_seq_push_len(msgs, m);
        if j < msgs.len() {
            lemma_seq_push_index_different(msgs, m, i);
            lemma_seq_push_index_different(msgs, m, j);
            assert(serial_lt(msgs[i], msgs[j]));
        } else {
            assert(j == msgs.len());
            lemma_seq_push_index_different(msgs, m, i);
            lemma_seq_push_index_same(msgs, m, j);
        }
    }
}

pub proof fn log_push_fifo(log: Seq<Msg>, m: Msg)
    requires
        fifo_log(log),
        forall|i: int| 0 <= i < log.len() && log[i].mtype == m.mtype ==> log[i].serial < m.serial,
    ensures fifo_log(log.push(m)),
{
    broadcast use group_seq_lemmas;
    assert forall|i: int, j: int| 0 <= i < j < log.push(m).len()
        && log.push(m)[i].mtype == log.push(m)[j].mtype
        implies log.push(m)[i].serial < log.push(m)[j].serial by {
        lemma_seq_push_len(log, m);
        if j < log.len() {
            lemma_seq_push_index_different(log, m, i);
            lemma_seq_push_index_different(log, m, j);
            assert(same_type(log[i], log[j]));
        } else {
            assert(j == log.len());
            lemma_seq_push_index_different(log, m, i);
            lemma_seq_push_index_same(log, m, j);
        }
    }
}

pub proof fn cut_push(log: Seq<Msg>, msgs: Seq<Msg>, m: Msg)
    requires
        cut_of(log, msgs),
        forall|i: int| 0 <= i < log.len() ==> log[i].serial < m.serial,
    ensures cut_of(log, msgs.push(m)),
{
    broadcast use group_seq_lemmas;
    assert forall|i: int, j: int| 0 <= i < log.len() && 0 <= j < msgs.push(m).len()
        && log[i].mtype == msgs.push(m)[j].mtype
        implies log[i].serial < msgs.push(m)[j].serial by {
        lemma_seq_push_len(msgs, m);
        if j < msgs.len() {
            lemma_seq_push_index_different(msgs, m, j);
            assert(same_type(log[i], msgs[j]));
        } else {
            assert(j == msgs.len());
            lemma_seq_push_index_same(msgs, m, j);
        }
    }
}

pub proof fn cut_recv(log: Seq<Msg>, msgs: Seq<Msg>, k: int, m: Msg)
    requires
        cut_of(log, msgs),
        ordered(msgs),
        0 <= k < msgs.len(),
        m == msgs[k],
        forall|j: int| 0 <= j < k ==> msgs[j].mtype != m.mtype,
    ensures cut_of(log.push(m), remove_at(msgs, k)),
{
    broadcast use group_seq_lemmas;
    remove_at_len(msgs, k);
    assert forall|i: int, j: int| 0 <= i < log.push(m).len()
        && 0 <= j < remove_at(msgs, k).len()
        && log.push(m)[i].mtype == remove_at(msgs, k)[j].mtype
        implies log.push(m)[i].serial < remove_at(msgs, k)[j].serial by {
        lemma_seq_push_len(log, m);
        remove_at_index(msgs, k, j);
        let o = orig_index(k, j);
        assert(0 <= o < msgs.len());
        if i < log.len() {
            lemma_seq_push_index_different(log, m, i);
            assert(same_type(log[i], msgs[o]));
        } else {
            assert(i == log.len());
            lemma_seq_push_index_same(log, m, i);
            assert(o != k);
            if o < k {
                assert(false);
            }
            assert(k < o);
            assert(serial_lt(msgs[k], msgs[o]));
            assert(m.serial < remove_at(msgs, k)[j].serial);
        }
    }
}

pub proof fn fresh_send(log: Seq<Msg>, msgs: Seq<Msg>, m: Msg, next: int)
    requires
        fresh_of(log, msgs, next),
        m.serial == next,
    ensures fresh_of(log, msgs.push(m), next + 1),
{
    broadcast use group_seq_lemmas;
    lemma_seq_push_len(msgs, m);
    assert forall|i: int| 0 <= i < msgs.push(m).len() implies msgs.push(m)[i].serial < next + 1 by {
        if i < msgs.len() {
            lemma_seq_push_index_different(msgs, m, i);
        } else {
            assert(i == msgs.len());
            lemma_seq_push_index_same(msgs, m, i);
        }
    }
}

pub proof fn fresh_recv(log: Seq<Msg>, msgs: Seq<Msg>, k: int, m: Msg, next: int)
    requires
        fresh_of(log, msgs, next),
        0 <= k < msgs.len(),
        m == msgs[k],
    ensures fresh_of(log.push(m), remove_at(msgs, k), next),
{
    broadcast use group_seq_lemmas;
    remove_at_len(msgs, k);
    lemma_seq_push_len(log, m);
    assert forall|i: int| 0 <= i < remove_at(msgs, k).len()
        implies remove_at(msgs, k)[i].serial < next by {
        remove_at_index(msgs, k, i);
    }
    assert forall|i: int| 0 <= i < log.push(m).len() implies log.push(m)[i].serial < next by {
        if i < log.len() {
            lemma_seq_push_index_different(log, m, i);
        } else {
            assert(i == log.len());
            lemma_seq_push_index_same(log, m, i);
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: M1 -- the check / park / send race
// ════════════════════════════════════════════════════════════════════════════

/// A thread that parks and sleeps saw no wake after its baseline:
/// `seq == baseline`. (A thread already parked is not re-parked; the caller's
/// park follows its own check.)
pub proof fn park_r_sleeps_only_if(s: St, t: int)
    requires
        !blocked(s, t),
        blocked_r(park_r(s, t), t),
    ensures s.q.seq == baseline_of(s, t),
{
    broadcast use group_set_lemmas;
    let s1 = with_q(s, q_register_r(s.q, t));
    if s1.q.seq == baseline_of(s1, t) {
        assert(park_r(s, t) == s1);
    } else {
        assert(park_r(s, t) == with_q(s1, q_unregister_r(s1.q, t)));
        lemma_set_remove_same(s1.q.waiters_r, t);
        assert(false);
    }
}

pub proof fn park_w_sleeps_only_if(s: St, t: int)
    requires
        !blocked(s, t),
        blocked_w(park_w(s, t), t),
    ensures s.q.seq == baseline_of(s, t),
{
    broadcast use group_set_lemmas;
    let s1 = with_q(s, q_register_w(s.q, t));
    if s1.q.seq == baseline_of(s1, t) {
        assert(park_w(s, t) == s1);
    } else {
        assert(park_w(s, t) == with_q(s1, q_unregister_w(s1.q, t)));
        lemma_set_remove_same(s1.q.waiters_w, t);
        assert(false);
    }
}

/// A successful send bumps the sequence exactly once and drains both waits.
pub proof fn send_ok_effects(s: St, t: int, mtype: int, len: int, nb: bool)
    requires
        !blocked(s, t),
        !s.marked,
        fits(s, len),
    ensures
        send_check(s, t, mtype, len, nb).res == OpResult::Ok,
        send_check(s, t, mtype, len, nb).st.q.seq == s.q.seq + 1,
        send_check(s, t, mtype, len, nb).st.q.waiters_r == Set::<int>::empty(),
        send_check(s, t, mtype, len, nb).st.q.waiters_w == Set::<int>::empty(),
{
    let s1 = take_lock(with_baseline(s, s.baseline.insert(t, s.q.seq)));
    assert(!s1.marked);
    assert(fits(s1, len));
    assert(send_check(s, t, mtype, len, nb).res == OpResult::Ok);
    assert(send_check(s, t, mtype, len, nb).st.q.seq == s.q.seq + 1);
    assert(send_check(s, t, mtype, len, nb).st.q.waiters_r == Set::<int>::empty());
    assert(send_check(s, t, mtype, len, nb).st.q.waiters_w == Set::<int>::empty());
}

/// A delivering receive bumps the sequence exactly once and drains both waits.
pub proof fn recv_ok_effects(s: St, t: int, msgtyp: int, nb: bool)
    requires
        !blocked(s, t),
        matches!(pick(s.q.msgs, msgtyp), Some(_)),
    ensures
        recv_check(s, t, msgtyp, nb).res == OpResult::Delivered,
        recv_check(s, t, msgtyp, nb).st.q.seq == s.q.seq + 1,
        recv_check(s, t, msgtyp, nb).st.q.waiters_r == Set::<int>::empty(),
        recv_check(s, t, msgtyp, nb).st.q.waiters_w == Set::<int>::empty(),
{
    match pick(s.q.msgs, msgtyp) {
        Some(k) => {
            let m = s.q.msgs[k];
            let s1 = take_lock(with_baseline(s, s.baseline.insert(t, s.q.seq)));
            assert(pick(s1.q.msgs, msgtyp) == Some(k));
            assert(recv_check(s, t, msgtyp, nb).res == OpResult::Delivered);
            assert(recv_check(s, t, msgtyp, nb).st.q.seq == s.q.seq + 1);
            assert(recv_check(s, t, msgtyp, nb).st.q.waiters_r == Set::<int>::empty());
            assert(recv_check(s, t, msgtyp, nb).st.q.waiters_w == Set::<int>::empty());
        }
        None => {
            assert(false);
        }
    }
}

/// Send first, park second: the park's re-check sees the bumped sequence and
/// self-resumes instead of sleeping.
pub proof fn send_then_park_resumes(s: St, t: int, t2: int, mtype: int, len: int, nb: bool)
    requires
        !blocked(s, t),
        !blocked(s, t2),
        !s.marked,
        fits(s, len),
        t != t2,
        s.baseline.dom().contains(t),
        s.baseline[t] == s.q.seq,
    ensures
        !blocked(park_r(send_check(s, t2, mtype, len, nb).st, t), t),
{
    broadcast use group_set_lemmas;
    broadcast use vstd::map::group_map_lemmas;
    send_ok_effects(s, t2, mtype, len, nb);
    let s2 = send_check(s, t2, mtype, len, nb).st;
    assert(s2.baseline[t] == s.q.seq);
    assert(baseline_of(s2, t) == s.q.seq);
    assert(s2.q.seq != baseline_of(s2, t));
    assert(!blocked(s2, t));
    let s3 = with_q(s2, q_register_r(s2.q, t));
    assert(baseline_of(s3, t) == baseline_of(s2, t));
    assert(s3.q.seq != baseline_of(s3, t));
    assert(park_r(s2, t) == with_q(s3, q_unregister_r(s3.q, t)));
    lemma_set_remove_same(s3.q.waiters_r, t);
}

/// Park first, send second: the wake drains the parked thread.
pub proof fn park_then_send_wakes(s: St, t: int, t2: int, mtype: int, len: int, nb: bool)
    requires
        !blocked(s, t),
        !blocked(s, t2),
        !s.marked,
        fits(s, len),
        t != t2,
    ensures
        !blocked(send_check(park_r(s, t), t2, mtype, len, nb).st, t),
{
    broadcast use group_set_lemmas;
    let p = park_r(s, t);
    assert(!blocked(p, t2));
    send_ok_effects(p, t2, mtype, len, nb);
    lemma_set_empty(t);
}

/// **M1**: for both interleavings of a receiver's park and a matching send,
/// the receiver ends runnable.
pub proof fn send_covers_park_interleavings(s: St, t: int, t2: int, mtype: int, len: int, nb: bool)
    requires
        !blocked(s, t),
        !blocked(s, t2),
        !s.marked,
        fits(s, len),
        t != t2,
        s.baseline.dom().contains(t),
        s.baseline[t] == s.q.seq,
    ensures
        !blocked(park_r(send_check(s, t2, mtype, len, nb).st, t), t),
        !blocked(send_check(park_r(s, t), t2, mtype, len, nb).st, t),
{
    send_then_park_resumes(s, t, t2, mtype, len, nb);
    park_then_send_wakes(s, t, t2, mtype, len, nb);
}

/// Mirror for a blocked writer: a delivering receive frees space and wakes.
pub proof fn recv_then_park_w_resumes(s: St, t: int, t2: int, msgtyp: int, nb: bool)
    requires
        !blocked(s, t),
        !blocked(s, t2),
        t != t2,
        matches!(pick(s.q.msgs, msgtyp), Some(_)),
        s.baseline.dom().contains(t),
        s.baseline[t] == s.q.seq,
    ensures
        !blocked(park_w(recv_check(s, t2, msgtyp, nb).st, t), t),
{
    broadcast use group_set_lemmas;
    broadcast use vstd::map::group_map_lemmas;
    recv_ok_effects(s, t2, msgtyp, nb);
    let s2 = recv_check(s, t2, msgtyp, nb).st;
    assert(s2.baseline[t] == s.q.seq);
    assert(baseline_of(s2, t) == s.q.seq);
    assert(s2.q.seq != baseline_of(s2, t));
    assert(!blocked(s2, t));
    let s3 = with_q(s2, q_register_w(s2.q, t));
    assert(baseline_of(s3, t) == baseline_of(s2, t));
    assert(s3.q.seq != baseline_of(s3, t));
    assert(park_w(s2, t) == with_q(s3, q_unregister_w(s3.q, t)));
    lemma_set_remove_same(s3.q.waiters_w, t);
}

pub proof fn park_w_then_recv_wakes(s: St, t: int, t2: int, msgtyp: int, nb: bool)
    requires
        !blocked(s, t),
        !blocked(s, t2),
        t != t2,
        matches!(pick(s.q.msgs, msgtyp), Some(_)),
    ensures
        !blocked(recv_check(park_w(s, t), t2, msgtyp, nb).st, t),
{
    broadcast use group_set_lemmas;
    let p = park_w(s, t);
    assert(!blocked(p, t2));
    recv_ok_effects(p, t2, msgtyp, nb);
    lemma_set_empty(t);
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: M4 -- IPC_RMID wakes everyone and the retry errors
// ════════════════════════════════════════════════════════════════════════════

pub proof fn rmid_drains(s: St, t: int)
    ensures !blocked(ctl_rmid(s), t),
{
    broadcast use group_set_lemmas;
    lemma_set_empty(t);
}

pub proof fn rmid_send_eidrm(s: St, t: int, mtype: int, len: int, nb: bool)
    requires !blocked(ctl_rmid(s), t),
    ensures send_check(ctl_rmid(s), t, mtype, len, nb).res == OpResult::Eidrm,
{
    // ctl_rmid marks the queue under the lock; the send's marked test is
    // under the same lock and precedes the space test (`sysv.rs:767`).
    assert(ctl_rmid(s).marked);
}

pub proof fn rmid_recv_eidrm(s: St, t: int, msgtyp: int, nb: bool)
    requires
        !blocked(ctl_rmid(s), t),
        !matches!(pick(ctl_rmid(s).q.msgs, msgtyp), Some(_)),
    ensures recv_check(ctl_rmid(s), t, msgtyp, nb).res == OpResult::Eidrm,
{
    // no matching message + marked => EIDRM (`sysv.rs:857-858`).
    assert(ctl_rmid(s).marked);
}

/// A blocked reader after RMID: woken, and its retry delivers a message that
/// arrived meanwhile or leaves with EIDRM.
pub proof fn rmid_blocked_reader(s: St, t: int, msgtyp: int)
    requires blocked_r(s, t),
    ensures
        !blocked(ctl_rmid(s), t),
        !matches!(pick(ctl_rmid(s).q.msgs, msgtyp), Some(_))
            ==> recv_check(ctl_rmid(s), t, msgtyp, false).res == OpResult::Eidrm,
{
    rmid_drains(s, t);
    if !matches!(pick(ctl_rmid(s).q.msgs, msgtyp), Some(_)) {
        rmid_recv_eidrm(s, t, msgtyp, false);
    }
}

pub proof fn rmid_blocked_writer(s: St, t: int, mtype: int, len: int)
    requires blocked_w(s, t),
    ensures
        !blocked(ctl_rmid(s), t),
        send_check(ctl_rmid(s), t, mtype, len, true).res == OpResult::Eidrm,
{
    rmid_drains(s, t);
    rmid_send_eidrm(s, t, mtype, len, true);
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: M2 -- wake only after dropping q.msgs
// ════════════════════════════════════════════════════════════════════════════

pub proof fn send_wakes_unlocked(s: St, t: int, mtype: int, len: int, nb: bool)
    requires !s.wake_under_lock,
    ensures !send_check(s, t, mtype, len, nb).st.wake_under_lock,
{
    // The only wake is `wake_all(drop_lock(..))`; the other arms never wake.
}

pub proof fn recv_wakes_unlocked(s: St, t: int, msgtyp: int, nb: bool)
    requires !s.wake_under_lock,
    ensures !recv_check(s, t, msgtyp, nb).st.wake_under_lock,
{
}

pub proof fn rmid_wakes_unlocked(s: St)
    requires !s.wake_under_lock,
    ensures !ctl_rmid(s).wake_under_lock,
{
}

/// Pre-fix witness: waking while `q.msgs` is held inverts the leaf order.
pub proof fn old_send_inverts_lock_order()
    ensures send_under_lock(init(), Msg { mtype: 1, len: 1, serial: 0 }).wake_under_lock,
{
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: M1 counterexample -- a park without re-check sleeps through a send
// ════════════════════════════════════════════════════════════════════════════

pub proof fn no_recheck_sleeps_through_send()
    ensures bad_park(
        park_r_no_recheck(
            send_check(recv_check(init(), 0, 5, false).st, 1, 5, 1, false).st,
            0,
        ),
        0,
        5,
    ),
{
    broadcast use group_seq_lemmas;
    broadcast use group_set_lemmas;
    let s0 = init();
    assert(recv_check(s0, 0, 5, false).res == OpResult::Parked);
    let s1 = recv_check(s0, 0, 5, false).st;
    assert(send_check(s1, 1, 5, 1, false).res == OpResult::Ok);
    let s2 = send_check(s1, 1, 5, 1, false).st;
    let s3 = park_r_no_recheck(s2, 0);
    let five: int = 5;
    assert(blocked_r(s3, 0));
    assert(matches!(pick(s3.q.msgs, five), Some(_)));
}

// ════════════════════════════════════════════════════════════════════════════
// Proofs: wf preservation over syscall segments
// ════════════════════════════════════════════════════════════════════════════

pub proof fn send_preserves_wf(s: St, t: int, mtype: int, len: int, nb: bool)
    requires wf(s),
    ensures wf(send_check(s, t, mtype, len, nb).st),
{
    broadcast use group_seq_lemmas;
    broadcast use group_set_lemmas;
    broadcast use vstd::map::group_map_lemmas;
    if blocked(s, t) {
        assert(send_check(s, t, mtype, len, nb).st == s);
    } else {
        let s1 = take_lock(with_baseline(s, s.baseline.insert(t, s.q.seq)));
        if s1.marked {
            let s2 = drop_lock(s1);
            assert(send_check(s, t, mtype, len, nb).st == s2);
            assert(wf(s2));
        } else if fits(s1, len) {
            let m = Msg { mtype: mtype, len: len, serial: s1.next_serial };
            let s2 = with_q(with_next(s1, s1.next_serial + 1), q_push(s1.q, m));
            let s3 = drop_lock(s2);
            let s4 = wake_all(s3);
            assert(send_check(s, t, mtype, len, nb).st == s4);
            assert(s4.q.msgs == s.q.msgs.push(m));
            assert(s4.log == s.log);
            assert(s4.next_serial == s.next_serial + 1);
            assert(m.serial == s.next_serial);
            assert forall|i: int| 0 <= i < s.q.msgs.len() implies s.q.msgs[i].serial < m.serial by {
            }
            assert forall|i: int| 0 <= i < s.log.len() implies s.log[i].serial < m.serial by {
            }
            ordered_push(s.q.msgs, m);
            cut_push(s.log, s.q.msgs, m);
            fresh_send(s.log, s.q.msgs, m, s.next_serial);
            assert(wf(s4));
        } else {
            let s2 = drop_lock(s1);
            assert(send_check(s, t, mtype, len, nb).st == s2);
            assert(wf(s2));
        }
    }
}

pub proof fn recv_preserves_wf(s: St, t: int, msgtyp: int, nb: bool)
    requires wf(s),
    ensures wf(recv_check(s, t, msgtyp, nb).st),
{
    broadcast use group_seq_lemmas;
    broadcast use group_set_lemmas;
    broadcast use vstd::map::group_map_lemmas;
    if blocked(s, t) {
        assert(recv_check(s, t, msgtyp, nb).st == s);
    } else {
        let s1 = take_lock(with_baseline(s, s.baseline.insert(t, s.q.seq)));
        match pick(s1.q.msgs, msgtyp) {
            Some(k) => {
                let m = s1.q.msgs[k];
                let s2 = with_log(with_q(s1, q_remove(s1.q, k)), s1.log.push(m));
                let s3 = drop_lock(s2);
                let s4 = wake_all(s3);
                assert(recv_check(s, t, msgtyp, nb).st == s4);
                assert(s4.q.msgs == remove_at(s.q.msgs, k));
                assert(s4.log == s.log.push(m));
                assert(m == s.q.msgs[k]);
                assert(s4.next_serial == s.next_serial);
                assert(pick(s.q.msgs, msgtyp) == Some(k));
                pick_first_of_type(s.q.msgs, msgtyp, k);
                assert forall|i: int| 0 <= i < s.log.len() && s.log[i].mtype == m.mtype
                    implies s.log[i].serial < m.serial by {
                    assert(same_type(s.log[i], s.q.msgs[k]));
                }
                ordered_remove(s.q.msgs, k);
                log_push_fifo(s.log, m);
                cut_recv(s.log, s.q.msgs, k, m);
                fresh_recv(s.log, s.q.msgs, k, m, s.next_serial);
                assert(wf(s4));
            }
            None => {
                let s2 = drop_lock(s1);
                assert(recv_check(s, t, msgtyp, nb).st == s2);
                assert(wf(s2));
            }
        }
    }
}

pub proof fn park_r_preserves_wf(s: St, t: int)
    requires wf(s),
    ensures wf(park_r(s, t)),
{
    // park only touches waiters_r; msgs, log, next_serial are unchanged and
    // it never wakes.
    assert(park_r(s, t).q.msgs == s.q.msgs);
    assert(park_r(s, t).log == s.log);
    assert(park_r(s, t).next_serial == s.next_serial);
    assert(!park_r(s, t).wake_under_lock);
}

pub proof fn park_w_preserves_wf(s: St, t: int)
    requires wf(s),
    ensures wf(park_w(s, t)),
{
    assert(park_w(s, t).q.msgs == s.q.msgs);
    assert(park_w(s, t).log == s.log);
    assert(park_w(s, t).next_serial == s.next_serial);
    assert(!park_w(s, t).wake_under_lock);
}

pub proof fn rmid_preserves_wf(s: St)
    requires wf(s),
    ensures wf(ctl_rmid(s)),
{
    let s1 = drop_lock(with_marked(take_lock(s), true));
    assert(ctl_rmid(s) == wake_all(s1));
    assert(wake_all(s1).q.msgs == s.q.msgs);
    assert(wake_all(s1).log == s.log);
    assert(wake_all(s1).next_serial == s.next_serial);
    assert(!wake_all(s1).wake_under_lock);
}

pub proof fn wf_init()
    ensures wf(init()),
{
    broadcast use group_seq_lemmas;
}

// ════════════════════════════════════════════════════════════════════════════
// Trace model and headline theorems
// ════════════════════════════════════════════════════════════════════════════

pub enum Op {
    Send(int, int, int, bool),
    Recv(int, int, bool),
    ParkR(int),
    ParkW(int),
    Rmid,
}

pub open spec fn run_op(s: St, op: Op) -> St {
    match op {
        Op::Send(t, mtype, len, nb) => send_check(s, t, mtype, len, nb).st,
        Op::Recv(t, msgtyp, nb) => recv_check(s, t, msgtyp, nb).st,
        Op::ParkR(t) => park_r(s, t),
        Op::ParkW(t) => park_w(s, t),
        Op::Rmid => ctl_rmid(s),
    }
}

pub open spec fn run(s: St, ops: Seq<Op>) -> St
    decreases ops.len(),
{
    if ops.len() == 0 {
        s
    } else {
        run(run_op(s, ops[0]), ops.subrange(1, ops.len() as int))
    }
}

pub proof fn run_op_preserves_wf(s: St, op: Op)
    requires wf(s),
    ensures wf(run_op(s, op)),
{
    match op {
        Op::Send(t, mtype, len, nb) => send_preserves_wf(s, t, mtype, len, nb),
        Op::Recv(t, msgtyp, nb) => recv_preserves_wf(s, t, msgtyp, nb),
        Op::ParkR(t) => park_r_preserves_wf(s, t),
        Op::ParkW(t) => park_w_preserves_wf(s, t),
        Op::Rmid => rmid_preserves_wf(s),
    }
}

/// **M2 + M3 headline**: every trace keeps FIFO-per-type delivery and never
/// wakes under the queue lock.
pub proof fn run_preserves_wf(s: St, ops: Seq<Op>)
    requires wf(s),
    ensures wf(run(s, ops)),
    decreases ops.len(),
{
    if ops.len() > 0 {
        run_op_preserves_wf(s, ops[0]);
        run_preserves_wf(run_op(s, ops[0]), ops.subrange(1, ops.len() as int));
    }
}

pub proof fn trace_keeps_wf(ops: Seq<Op>)
    ensures wf(run(init(), ops)),
{
    wf_init();
    run_preserves_wf(init(), ops);
}

/// **M3**: in every trace, messages of one type are delivered in send order.
pub proof fn trace_deliveries_fifo(ops: Seq<Op>)
    ensures fifo_log(run(init(), ops).log),
{
    trace_keeps_wf(ops);
}

fn main() {}

} // verus!
