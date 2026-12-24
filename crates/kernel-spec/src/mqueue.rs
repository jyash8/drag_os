//! Formal model of the DragOS POSIX message-queue blocking protocol:
//! `MQueue`, `record_mq_baseline`/`park_mq`, and the park loops of
//! `sys_mq_timedsend`/`sys_mq_timedreceive` in
//! `crates/kernel-ipc/src/mqueue.rs`, together with the shared
//! `PIPE_WAIT_QUEUE`/`PIPE_WAKE_SEQ` wake machinery they park on
//! (`crates/kernel/src/tasks/wait.rs`, park arm in
//! `crates/kernel/src/smp.rs`).
//!
//! Standalone hand-copied model (AGENTS.md §13, audit C1): it is not linked
//! against the kernel. The modelled protocol, the kernel map, W1-W6 and the
//! unmodelled scope (fd lifetime, signals, real concurrency) are in
//! `artifacts/verus/MQUEUE-WAKE.md`.
//!
//! Run: `/home/jyash8/.cargo/bin/verus crates/kernel-spec/src/mqueue.rs
//! --verify-root`

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;

verus! {

// ── constants pinned to the kernel side ─────────────────────────────────────

/// `MQ_MSG_MAX`: `mq_maxmsg` default and cap (`mqueue.rs:68`).
pub spec const MQ_MSG_MAX: int = 10;
/// `MQ_MSGSIZE_MAX`: `mq_msgsize` default and cap (`mqueue.rs:71`).
pub spec const MQ_MSGSIZE_MAX: int = 8192;

// ── messages and queue state ────────────────────────────────────────────────

/// One queued message (`MqMessage`, `mqueue.rs:143-146`): priority and a
/// payload length. `ticket` is the global send order -- the model's stand-in
/// for "which send got here first" (the kernel's deque position).
pub struct Msg {
    pub prio: int,
    pub len: nat,
    pub ticket: int,
}

/// `MQueue` (`mqueue.rs:163-178`) plus the model-only send counter.
pub struct Q {
    /// `messages: VecDeque<MqMessage>` -- highest priority first, FIFO
    /// within a priority (`insert_message`, `mqueue.rs:393-399`).
    pub msgs: Seq<Msg>,
    /// `max_msg` (`mq_maxmsg`), fixed at creation.
    pub max_msg: int,
    /// `max_size` (`mq_msgsize`), fixed at creation.
    pub max_size: int,
    /// Model-only: the next send ticket (send order is monotone).
    pub next_ticket: int,
    /// The name is still in `QUEUES` (`mq_unlink` clears it; the queue
    /// object itself is unaffected -- open fds and a parked waiter's own
    /// stack reference keep it alive).
    pub named: bool,
}

/// Wait-queue side: `PIPE_WAIT_QUEUE` / `PIPE_WAKE_SEQ`
/// (`tasks/wait.rs:32`, `:792-832`) restricted to one queue's parkers.
pub struct W {
    /// Threads parked because the queue was full.
    pub blocked_s: int,
    /// Threads parked because the queue was empty.
    pub blocked_r: int,
    /// Senders woken and not yet run.
    pub runnable_s: int,
    /// Receivers woken and not yet run.
    pub runnable_r: int,
    /// `PIPE_WAKE_SEQ`: bumped by every wake under `SCHEDULER`.
    pub seq: int,
}

pub struct St {
    pub q: Q,
    pub w: W,
    /// Ghost: the per-queue `SpinLock<MQueue>` ("MQUEUE") is held. Never
    /// true in a reachable state (W6).
    pub locked: bool,
}

// ── results ─────────────────────────────────────────────────────────────────

pub enum OpResult {
    /// The send enqueued (`return 0`, `mqueue.rs:608`).
    Sent,
    /// The receive dequeued a payload of this length (`mqueue.rs:697`).
    Received(int),
    /// `EAGAIN` (`mqueue.rs:596`, `:667`).
    WouldBlock,
    /// `EMSGSIZE` (`mqueue.rs:565`, `:650`).
    MsgSize,
    /// Parked (`park_mq`, `mqueue.rs:616` / `:705`).
    Parks,
    /// The park arm saw the wake sequence change and resumed the thread:
    /// the loop re-checks the queue instead of sleeping (`smp.rs:2969-2979`,
    /// `:3010-3020`).
    Recheck,
    /// `ETIMEDOUT` (`mqueue.rs:611`, `:700`).
    TimedOut,
    /// `EINTR` (`mqueue.rs:614`, `:618`, `:703`, `:707`).
    Interrupted,
}

/// One loop iteration: the resulting state plus its return value.
pub struct Step {
    pub st: St,
    pub res: OpResult,
}

// ── constructors ────────────────────────────────────────────────────────────

pub open spec fn mk_q(
    msgs: Seq<Msg>,
    max_msg: int,
    max_size: int,
    next_ticket: int,
    named: bool,
) -> Q {
    Q { msgs, max_msg, max_size, next_ticket, named }
}

pub open spec fn mk_w(
    blocked_s: int,
    blocked_r: int,
    runnable_s: int,
    runnable_r: int,
    seq: int,
) -> W {
    W { blocked_s, blocked_r, runnable_s, runnable_r, seq }
}

pub open spec fn mk_st(q: Q, w: W, locked: bool) -> St {
    St { q, w, locked }
}

/// A freshly created queue (`mq_open(O_CREAT)`): empty, named, no waiters,
/// wake sequence 0, unlocked.
pub open spec fn init(max_msg: int, max_size: int) -> St {
    mk_st(mk_q(seq![], max_msg, max_size, 0, true), mk_w(0, 0, 0, 0, 0), false)
}

// ── queue order: priority descending, FIFO within a priority ───────────────

/// `m1` is received no later than `m2`: higher priority first, and within a
/// priority the earlier send ticket first.
pub open spec fn before(m1: Msg, m2: Msg) -> bool {
    m1.prio > m2.prio || (m1.prio == m2.prio && m1.ticket < m2.ticket)
}

pub open spec fn ordered(msgs: Seq<Msg>) -> bool {
    forall|i: int, j: int|
        0 <= i && i < j && j < msgs.len() ==> #[trigger] before(msgs[i], msgs[j])
}

/// The adjacent-pair form of `ordered` (equivalent because `before` is
/// transitive); `insert_msg` is proved against this form.
pub open spec fn adj_ordered(msgs: Seq<Msg>) -> bool {
    forall|i: int| 0 <= i && i < msgs.len() - 1 ==> #[trigger] before(msgs[i], msgs[i + 1])
}

pub proof fn before_transitive(a: Msg, b: Msg, c: Msg)
    requires before(a, b), before(b, c),
    ensures before(a, c),
{
    if a.prio > b.prio {
        assert(b.prio >= c.prio);
    } else {
        assert(a.prio == b.prio && a.ticket < b.ticket);
        if b.prio > c.prio {
        } else {
            assert(b.prio == c.prio && b.ticket < c.ticket);
        }
    }
}

pub proof fn ordered_pair(msgs: Seq<Msg>, i: int, j: int)
    requires ordered(msgs), 0 <= i && i < j && j < msgs.len(),
    ensures before(msgs[i], msgs[j]),
{
}

pub proof fn ordered_to_adj(msgs: Seq<Msg>)
    requires ordered(msgs),
    ensures adj_ordered(msgs),
{
    assert forall|i: int|
        0 <= i && i < msgs.len() - 1 implies #[trigger] before(msgs[i], msgs[i + 1]) by {
        ordered_pair(msgs, i, i + 1);
    }
}

pub proof fn adj_pair(msgs: Seq<Msg>, i: int, j: int)
    requires adj_ordered(msgs), 0 <= i && i < j && j < msgs.len(),
    ensures before(msgs[i], msgs[j]),
    decreases j - i,
{
    if j == i + 1 {
        assert(before(msgs[i], msgs[i + 1]));
    } else {
        adj_pair(msgs, i, j - 1);
        adj_pair(msgs, j - 1, j);
        before_transitive(msgs[i], msgs[j - 1], msgs[j]);
    }
}

pub proof fn adj_to_ordered(msgs: Seq<Msg>)
    requires adj_ordered(msgs),
    ensures ordered(msgs),
{
    assert forall|i: int, j: int|
        0 <= i && i < j && j < msgs.len() implies #[trigger] before(msgs[i], msgs[j]) by {
        adj_pair(msgs, i, j);
    }
}

pub proof fn ordered_tail(msgs: Seq<Msg>)
    requires ordered(msgs), msgs.len() > 0,
    ensures ordered(msgs.subrange(1, msgs.len() as int)),
{
    lemma_seq_subrange_len(msgs, 1, msgs.len() as int);
    assert forall|i: int, j: int|
        0 <= i && i < j && j < msgs.subrange(1, msgs.len() as int).len()
            implies #[trigger] before(
                msgs.subrange(1, msgs.len() as int)[i],
                msgs.subrange(1, msgs.len() as int)[j],
            ) by {
        assert(msgs.subrange(1, msgs.len() as int)[i] == msgs[i + 1]);
        assert(msgs.subrange(1, msgs.len() as int)[j] == msgs[j + 1]);
        ordered_pair(msgs, i + 1, j + 1);
    }
}

// ── per-message bounds ─────────────────────────────────────────────────────

/// Every queued message paid for its slot: its ticket is below the counter.
pub open spec fn all_ticket_below(msgs: Seq<Msg>, next: int) -> bool
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        true
    } else {
        msgs[0].ticket < next
            && all_ticket_below(msgs.subrange(1, msgs.len() as int), next)
    }
}

/// Every queued payload fits `mq_msgsize`.
pub open spec fn all_len_within(msgs: Seq<Msg>, max: int) -> bool
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        true
    } else {
        0 <= msgs[0].len && msgs[0].len <= max
            && all_len_within(msgs.subrange(1, msgs.len() as int), max)
    }
}

pub proof fn ticket_below_elem(msgs: Seq<Msg>, next: int, i: int)
    requires all_ticket_below(msgs, next), 0 <= i && i < msgs.len(),
    ensures msgs[i].ticket < next,
    decreases msgs.len(),
{
    if i == 0 {
    } else {
        ticket_below_elem(msgs.subrange(1, msgs.len() as int), next, i - 1);
        assert(msgs.subrange(1, msgs.len() as int)[i - 1] == msgs[i]);
    }
}

pub proof fn ticket_below_monotone(msgs: Seq<Msg>, next: int, next2: int)
    requires all_ticket_below(msgs, next), next <= next2,
    ensures all_ticket_below(msgs, next2),
    decreases msgs.len(),
{
    if msgs.len() > 0 {
        ticket_below_monotone(msgs.subrange(1, msgs.len() as int), next, next2);
    }
}

pub proof fn ticket_below_tail(msgs: Seq<Msg>, next: int)
    requires all_ticket_below(msgs, next), msgs.len() > 0,
    ensures all_ticket_below(msgs.subrange(1, msgs.len() as int), next),
{
}

pub proof fn len_within_tail(msgs: Seq<Msg>, max: int)
    requires all_len_within(msgs, max), msgs.len() > 0,
    ensures all_len_within(msgs.subrange(1, msgs.len() as int), max),
{
}

/// `(seq![a] + rest).subrange(1, rest.len() + 1) == rest` -- what the
/// recursive bounds need when a message is pushed in front.
pub proof fn concat_one_subrange(a: Msg, rest: Seq<Msg>)
    ensures (seq![a] + rest).subrange(1, rest.len() as int + 1) == rest,
{
    lemma_seq_subrange_len(seq![a] + rest, 1, rest.len() as int + 1);
    assert((seq![a] + rest).subrange(1, rest.len() as int + 1) =~= rest);
}

/// Base case of the recursive bounds: one message.
pub proof fn singleton_ticket_below(m: Msg, next: int)
    requires m.ticket < next,
    ensures all_ticket_below(seq![m], next),
{
    assert(all_ticket_below(seq![m], next)
        == (m.ticket < next && all_ticket_below(seq![m].subrange(1, 1), next)));
    assert(all_ticket_below(seq![m].subrange(1, 1), next) == true);
}

pub proof fn singleton_len_within(m: Msg, max: int)
    requires 0 <= m.len && m.len <= max,
    ensures all_len_within(seq![m], max),
{
    assert(all_len_within(seq![m], max)
        == (0 <= m.len && m.len <= max && all_len_within(seq![m].subrange(1, 1), max)));
    assert(all_len_within(seq![m].subrange(1, 1), max) == true);
}

// ── the kernel's priority insert (`insert_message`, mqueue.rs:393-399) ────

/// Insert at the first message with strictly lower priority -- i.e. after
/// every message of equal priority (FIFO within a priority).
pub open spec fn insert_msg(msgs: Seq<Msg>, m: Msg) -> Seq<Msg>
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        seq![m]
    } else if msgs[0].prio < m.prio {
        seq![m] + msgs
    } else {
        seq![msgs[0]] + insert_msg(msgs.subrange(1, msgs.len() as int), m)
    }
}

pub proof fn insert_len(msgs: Seq<Msg>, m: Msg)
    ensures insert_msg(msgs, m).len() == msgs.len() + 1,
    decreases msgs.len(),
{
    if msgs.len() == 0 {
    } else if msgs[0].prio < m.prio {
        assert(seq![m].len() == 1);
    } else {
        insert_len(msgs.subrange(1, msgs.len() as int), m);
        lemma_seq_subrange_len(msgs, 1, msgs.len() as int);
    }
}

/// The head of an insert is `m` or the old head -- all the adjacency proof
/// needs to know about the inserted element's identity.
pub proof fn insert_head(msgs: Seq<Msg>, m: Msg)
    ensures
        insert_msg(msgs, m).len() > 0,
        insert_msg(msgs, m)[0] == m
            || (msgs.len() > 0 && insert_msg(msgs, m)[0] == msgs[0]),
{
    if msgs.len() == 0 {
        assert(insert_msg(msgs, m) == seq![m]);
    } else if msgs[0].prio < m.prio {
        assert(insert_msg(msgs, m) == seq![m] + msgs);
    } else {
        assert(insert_msg(msgs, m)
            == seq![msgs[0]] + insert_msg(msgs.subrange(1, msgs.len() as int), m));
    }
}

pub proof fn insert_preserves_adj(msgs: Seq<Msg>, m: Msg)
    requires
        adj_ordered(msgs),
        forall|i: int| 0 <= i && i < msgs.len() ==> #[trigger] msgs[i].ticket < m.ticket,
    ensures adj_ordered(insert_msg(msgs, m)),
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        assert(adj_ordered(insert_msg(msgs, m)));
    } else if msgs[0].prio < m.prio {
        let r = seq![m] + msgs;
        assert(insert_msg(msgs, m) == r);
        assert forall|i: int| 0 <= i && i < r.len() - 1 implies #[trigger] before(r[i], r[i + 1]) by {
            if i == 0 {
                assert(r[0] == m);
                assert(r[1] == msgs[0]);
                assert(m.prio > msgs[0].prio);
            } else {
                assert(r[i] == msgs[i - 1]);
                assert(r[i + 1] == msgs[i]);
                adj_pair(msgs, i - 1, i);
            }
        }
    } else {
        let tail = msgs.subrange(1, msgs.len() as int);
        let it = insert_msg(tail, m);
        let r = seq![msgs[0]] + it;
        assert(insert_msg(msgs, m) == r);
        assert forall|i: int| 0 <= i && i < tail.len() - 1 implies #[trigger] before(tail[i], tail[i + 1]) by {
            assert(tail[i] == msgs[i + 1]);
            assert(tail[i + 1] == msgs[i + 2]);
            assert(before(msgs[i + 1], msgs[i + 2]));
        }
        assert forall|i: int| 0 <= i && i < tail.len() implies #[trigger] tail[i].ticket < m.ticket by {
            assert(tail[i] == msgs[i + 1]);
        }
        insert_preserves_adj(tail, m);
        insert_head(tail, m);
        assert forall|i: int| 0 <= i && i < r.len() - 1 implies #[trigger] before(r[i], r[i + 1]) by {
            if i == 0 {
                assert(r[1] == it[0]);
                if it[0] == m {
                    assert(msgs[0].prio >= m.prio);
                    assert(msgs[0].ticket < m.ticket);
                    assert(before(msgs[0], m));
                } else {
                    assert(tail.len() > 0);
                    assert(it[0] == tail[0]);
                    assert(tail[0] == msgs[1]);
                    assert(before(msgs[0], msgs[1]));
                }
            } else {
                assert(r[i] == it[i - 1]);
                assert(r[i + 1] == it[i]);
                adj_pair(it, i - 1, i);
            }
        }
    }
}

pub proof fn insert_preserves_ordered(msgs: Seq<Msg>, m: Msg)
    requires
        ordered(msgs),
        forall|i: int| 0 <= i && i < msgs.len() ==> #[trigger] msgs[i].ticket < m.ticket,
    ensures ordered(insert_msg(msgs, m)),
{
    ordered_to_adj(msgs);
    insert_preserves_adj(msgs, m);
    adj_to_ordered(insert_msg(msgs, m));
}

pub proof fn insert_ticket_below(msgs: Seq<Msg>, m: Msg, next: int)
    requires all_ticket_below(msgs, next), m.ticket == next,
    ensures all_ticket_below(insert_msg(msgs, m), next + 1),
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        assert(insert_msg(msgs, m) == seq![m]);
        singleton_ticket_below(m, next + 1);
    } else if msgs[0].prio < m.prio {
        assert(insert_msg(msgs, m) == seq![m] + msgs);
        concat_one_subrange(m, msgs);
        ticket_below_monotone(msgs, next, next + 1);
    } else {
        let tail = msgs.subrange(1, msgs.len() as int);
        let it = insert_msg(tail, m);
        assert(insert_msg(msgs, m) == seq![msgs[0]] + it);
        concat_one_subrange(msgs[0], it);
        insert_ticket_below(tail, m, next);
    }
}

pub proof fn insert_len_within(msgs: Seq<Msg>, m: Msg, max: int)
    requires all_len_within(msgs, max), 0 <= m.len && m.len <= max,
    ensures all_len_within(insert_msg(msgs, m), max),
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        assert(insert_msg(msgs, m) == seq![m]);
        singleton_len_within(m, max);
    } else if msgs[0].prio < m.prio {
        assert(insert_msg(msgs, m) == seq![m] + msgs);
        concat_one_subrange(m, msgs);
    } else {
        let tail = msgs.subrange(1, msgs.len() as int);
        let it = insert_msg(tail, m);
        assert(insert_msg(msgs, m) == seq![msgs[0]] + it);
        concat_one_subrange(msgs[0], it);
        insert_len_within(tail, m, max);
    }
}

// ── well-formedness ────────────────────────────────────────────────────────

/// The state invariant.
///
/// The two implications are the no-lost-wake invariant (the analogue of
/// `pipe_model::no_lost_wake`): a parked thread implies the condition it
/// waits for is still unsatisfied, and every wake drains the parked sets,
/// so a parked thread is never left asleep on a satisfied condition.
/// `!locked` is W6's state spec: no reachable state holds the queue lock.
pub open spec fn wf(s: St) -> bool {
    &&& 0 < s.q.max_msg && s.q.max_msg <= MQ_MSG_MAX
    &&& 0 < s.q.max_size && s.q.max_size <= MQ_MSGSIZE_MAX
    &&& s.q.msgs.len() <= s.q.max_msg
    &&& all_len_within(s.q.msgs, s.q.max_size)
    &&& ordered(s.q.msgs)
    &&& all_ticket_below(s.q.msgs, s.q.next_ticket)
    &&& s.w.blocked_s >= 0
    &&& s.w.blocked_r >= 0
    &&& s.w.runnable_s >= 0
    &&& s.w.runnable_r >= 0
    &&& (s.w.blocked_s > 0 ==> s.q.msgs.len() == s.q.max_msg)
    &&& (s.w.blocked_r > 0 ==> s.q.msgs.len() == 0)
    &&& !s.locked
}

pub proof fn init_wf(max_msg: int, max_size: int)
    requires 0 < max_msg <= MQ_MSG_MAX, 0 < max_size <= MQ_MSGSIZE_MAX,
    ensures wf(init(max_msg, max_size)),
{
}

// ── wake / park ────────────────────────────────────────────────────────────

/// `wake_pipe_waiters` (`tasks/wait.rs:792-832`): bump `PIPE_WAKE_SEQ` under
/// `SCHEDULER`, then move every parked thread to the runnable side. The
/// kernel's broadcast is global; here it is projected onto one queue.
pub open spec fn wake(s: St) -> St {
    mk_st(
        s.q,
        mk_w(
            0,
            0,
            s.w.runnable_s + s.w.blocked_s,
            s.w.runnable_r + s.w.blocked_r,
            s.w.seq + 1,
        ),
        false,
    )
}

pub proof fn wake_clears(s: St)
    ensures
        wake(s).w.blocked_s == 0,
        wake(s).w.blocked_r == 0,
        wake(s).w.seq == s.w.seq + 1,
        wake(s).q == s.q,
{
}

/// Register a sender as parked. Called with no lock held (`mqueue.rs:616`;
/// `park_mq` at `:316-318`).
pub open spec fn park_sender(s: St) -> St {
    mk_st(
        s.q,
        mk_w(s.w.blocked_s + 1, s.w.blocked_r, s.w.runnable_s, s.w.runnable_r, s.w.seq),
        s.locked,
    )
}

/// Register a receiver as parked (`mqueue.rs:705`).
pub open spec fn park_receiver(s: St) -> St {
    mk_st(
        s.q,
        mk_w(s.w.blocked_s, s.w.blocked_r + 1, s.w.runnable_s, s.w.runnable_r, s.w.seq),
        s.locked,
    )
}

// ── the send loop (`sys_mq_timedsend`, mqueue.rs:575-621) ──────────────────

/// One iteration of the send loop.
///
/// `baseline` is the wake sequence recorded by `record_mq_baseline`
/// (`mqueue.rs:579`, definition at `:309-311`) *before* the re-check -- the
/// kernel records it at the top of every iteration. `timed_out` is the
/// deadline test (`:610`) and `interrupted` the signal test (`:613`/`:617`);
/// both are environment facts supplied by the timer wheel / signal delivery.
/// The park arm's compare is the `s.w.seq != baseline` branch
/// (`smp.rs:2969-2979`).
pub open spec fn send_step(
    s: St,
    prio: int,
    len: nat,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
) -> Step {
    if len > s.q.max_size {
        Step { st: s, res: OpResult::MsgSize }
    } else if s.q.msgs.len() < s.q.max_msg {
        let m = Msg { prio, len, ticket: s.q.next_ticket };
        Step {
            st: wake(mk_st(
                mk_q(
                    insert_msg(s.q.msgs, m),
                    s.q.max_msg,
                    s.q.max_size,
                    s.q.next_ticket + 1,
                    s.q.named,
                ),
                s.w,
                s.locked,
            )),
            res: OpResult::Sent,
        }
    } else if nonblock {
        Step { st: s, res: OpResult::WouldBlock }
    } else if s.w.seq != baseline {
        Step { st: s, res: OpResult::Recheck }
    } else if timed_out {
        Step { st: s, res: OpResult::TimedOut }
    } else if interrupted {
        Step { st: s, res: OpResult::Interrupted }
    } else {
        Step { st: park_sender(s), res: OpResult::Parks }
    }
}

// ── the receive loop (`sys_mq_timedreceive`, mqueue.rs:657-709) ────────────

/// One iteration of the receive loop. The pop is `mqueue.rs:663`; success
/// wakes (`:696`); the deadline / signal tests are `:699`/`:702`/`:706`;
/// the park is `:705`.
pub open spec fn recv_step(
    s: St,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
) -> Step {
    if s.q.msgs.len() > 0 {
        let head = s.q.msgs[0];
        Step {
            st: wake(mk_st(
                mk_q(
                    s.q.msgs.subrange(1, s.q.msgs.len() as int),
                    s.q.max_msg,
                    s.q.max_size,
                    s.q.next_ticket,
                    s.q.named,
                ),
                s.w,
                s.locked,
            )),
            res: OpResult::Received(head.len as int),
        }
    } else if nonblock {
        Step { st: s, res: OpResult::WouldBlock }
    } else if s.w.seq != baseline {
        Step { st: s, res: OpResult::Recheck }
    } else if timed_out {
        Step { st: s, res: OpResult::TimedOut }
    } else if interrupted {
        Step { st: s, res: OpResult::Interrupted }
    } else {
        Step { st: park_receiver(s), res: OpResult::Parks }
    }
}

// ── mq_unlink (mqueue.rs:510-534) ──────────────────────────────────────────

/// `mq_unlink` removes the name from `QUEUES` only: the queue object, its
/// messages and its waiters are untouched (open fds keep working).
pub open spec fn unlink_op(s: St) -> St {
    mk_st(
        mk_q(s.q.msgs, s.q.max_msg, s.q.max_size, s.q.next_ticket, false),
        s.w,
        s.locked,
    )
}

// ── traces ─────────────────────────────────────────────────────────────────

pub enum Op {
    /// Send(prio, len, nonblock, baseline, timed_out, interrupted).
    Send(int, nat, bool, int, bool, bool),
    /// Recv(nonblock, baseline, timed_out, interrupted).
    Recv(bool, int, bool, bool),
    /// A bare broadcast wake from any other fd activity (`tasks/wait.rs:792`).
    Wake,
    /// Name removal.
    Unlink,
}

pub open spec fn run_op(s: St, op: Op) -> St {
    match op {
        Op::Send(prio, len, nonblock, baseline, timed_out, interrupted) =>
            send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).st,
        Op::Recv(nonblock, baseline, timed_out, interrupted) =>
            recv_step(s, nonblock, baseline, timed_out, interrupted).st,
        Op::Wake => wake(s),
        Op::Unlink => unlink_op(s),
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

// ════════════════════════════════════════════════════════════════════════════
// Proofs
// ════════════════════════════════════════════════════════════════════════════

// ── W1: no lost wake ──────────────────────────────────────────────────────
//
// The kernel protocol has three cases for a sender that fails its re-check:
//   A. the receiver freed space before the re-check  -> the re-check sees it
//      (`w1_recheck_sees_space`);
//   B. the receiver freed space after the re-check but before the park arm
//      ran -> `PIPE_WAKE_SEQ` changed since the baseline, so the park arm
//      resumes the thread (`w1_park_arm_rechecks_send`);
//   C. the receiver freed space after the thread parked -> the wake drains
//      the parked set (`w1_wake_drains_senders`).
// `w1_no_lost_wake_sender` composes C with the state invariant; B is the
// reason the baseline must be recorded *before* the re-check.

/// A wake bumps the sequence (the kernel does it under `SCHEDULER` before
/// draining, `tasks/wait.rs:800`).
pub proof fn w1_wake_bumps_seq(s: St)
    ensures wake(s).w.seq == s.w.seq + 1,
{
}

/// Case A: if the queue is not full, a send proceeds -- it never reaches
/// the park arm.
pub proof fn w1_recheck_sees_space(
    s: St,
    prio: int,
    len: nat,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s), s.q.msgs.len() < s.q.max_msg, len <= s.q.max_size,
    ensures send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).res == OpResult::Sent,
{
}

/// Case A (receive side): if the queue is not empty, a receive pops one.
pub proof fn w1_recheck_sees_message(
    s: St,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s), s.q.msgs.len() > 0,
    ensures
        matches!(recv_step(s, nonblock, baseline, timed_out, interrupted).res, OpResult::Received(_)),
        recv_step(s, nonblock, baseline, timed_out, interrupted).st.q.msgs.len()
            == s.q.msgs.len() - 1,
{
}

/// Case B (`smp.rs:2969-2971`): a wake that landed after the baseline was
/// recorded forbids sleeping -- the sender re-checks instead.
pub proof fn w1_park_arm_rechecks_send(s: St, prio: int, len: nat, baseline: int)
    requires wf(s), s.q.msgs.len() == s.q.max_msg, len <= s.q.max_size, s.w.seq != baseline,
    ensures send_step(s, prio, len, false, baseline, false, false).res == OpResult::Recheck,
{
}

/// Case B for a receiver (`smp.rs:3010-3012`).
pub proof fn w1_park_arm_rechecks_recv(s: St, baseline: int)
    requires wf(s), s.q.msgs.len() == 0, s.w.seq != baseline,
    ensures recv_step(s, false, baseline, false, false).res == OpResult::Recheck,
{
}

/// Case C: a wake drains every parked sender onto the runnable side.
pub proof fn w1_wake_drains_senders(s: St)
    requires wf(s), s.w.blocked_s > 0,
    ensures wake(s).w.blocked_s == 0, wake(s).w.runnable_s >= 1,
{
}

pub proof fn w1_wake_drains_receivers(s: St)
    requires wf(s), s.w.blocked_r > 0,
    ensures wake(s).w.blocked_r == 0, wake(s).w.runnable_r >= 1,
{
}

/// **W1 (send side)**: a parked sender is never lost -- a receive wakes it
/// and leaves it runnable.
pub proof fn w1_no_lost_wake_sender(
    s: St,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s), s.w.blocked_s > 0,
    ensures
        matches!(recv_step(s, nonblock, baseline, timed_out, interrupted).res, OpResult::Received(_)),
        recv_step(s, nonblock, baseline, timed_out, interrupted).st.w.blocked_s == 0,
        recv_step(s, nonblock, baseline, timed_out, interrupted).st.w.runnable_s >= 1,
{
    assert(s.q.msgs.len() == s.q.max_msg);
    assert(s.q.max_msg > 0);
    assert(s.q.msgs.len() > 0);
    w1_wake_drains_senders(s);
}

/// **W1 (receive side)**: a parked receiver is woken by the next send.
pub proof fn w1_no_lost_wake_receiver(
    s: St,
    prio: int,
    len: nat,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s), s.w.blocked_r > 0, len <= s.q.max_size,
    ensures
        send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).res == OpResult::Sent,
        send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).st.w.blocked_r == 0,
        send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).st.w.runnable_r >= 1,
{
    assert(s.q.msgs.len() == 0);
    assert(s.q.msgs.len() < s.q.max_msg);
    w1_wake_drains_receivers(s);
}

// ── well-formedness preservation ─────────────────────────────────────────

pub proof fn send_preserves_wf(
    s: St,
    prio: int,
    len: nat,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s),
    ensures wf(send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).st),
{
    if len > s.q.max_size {
    } else if s.q.msgs.len() < s.q.max_msg {
        let m = Msg { prio, len, ticket: s.q.next_ticket };
        assert forall|i: int| 0 <= i && i < s.q.msgs.len()
            implies #[trigger] s.q.msgs[i].ticket < m.ticket by {
            ticket_below_elem(s.q.msgs, s.q.next_ticket, i);
        }
        insert_preserves_ordered(s.q.msgs, m);
        insert_len(s.q.msgs, m);
        insert_ticket_below(s.q.msgs, m, s.q.next_ticket);
        insert_len_within(s.q.msgs, m, s.q.max_size);
        assert(s.w.blocked_s == 0);
    } else if nonblock {
    } else if s.w.seq != baseline {
    } else if timed_out {
    } else if interrupted {
    } else {
        assert(s.q.msgs.len() == s.q.max_msg);
    }
}

pub proof fn recv_preserves_wf(
    s: St,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s),
    ensures wf(recv_step(s, nonblock, baseline, timed_out, interrupted).st),
{
    if s.q.msgs.len() > 0 {
        ordered_tail(s.q.msgs);
        len_within_tail(s.q.msgs, s.q.max_size);
        ticket_below_tail(s.q.msgs, s.q.next_ticket);
        lemma_seq_subrange_len(s.q.msgs, 1, s.q.msgs.len() as int);
    } else if nonblock {
    } else if s.w.seq != baseline {
    } else if timed_out {
    } else if interrupted {
    } else {
        assert(s.w.blocked_s == 0);
    }
}

pub proof fn wake_preserves_wf(s: St)
    requires wf(s),
    ensures wf(wake(s)),
{
}

pub proof fn unlink_preserves_wf(s: St)
    requires wf(s),
    ensures wf(unlink_op(s)),
{
}

// ── W2: no spurious consume; capacity never over-provisioned ─────────────

/// An empty queue never yields a message.
pub proof fn w2_recv_empty_never_consumes(
    s: St,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires s.q.msgs.len() == 0,
    ensures !matches!(
        recv_step(s, nonblock, baseline, timed_out, interrupted).res,
        OpResult::Received(_),
    ),
{
}

/// A full queue never accepts one, and no send path on a full queue changes
/// the queued messages.
pub proof fn w2_send_full_never_enqueues(
    s: St,
    prio: int,
    len: nat,
    nonblock: bool,
    baseline: int,
    timed_out: bool,
    interrupted: bool,
)
    requires wf(s), s.q.msgs.len() == s.q.max_msg,
    ensures
        send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).res != OpResult::Sent,
        send_step(s, prio, len, nonblock, baseline, timed_out, interrupted).st.q.msgs == s.q.msgs,
{
}

/// A wake never conjures a message: capacity accounting stays with the
/// real enqueues.
pub proof fn w2_wake_keeps_messages(s: St)
    ensures wake(s).q.msgs == s.q.msgs,
{
}

/// `mq_timedreceive`'s copy-fault putback (`mqueue.rs:686-693`): reinsert at
/// the first message whose priority is <= the popped one.
pub open spec fn putback(msgs: Seq<Msg>, m: Msg) -> Seq<Msg>
    decreases msgs.len(),
{
    if msgs.len() == 0 {
        seq![m]
    } else if msgs[0].prio <= m.prio {
        seq![m] + msgs
    } else {
        seq![msgs[0]] + putback(msgs.subrange(1, msgs.len() as int), m)
    }
}

/// **W2 (no spurious consume, copy-fault side)**: a popped front message is
/// put back exactly where it was -- a failed user copy loses nothing.
pub proof fn w2_putback_restores(msgs: Seq<Msg>)
    requires ordered(msgs), msgs.len() > 0,
    ensures putback(msgs.subrange(1, msgs.len() as int), msgs[0]) == msgs,
{
    lemma_seq_subrange_len(msgs, 1, msgs.len() as int);
    if msgs.len() == 1 {
        assert(msgs.subrange(1, 1).len() == 0);
        assert(seq![msgs[0]] == msgs);
    } else {
        assert(msgs.subrange(1, msgs.len() as int)[0] == msgs[1]);
        ordered_pair(msgs, 0, 1);
        assert(msgs[1].prio <= msgs[0].prio);
        assert(putback(msgs.subrange(1, msgs.len() as int), msgs[0])
            == seq![msgs[0]] + msgs.subrange(1, msgs.len() as int));
        assert(seq![msgs[0]] + msgs.subrange(1, msgs.len() as int) =~= msgs);
    }
}

/// **W2 headline**: after any trace from a fresh queue, the queue never
/// exceeds `mq_maxmsg` and every payload fits `mq_msgsize` -- the bounded
/// re-check protocol never over-provisions capacity.
pub open spec fn capacity_ok(s: St) -> bool {
    s.q.msgs.len() <= s.q.max_msg && all_len_within(s.q.msgs, s.q.max_size)
}

pub proof fn w2_capacity(max_msg: int, max_size: int, ops: Seq<Op>)
    requires 0 < max_msg <= MQ_MSG_MAX, 0 < max_size <= MQ_MSGSIZE_MAX,
    ensures capacity_ok(run(init(max_msg, max_size), ops)),
{
    init_wf(max_msg, max_size);
    run_preserves_wf(init(max_msg, max_size), ops);
}

// ── W3: FIFO within a priority ────────────────────────────────────────────

/// In an ordered queue, equal-priority messages are in send-ticket order.
pub proof fn w3_fifo_within_priority(msgs: Seq<Msg>, i: int, j: int)
    requires
        ordered(msgs),
        0 <= i && i < j && j < msgs.len(),
        msgs[i].prio == msgs[j].prio,
    ensures msgs[i].ticket < msgs[j].ticket,
{
    ordered_pair(msgs, i, j);
}

/// The receive-order form: an earlier-sent equal-priority message sits
/// before a later one, so (receives pop the front) it is received first.
pub proof fn w3_send_order_is_recv_order(msgs: Seq<Msg>, i: int, j: int)
    requires
        ordered(msgs),
        0 <= i && i < msgs.len(),
        0 <= j && j < msgs.len(),
        msgs[i].prio == msgs[j].prio,
        msgs[i].ticket < msgs[j].ticket,
    ensures i < j,
{
    if i > j {
        ordered_pair(msgs, j, i);
    }
}

// ── W4: priority order ───────────────────────────────────────────────────

/// In an ordered queue, index order is priority order: everything at a
/// lower index has priority at least as high.
pub proof fn w4_priority_order(msgs: Seq<Msg>, i: int, j: int)
    requires ordered(msgs), 0 <= i && i < j && j < msgs.len(),
    ensures msgs[i].prio >= msgs[j].prio, before(msgs[i], msgs[j]),
{
    ordered_pair(msgs, i, j);
}

/// **W4 headline**: a higher-priority message is always received before a
/// lower-priority one -- including one that was already queued when it
/// arrived, because `insert_msg` (proved ordered) places it first.
pub proof fn w4_high_before_low(msgs: Seq<Msg>, i: int, j: int)
    requires
        ordered(msgs),
        0 <= i && i < msgs.len(),
        0 <= j && j < msgs.len(),
        msgs[i].prio > msgs[j].prio,
    ensures i < j,
{
    if i > j {
        ordered_pair(msgs, j, i);
    }
}

// ── W5: no stranded waiter ───────────────────────────────────────────────

/// A timed sender retry past its deadline returns `ETIMEDOUT` instead of
/// parking (`mqueue.rs:610`).
pub proof fn w5_timed_send_never_sleeps(s: St, prio: int, len: nat, baseline: int)
    requires wf(s), s.q.msgs.len() == s.q.max_msg, len <= s.q.max_size, s.w.seq == baseline,
    ensures send_step(s, prio, len, false, baseline, true, false).res == OpResult::TimedOut,
{
}

/// A timed receiver retry past its deadline returns `ETIMEDOUT`
/// (`mqueue.rs:699`).
pub proof fn w5_timed_recv_never_sleeps(s: St, baseline: int)
    requires wf(s), s.q.msgs.len() == 0, s.w.seq == baseline,
    ensures recv_step(s, false, baseline, true, false).res == OpResult::TimedOut,
{
}

/// An interruptible park returns `EINTR` on a pending signal
/// (`mqueue.rs:613`, `:617`).
pub proof fn w5_signal_send_never_sleeps(s: St, prio: int, len: nat, baseline: int)
    requires wf(s), s.q.msgs.len() == s.q.max_msg, len <= s.q.max_size, s.w.seq == baseline,
    ensures send_step(s, prio, len, false, baseline, false, true).res == OpResult::Interrupted,
{
}

/// A wake is always an exit: it drains the parked sets.
pub proof fn w5_wake_is_exit(s: St)
    ensures wake(s).w.blocked_s == 0, wake(s).w.blocked_r == 0,
{
}

/// Unlink is invisible to the park/wake protocol: no escape path consults
/// the name, so removing it cannot strand a waiter.
pub proof fn w5_unlink_keeps_paths(s: St)
    ensures
        wake(unlink_op(s)).w == wake(s).w,
        park_sender(unlink_op(s)).w == park_sender(s).w,
        park_receiver(unlink_op(s)).w == park_receiver(s).w,
{
}

/// **W5 headline**: a parked sender is never stranded -- a wake drains it,
/// and a timed retry past the deadline exits with `ETIMEDOUT` rather than
/// sleeping again.
pub proof fn w5_waiter_has_exit(s: St, prio: int, len: nat)
    requires wf(s), s.w.blocked_s > 0, len <= s.q.max_size,
    ensures
        wake(s).w.blocked_s == 0,
        send_step(wake(s), prio, len, false, wake(s).w.seq, true, false).res != OpResult::Parks,
{
    assert(s.q.msgs.len() == s.q.max_msg);
    assert(wake(s).q.msgs.len() == s.q.max_msg);
}

// ── W6: the park holds no queue lock ──────────────────────────────────────

/// A peer trying to take the queue lock while it is held makes no progress.
pub open spec fn try_acquire(s: St) -> bool {
    !s.locked
}

pub open spec fn acquire(s: St) -> St {
    mk_st(s.q, s.w, true)
}

/// Counterfactual: a park that kept the queue lock held across the sleep.
pub open spec fn park_sender_locked(s: St) -> St {
    mk_st(s.q, mk_w(s.w.blocked_s + 1, s.w.blocked_r, s.w.runnable_s, s.w.runnable_r, s.w.seq), true)
}

/// **W6**: parking is only reachable with the queue lock released
/// (`mqueue.rs:582-600` / `:661-673` scope the lock to the re-check;
/// `park_mq` at `:616`/`:705` and the wake at `:607`/`:696` run outside it).
pub proof fn w6_park_holds_no_lock(s: St)
    requires wf(s),
    ensures !park_sender(s).locked, !park_receiver(s).locked,
{
}

/// Counterfactual witness: a lock-holding park is not well-formed, and a
/// peer spins on the lock (no progress) until the parked thread runs again.
pub proof fn w6_locked_park_starves_peer(s: St)
    ensures
        !wf(park_sender_locked(s)),
        !try_acquire(park_sender_locked(s)),
        acquire(park_sender_locked(s)) == park_sender_locked(s),
{
}

/// Every op ends unlocked (the park branch included) -- a corollary of wf
/// preservation.
pub proof fn w6_steps_keep_unlocked(s: St, op: Op)
    requires wf(s),
    ensures !run_op(s, op).locked,
{
    run_op_preserves_wf(s, op);
}

// ── traces ────────────────────────────────────────────────────────────────

pub proof fn run_op_preserves_wf(s: St, op: Op)
    requires wf(s),
    ensures wf(run_op(s, op)),
{
    match op {
        Op::Send(prio, len, nonblock, baseline, timed_out, interrupted) =>
            send_preserves_wf(s, prio, len, nonblock, baseline, timed_out, interrupted),
        Op::Recv(nonblock, baseline, timed_out, interrupted) =>
            recv_preserves_wf(s, nonblock, baseline, timed_out, interrupted),
        Op::Wake => wake_preserves_wf(s),
        Op::Unlink => unlink_preserves_wf(s),
    }
}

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

/// Headline spanning W1/W2/W4/W6: every trace from a fresh queue keeps the
/// state invariant -- capacity never exceeded, payloads within
/// `mq_msgsize`, priority order preserved, no parked thread on a satisfied
/// condition, and the queue lock never held in a reachable state.
pub proof fn trace_keeps_invariants(max_msg: int, max_size: int, ops: Seq<Op>)
    requires 0 < max_msg <= MQ_MSG_MAX, 0 < max_size <= MQ_MSGSIZE_MAX,
    ensures wf(run(init(max_msg, max_size), ops)),
{
    init_wf(max_msg, max_size);
    run_preserves_wf(init(max_msg, max_size), ops);
}

fn main() {}

} // verus!
