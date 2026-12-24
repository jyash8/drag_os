//! Formal model of DragOS pipe semantics: `PipeBuffer`, `read_pipe_impl` and
//! `write_pipe_impl` (`crates/kernel/src/fs/vfs.rs`), the pipe arm of `poll`
//! (`arch/x86_64/syscalls/fsio/poll.rs:156`), the fd-close wake
//! (`arch/x86_64/syscalls/fsio.rs:1856-1862`) and the
//! `wake_pipe_waiters` / `PIPE_WAKE_SEQ` park protocol (`tasks/wait.rs`).
//!
//! Guest-validated by `pipe_probe`..`pipe_probe8` (`crates/tools/src/
//! test_runner.rs`) and `initrd/pipe_raw_probe.c`; the lseek/ESPIPE rule was
//! dissected in `artifacts/coherence-audit/PIPE-FIX2.md`.
//!
//! Standalone hand-copied model (AGENTS.md §13, audit C1): it is not linked
//! against the kernel. Invariant list, kernel map, witnesses and unmodelled
//! scope are in `artifacts/coherence-audit/PIPE-MODEL.md`.
//!
//! Run: `/home/jyash8/.cargo/bin/verus crates/kernel-spec/src/pipe_model.rs
//! --verify-root`

use vstd::prelude::*;
use vstd::seq::*;
use vstd::seq_lib::*;

verus! {

// ── constants pinned to the kernel side ─────────────────────────────────────

/// `PIPE_BUF`, the write-atomicity quantum (`fs/vfs.rs:67`).
pub spec const PIPE_BUF: int = 4096;
/// Default `PipeBuffer::new().capacity` -- 64 KiB like Linux (`fs/vfs.rs:90`).
pub spec const PIPE_DEFAULT_CAP: int = 65536;
/// `PIPE_MAX_SIZE`, the `F_SETPIPE_SZ` ceiling (`fs/vfs.rs:71`).
pub spec const PIPE_MAX_SIZE: int = 1048576;
/// `VNode::lseek` on a pipe returns `-29` = `-ESPIPE` (`fs/vfs.rs:1066`).
pub spec const ESPIPE: int = 29;
pub spec const EBADF: int = 9;
pub spec const EAGAIN: int = 11;
pub spec const EPIPE: int = 32;

// ── results ─────────────────────────────────────────────────────────────────

pub enum OpResult {
    /// `Ok(min(buf.len(), buffered))` from `read_pipe_impl` / `Ok(n)` from
    /// `write_pipe_impl` (`fs/vfs.rs:1318-1323`, `:1357-1362`).
    Data(int),
    /// `Ok(0)`: empty buffer and no live write end (`fs/vfs.rs:1297-1300`).
    Eof,
    /// `EAGAIN` (`fs/vfs.rs:1301-1303`, `:1342-1344`).
    WouldBlock,
    /// Parked on `PIPE_WAIT_QUEUE` (`fs/vfs.rs:1304-1306`, `:1345-1347`).
    Parks,
    /// `EPIPE`: no live read end (`fs/vfs.rs:1338-1340`).
    BrokenPipe,
    /// `EBADF`: read on a write-only end, write on a read-only end
    /// (`fs/vfs.rs:1292-1294`, `:1333-1335`).
    BadFd,
    /// `lseek` return value, in isize form (`fs/vfs.rs:1066`).
    Seek(int),
}

// ── state ───────────────────────────────────────────────────────────────────

/// `PipeBuffer` (`fs/vfs.rs:73-84`): the shared queue plus the end tokens.
pub struct Buf {
    /// `PipeBuffer.buffer`: queued bytes, delivered FIFO from the front.
    pub data: Seq<int>,
    /// `PipeBuffer.capacity` (`fs/vfs.rs:75`; default 64 KiB `:90`).
    pub cap: int,
    /// Live read ends == `Arc::strong_count(read_token) - 1` (`:76`).
    pub read_ends: int,
    /// Live write ends == `Arc::strong_count(write_token) - 1` (`:77`).
    pub write_ends: int,
}

/// Ghost observation log of the byte stream.
pub struct Log {
    /// Every byte returned to userspace by reads, in order.
    pub delivered: Seq<int>,
    /// Every byte accepted from userspace by writes, in order.
    pub produced: Seq<int>,
}

/// `PIPE_WAIT_QUEUE` and `PIPE_WAKE_SEQ` (`tasks/wait.rs:8`, `:31`).
pub struct Waiters {
    /// Threads parked in a pipe read.
    pub blocked_r: int,
    /// Threads parked in a pipe write.
    pub blocked_w: int,
    /// Readers woken (delivered to a run queue) and not yet run.
    pub runnable_r: int,
    /// Writers woken and not yet run.
    pub runnable_w: int,
    /// `PIPE_WAKE_SEQ`: bumped by every wake under `SCHEDULER`
    /// (`tasks/wait.rs:646-648`).
    pub seq: int,
}

pub struct St {
    pub b: Buf,
    pub l: Log,
    pub w: Waiters,
}

/// One syscall attempt: the resulting state plus its return value.
pub struct Step {
    pub st: St,
    pub res: OpResult,
}

// ── constructors ────────────────────────────────────────────────────────────

pub open spec fn mk_buf(data: Seq<int>, cap: int, read_ends: int, write_ends: int) -> Buf {
    Buf { data: data, cap: cap, read_ends: read_ends, write_ends: write_ends }
}

pub open spec fn mk_log(delivered: Seq<int>, produced: Seq<int>) -> Log {
    Log { delivered: delivered, produced: produced }
}

pub open spec fn mk_waiters(
    blocked_r: int,
    blocked_w: int,
    runnable_r: int,
    runnable_w: int,
    seq: int,
) -> Waiters {
    Waiters {
        blocked_r: blocked_r,
        blocked_w: blocked_w,
        runnable_r: runnable_r,
        runnable_w: runnable_w,
        seq: seq,
    }
}

pub open spec fn mk_st(b: Buf, l: Log, w: Waiters) -> St {
    St { b: b, l: l, w: w }
}

/// A freshly created pipe: empty, default-sized, both ends open by the
/// creator (`pipe(2)`: one read fd, one write fd).
pub open spec fn init(cap: int) -> St {
    mk_st(
        mk_buf(seq![], cap, 1, 1),
        mk_log(seq![], seq![]),
        mk_waiters(0, 0, 0, 0, 0),
    )
}

// ── well-formedness ─────────────────────────────────────────────────────────

pub open spec fn min_i(a: int, b: int) -> int {
    if a < b { a } else { b }
}

/// First `n` bytes (clamped) -- the bytes a read hands out.
pub open spec fn take_n(s: Seq<int>, n: int) -> Seq<int> {
    s.subrange(0, min_i(n, s.len() as int))
}

/// Everything after the first `n` bytes (clamped) -- what stays queued.
pub open spec fn drop_n(s: Seq<int>, n: int) -> Seq<int> {
    s.subrange(min_i(n, s.len() as int), s.len() as int)
}

/// The state invariant. The last conjunct is **P1**: the byte stream is
/// conserved -- `produced == delivered + buffered` means every byte written
/// is either already delivered, in order, or still queued after it: no byte
/// is duplicated, lost or reordered.
pub open spec fn wf(s: St) -> bool {
    &&& s.b.cap > 0
    &&& s.b.data.len() <= s.b.cap
    &&& s.b.read_ends >= 0
    &&& s.b.write_ends >= 0
    &&& s.w.blocked_r >= 0
    &&& s.w.blocked_w >= 0
    &&& s.w.runnable_r >= 0
    &&& s.w.runnable_w >= 0
    &&& s.l.produced == s.l.delivered + s.b.data
}

// ── wait-queue transitions (wake_pipe_waiters, tasks/wait.rs:635-675) ────────

/// `wake_pipe_waiters`: bump `PIPE_WAKE_SEQ`, then move every parked thread
/// to the runnable set (the kernel drains the whole queue and calls
/// `wake_to_local` on each claimed handle, `tasks/wait.rs:650-675`).
pub open spec fn wake(w: Waiters) -> Waiters {
    mk_waiters(0, 0, w.runnable_r + w.blocked_r, w.runnable_w + w.blocked_w, w.seq + 1)
}

pub open spec fn park_reader(w: Waiters) -> Waiters {
    mk_waiters(w.blocked_r + 1, w.blocked_w, w.runnable_r, w.runnable_w, w.seq)
}

pub open spec fn park_writer(w: Waiters) -> Waiters {
    mk_waiters(w.blocked_r, w.blocked_w + 1, w.runnable_r, w.runnable_w, w.seq)
}

/// A woken reader runs (consumes one runnable slot).
pub open spec fn run_reader(w: Waiters) -> Waiters {
    mk_waiters(
        w.blocked_r,
        w.blocked_w,
        if w.runnable_r > 0 { w.runnable_r - 1 } else { 0 },
        w.runnable_w,
        w.seq,
    )
}

/// A woken writer runs.
pub open spec fn run_writer(w: Waiters) -> Waiters {
    mk_waiters(
        w.blocked_r,
        w.blocked_w,
        w.runnable_r,
        if w.runnable_w > 0 { w.runnable_w - 1 } else { 0 },
        w.seq,
    )
}

// ── operations ──────────────────────────────────────────────────────────────

/// `read_pipe_impl` (`fs/vfs.rs:1286-1325`). `buf` is the caller's buffer;
/// only its length matters. The data branch is taken **before** the EOF
/// test -- that ordering is P2 (`fs/vfs.rs:1297`).
pub open spec fn read_op(s: St, buf: Seq<int>, nonblock: bool) -> Step {
    if s.b.data.len() > 0 {
        Step {
            st: mk_st(
                mk_buf(
                    drop_n(s.b.data, buf.len() as int),
                    s.b.cap,
                    s.b.read_ends,
                    s.b.write_ends,
                ),
                mk_log(s.l.delivered + take_n(s.b.data, buf.len() as int), s.l.produced),
                wake(run_reader(s.w)),
            ),
            res: OpResult::Data(min_i(buf.len() as int, s.b.data.len() as int)),
        }
    } else if s.b.write_ends == 0 {
        Step { st: mk_st(s.b, s.l, run_reader(s.w)), res: OpResult::Eof }
    } else if nonblock {
        Step { st: mk_st(s.b, s.l, run_reader(s.w)), res: OpResult::WouldBlock }
    } else {
        Step {
            st: mk_st(s.b, s.l, park_reader(run_reader(s.w))),
            res: OpResult::Parks,
        }
    }
}

/// `write_pipe_impl` (`fs/vfs.rs:1327-1364`). The EPIPE test precedes the
/// capacity test; a partial write is possible at `cap - len` bytes.
pub open spec fn write_op(s: St, bytes: Seq<int>, nonblock: bool) -> Step {
    if s.b.read_ends == 0 {
        Step { st: mk_st(s.b, s.l, run_writer(s.w)), res: OpResult::BrokenPipe }
    } else if s.b.data.len() >= s.b.cap {
        if nonblock {
            Step { st: mk_st(s.b, s.l, run_writer(s.w)), res: OpResult::WouldBlock }
        } else {
            Step {
                st: mk_st(s.b, s.l, park_writer(run_writer(s.w))),
                res: OpResult::Parks,
            }
        }
    } else {
        Step {
            st: mk_st(
                mk_buf(
                    s.b.data + take_n(bytes, s.b.cap - s.b.data.len()),
                    s.b.cap,
                    s.b.read_ends,
                    s.b.write_ends,
                ),
                mk_log(
                    s.l.delivered,
                    s.l.produced + take_n(bytes, s.b.cap - s.b.data.len()),
                ),
                wake(run_writer(s.w)),
            ),
            res: OpResult::Data(min_i(bytes.len() as int, s.b.cap - s.b.data.len())),
        }
    }
}

/// Closing a read-end fd (`sys_close` -> `close_file`): the token drops,
/// then `wake_pipe_waiters` runs (`syscalls/fsio.rs:1856-1862`).
/// Saturating: a pipe fd always holds a token, so the 0 case is unreachable.
pub open spec fn close_read_end(s: St) -> St {
    mk_st(
        mk_buf(
            s.b.data,
            s.b.cap,
            if s.b.read_ends > 0 { s.b.read_ends - 1 } else { 0 },
            s.b.write_ends,
        ),
        s.l,
        wake(s.w),
    )
}

/// Closing a write-end fd: drops one write token, then wakes -- this is what
/// turns a parked reader into EOF.
pub open spec fn close_write_end(s: St) -> St {
    mk_st(
        mk_buf(
            s.b.data,
            s.b.cap,
            s.b.read_ends,
            if s.b.write_ends > 0 { s.b.write_ends - 1 } else { 0 },
        ),
        s.l,
        wake(s.w),
    )
}

/// A bare `wake_pipe_waiters` from any other source (poll activity, net,
/// epoll, ...) -- `tasks/wait.rs:635`.
pub open spec fn wake_op(s: St) -> St {
    mk_st(s.b, s.l, wake(s.w))
}

/// `VNode::lseek` on a pipe: `VNode::Pipe { .. } => return -29`
/// (`fs/vfs.rs:1066`; rationale `:1059-1065`). P6: every pipe, every
/// offset/whence, always `-ESPIPE`, never 0.
pub open spec fn seek_op(s: St, offset: int, whence: int) -> Step {
    Step { st: s, res: OpResult::Seek(-ESPIPE) }
}

/// Pre-fix behaviour: the catch-all arm returned 0 and changed nothing.
/// Kept only to witness the data loss in `legacy_seek_loses_surplus`.
pub open spec fn legacy_seek_op(s: St, offset: int, whence: int) -> Step {
    Step { st: s, res: OpResult::Seek(0) }
}

/// `read_pipe_impl` on a write-only end: `EBADF` (`fs/vfs.rs:1292-1294`).
pub open spec fn read_wrong_end(s: St) -> Step {
    Step { st: s, res: OpResult::BadFd }
}

/// `write_pipe_impl` on a read-only end: `EBADF` (`fs/vfs.rs:1333-1335`).
pub open spec fn write_wrong_end(s: St) -> Step {
    Step { st: s, res: OpResult::BadFd }
}

// ── poll arm (arch/x86_64/syscalls/fsio/poll.rs:156-188) ────────────────────

pub struct PollMask {
    pub pollin: bool,
    pub pollout: bool,
    pub pollhup: bool,
    pub pollerr: bool,
}

/// Read end: `POLLIN` iff data was requested and is buffered; when the last
/// writer is gone, `POLLHUP | POLLIN` unconditionally (`poll.rs:159-174`).
pub open spec fn poll_read(s: St, want_in: bool) -> PollMask {
    PollMask {
        pollin: (want_in && s.b.data.len() > 0) || s.b.write_ends == 0,
        pollout: false,
        pollhup: s.b.write_ends == 0,
        pollerr: false,
    }
}

/// Write end: `POLLERR | POLLHUP` when the last reader is gone;
/// `POLLOUT` iff requested and space exists (`poll.rs:175-187`).
pub open spec fn poll_write(s: St, want_out: bool) -> PollMask {
    PollMask {
        pollin: false,
        pollout: want_out && s.b.data.len() < s.b.cap,
        pollhup: s.b.read_ends == 0,
        pollerr: s.b.read_ends == 0,
    }
}

// ── the counterfactual "write without wake" (P5's failure mode) ────────────

/// Not a kernel function: the same enqueue `write_pipe_impl` does, with the
/// `wake_pipe_waiters` call omitted. Used to witness why P5 matters.
pub open spec fn write_op_lost_wake(s: St, bytes: Seq<int>) -> St {
    mk_st(
        mk_buf(
            s.b.data + take_n(bytes, s.b.cap - s.b.data.len()),
            s.b.cap,
            s.b.read_ends,
            s.b.write_ends,
        ),
        mk_log(
            s.l.delivered,
            s.l.produced + take_n(bytes, s.b.cap - s.b.data.len()),
        ),
        run_writer(s.w),
    )
}

// ── trace model ────────────────────────────────────────────────────────────

pub enum Op {
    Read(Seq<int>, bool),
    Write(Seq<int>, bool),
    CloseRead,
    CloseWrite,
    Wake,
}

pub open spec fn run_op(s: St, op: Op) -> St {
    match op {
        Op::Read(buf, nb) => read_op(s, buf, nb).st,
        Op::Write(bytes, nb) => write_op(s, bytes, nb).st,
        Op::CloseRead => close_read_end(s),
        Op::CloseWrite => close_write_end(s),
        Op::Wake => wake_op(s),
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

// ── P1: conservation across every operation and every trace ─────────────────

pub proof fn wf_init(cap: int)
    requires cap > 0,
    ensures wf(init(cap)),
{
}

pub proof fn wake_preserves_wf(s: St)
    requires wf(s),
    ensures wf(wake_op(s)),
{
}

pub proof fn close_read_preserves_wf(s: St)
    requires wf(s),
    ensures wf(close_read_end(s)),
{
}

pub proof fn close_write_preserves_wf(s: St)
    requires wf(s),
    ensures wf(close_write_end(s)),
{
}

/// P1 for a read: the bytes handed out are exactly the front of the queue
/// (FIFO), the rest stays queued, and `produced == delivered + buffered`
/// is re-established with the two pieces re-associated.
pub proof fn read_preserves_wf(s: St, buf: Seq<int>, nonblock: bool)
    requires wf(s),
    ensures wf(read_op(s, buf, nonblock).st),
{
    if s.b.data.len() > 0 {
        let k = min_i(buf.len() as int, s.b.data.len() as int);
        assert(0 <= k && k <= s.b.data.len());
        assert(s.b.data =~= s.b.data.subrange(0, k)
            + s.b.data.subrange(k, s.b.data.len() as int));
        assert(s.b.data == s.b.data.subrange(0, k)
            + s.b.data.subrange(k, s.b.data.len() as int));
        lemma_concat_associative(
            s.l.delivered,
            s.b.data.subrange(0, k),
            s.b.data.subrange(k, s.b.data.len() as int),
        );
        lemma_seq_subrange_len(s.b.data, k, s.b.data.len() as int);
    } else if s.b.write_ends == 0 {
    } else if nonblock {
    } else {
    }
}

/// P1 for a write: the accepted prefix is appended to both the queue and
/// the produced log, so the conservation equation still holds.
pub proof fn write_preserves_wf(s: St, bytes: Seq<int>, nonblock: bool)
    requires wf(s),
    ensures wf(write_op(s, bytes, nonblock).st),
{
    if s.b.read_ends == 0 {
    } else if s.b.data.len() >= s.b.cap {
        if nonblock {
        } else {
        }
    } else {
        let space = s.b.cap - s.b.data.len();
        let kb = take_n(bytes, space);
        assert(space > 0);
        take_n_len(bytes, space);
        assert(kb.len() <= space);
        lemma_concat_associative(s.l.delivered, s.b.data, kb);
    }
}

/// `take_n(s, n).len() == min(n, s.len())` (`lemma_seq_subrange_len`).
pub proof fn take_n_len(s: Seq<int>, n: int)
    requires 0 <= n,
    ensures take_n(s, n).len() == min_i(n, s.len() as int),
{
    assert(0 <= min_i(n, s.len() as int) <= s.len());
    lemma_seq_subrange_len(s, 0, min_i(n, s.len() as int));
}

pub proof fn run_op_preserves_wf(s: St, op: Op)
    requires wf(s),
    ensures wf(run_op(s, op)),
{
    match op {
        Op::Read(buf, nb) => read_preserves_wf(s, buf, nb),
        Op::Write(bytes, nb) => write_preserves_wf(s, bytes, nb),
        Op::CloseRead => close_read_preserves_wf(s),
        Op::CloseWrite => close_write_preserves_wf(s),
        Op::Wake => wake_preserves_wf(s),
    }
}

/// **P1 headline**: every trace from a well-formed state stays conserved.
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

/// P1 corollary: delivered bytes are a prefix of produced bytes (nothing is
/// delivered out of order and nothing appears that was never written).
pub proof fn delivered_is_prefix(s: St)
    requires wf(s),
    ensures s.l.delivered == s.l.produced.take(s.l.delivered.len() as int),
{
    assert(s.l.produced == s.l.delivered + s.b.data);
    assert(s.l.produced.take(s.l.delivered.len() as int)
        =~= (s.l.delivered + s.b.data).take(s.l.delivered.len() as int));
    lemma_seq_append_take_skip(s.l.delivered, s.b.data, s.l.delivered.len() as int);
    assert(s.l.produced.take(s.l.delivered.len() as int) =~= s.l.delivered);
}

/// P1 corollary: counts balance -- delivered + buffered == produced.
pub proof fn delivered_plus_buffered(s: St)
    requires wf(s),
    ensures s.l.delivered.len() + s.b.data.len() == s.l.produced.len(),
{
}

// ── P2: buffered data is returned before EOF ──────────────────────────────

/// Unfolds `read_op` into its four branches.
pub proof fn read_op_unfold(s: St, buf: Seq<int>, nonblock: bool)
    ensures
        s.b.data.len() > 0 ==> read_op(s, buf, nonblock).res
            == OpResult::Data(min_i(buf.len() as int, s.b.data.len() as int)),
        s.b.data.len() == 0 && s.b.write_ends == 0
            ==> read_op(s, buf, nonblock).res == OpResult::Eof,
        s.b.data.len() == 0 && s.b.write_ends > 0 && nonblock
            ==> read_op(s, buf, nonblock).res == OpResult::WouldBlock,
        s.b.data.len() == 0 && s.b.write_ends > 0 && !nonblock
            ==> read_op(s, buf, nonblock).res == OpResult::Parks,
{
    if s.b.data.len() > 0 {
        assert(read_op(s, buf, nonblock).res
            == OpResult::Data(min_i(buf.len() as int, s.b.data.len() as int)));
    } else if s.b.write_ends == 0 {
        assert(read_op(s, buf, nonblock).res == OpResult::Eof);
    } else if nonblock {
        assert(read_op(s, buf, nonblock).res == OpResult::WouldBlock);
    } else {
        assert(read_op(s, buf, nonblock).res == OpResult::Parks);
    }
}

/// Unfolds `write_op` into its branches.
pub proof fn write_op_unfold(s: St, bytes: Seq<int>, nonblock: bool)
    ensures
        s.b.read_ends == 0
            ==> write_op(s, bytes, nonblock).res == OpResult::BrokenPipe,
        s.b.read_ends > 0 && s.b.data.len() >= s.b.cap && nonblock
            ==> write_op(s, bytes, nonblock).res == OpResult::WouldBlock,
        s.b.read_ends > 0 && s.b.data.len() >= s.b.cap && !nonblock
            ==> write_op(s, bytes, nonblock).res == OpResult::Parks,
        s.b.read_ends > 0 && s.b.data.len() < s.b.cap
            ==> write_op(s, bytes, nonblock).res
                == OpResult::Data(min_i(bytes.len() as int, s.b.cap - s.b.data.len())),
{
    if s.b.read_ends == 0 {
        assert(write_op(s, bytes, nonblock).res == OpResult::BrokenPipe);
    } else if s.b.data.len() >= s.b.cap {
        if nonblock {
            assert(write_op(s, bytes, nonblock).res == OpResult::WouldBlock);
        } else {
            assert(write_op(s, bytes, nonblock).res == OpResult::Parks);
        }
    } else {
        assert(write_op(s, bytes, nonblock).res
            == OpResult::Data(min_i(bytes.len() as int, s.b.cap - s.b.data.len())));
    }
}

/// **P2**: a non-empty buffer always yields data, even with every write end
/// closed. This is the POSIX rule (`data before EOF`) that wedged browsers
/// when violated.
pub proof fn read_data_before_eof(s: St, buf: Seq<int>, nonblock: bool)
    requires s.b.data.len() > 0,
    ensures matches!(read_op(s, buf, nonblock).res, OpResult::Data(_)),
{
    read_op_unfold(s, buf, nonblock);
}

// ── P3: EOF iff empty and all write ends closed ───────────────────────────

/// **P3**: `read` returns 0 exactly when the buffer is empty and no write
/// end is live. Both directions, for blocking and non-blocking reads.
pub proof fn read_eof_iff(s: St, buf: Seq<int>, nonblock: bool)
    ensures read_op(s, buf, nonblock).res == OpResult::Eof
        <==> (s.b.data.len() == 0 && s.b.write_ends == 0),
{
    read_op_unfold(s, buf, nonblock);
    if s.b.data.len() > 0 {
        assert(read_op(s, buf, nonblock).res != OpResult::Eof);
    } else if s.b.write_ends == 0 {
        assert(read_op(s, buf, nonblock).res == OpResult::Eof);
    } else if nonblock {
        assert(read_op(s, buf, nonblock).res == OpResult::WouldBlock);
    } else {
        assert(read_op(s, buf, nonblock).res == OpResult::Parks);
    }
}

// ── P4: a reader that finds data never parks ─────────────────────────────

/// **P4**: data present => the read returns `Data`, never parks.
pub proof fn reader_with_data_never_parks(s: St, buf: Seq<int>, nonblock: bool)
    requires s.b.data.len() > 0,
    ensures read_op(s, buf, nonblock).res != OpResult::Parks,
{
    read_op_unfold(s, buf, nonblock);
}

/// P4 converse: parking implies the buffer was empty (and a writer lives and
/// the read was blocking).
pub proof fn reader_parks_only_when_empty(s: St, buf: Seq<int>, nonblock: bool)
    requires wf(s),
    ensures read_op(s, buf, nonblock).res == OpResult::Parks
        ==> (s.b.data.len() == 0 && s.b.write_ends > 0 && !nonblock),
{
    read_op_unfold(s, buf, nonblock);
    if s.b.data.len() > 0 {
        assert(read_op(s, buf, nonblock).res != OpResult::Parks);
    } else if s.b.write_ends == 0 {
        assert(read_op(s, buf, nonblock).res != OpResult::Parks);
    } else if nonblock {
        assert(read_op(s, buf, nonblock).res != OpResult::Parks);
    } else {
        assert(read_op(s, buf, nonblock).res == OpResult::Parks);
        assert(s.b.data.len() == 0 && s.b.write_ends > 0 && !nonblock);
    }
}

// ── P5: wakes reach the runnable side ─────────────────────────────────────

/// A successful write wakes every parked reader.
pub proof fn write_wakes_blocked_reader(s: St, bytes: Seq<int>, nonblock: bool)
    requires wf(s), s.b.read_ends > 0, s.b.data.len() < s.b.cap, s.w.blocked_r > 0,
    ensures
        write_op(s, bytes, nonblock).st.w.blocked_r == 0,
        write_op(s, bytes, nonblock).st.w.runnable_r >= 1,
{
    write_op_unfold(s, bytes, nonblock);
}

/// **P5 (read side)**: a non-empty write leaves a previously parked reader
/// runnable *and* the buffer non-empty, so its next read cannot re-park
/// (P2 + P4 composed).
pub proof fn write_with_bytes_makes_reader_ready(
    s: St,
    bytes: Seq<int>,
    nonblock: bool,
)
    requires
        wf(s),
        s.b.read_ends > 0,
        s.b.data.len() < s.b.cap,
        s.w.blocked_r > 0,
        bytes.len() > 0,
    ensures
        write_op(s, bytes, nonblock).st.w.blocked_r == 0,
        write_op(s, bytes, nonblock).st.w.runnable_r >= 1,
        write_op(s, bytes, nonblock).st.b.data.len() > 0,
{
    write_op_unfold(s, bytes, nonblock);
    write_wakes_blocked_reader(s, bytes, nonblock);
    let space = s.b.cap - s.b.data.len();
    assert(space > 0);
    take_n_len(bytes, space);
    assert(take_n(bytes, space).len() >= 1);
}

/// A successful read wakes every parked writer.
pub proof fn read_wakes_blocked_writer(s: St, buf: Seq<int>, nonblock: bool)
    requires wf(s), s.b.data.len() > 0, s.w.blocked_w > 0,
    ensures
        read_op(s, buf, nonblock).st.w.blocked_w == 0,
        read_op(s, buf, nonblock).st.w.runnable_w >= 1,
{
    read_op_unfold(s, buf, nonblock);
}

/// Closing the last write end wakes a parked reader ...
pub proof fn last_writer_close_wakes_reader(s: St)
    requires wf(s), s.b.write_ends == 1, s.w.blocked_r > 0,
    ensures
        close_write_end(s).b.write_ends == 0,
        close_write_end(s).w.blocked_r == 0,
        close_write_end(s).w.runnable_r >= 1,
{
}

/// ... and closing a read end wakes a parked writer.
pub proof fn close_read_wakes_blocked_writer(s: St)
    requires wf(s), s.w.blocked_w > 0,
    ensures
        close_read_end(s).w.blocked_w == 0,
        close_read_end(s).w.runnable_w >= 1,
{
    assert(close_read_end(s).w == wake(s.w));
    assert(wake(s.w).runnable_w == s.w.runnable_w + s.w.blocked_w);
    assert(wake(s.w).blocked_w == 0);
}

/// ... and if the buffer was already drained, that reader now sees EOF.
pub proof fn reader_sees_eof_after_last_close(s: St, buf: Seq<int>)
    requires wf(s), s.b.write_ends == 1, s.b.data.len() == 0,
    ensures read_op(close_write_end(s), buf, false).res == OpResult::Eof,
{
    assert(close_write_end(s).b.write_ends == 0);
    assert(close_write_end(s).b.data.len() == 0);
    read_op_unfold(close_write_end(s), buf, false);
}

/// Closing the last read end turns the next write into EPIPE.
pub proof fn writer_sees_epipe_after_last_close(s: St)
    requires wf(s), s.b.read_ends == 1,
    ensures write_op(close_read_end(s), seq![1], false).res == OpResult::BrokenPipe,
{
    assert(close_read_end(s).b.read_ends == 0);
    write_op_unfold(close_read_end(s), seq![1], false);
}

/// The state invariant behind P4/P5: a parked reader implies an empty
/// buffer, and a parked writer implies a full buffer. If this holds, no
/// thread can be asleep while its condition is already satisfied.
pub open spec fn no_lost_wake(s: St) -> bool {
    &&& (s.w.blocked_r > 0 ==> s.b.data.len() == 0)
    &&& (s.w.blocked_w > 0 ==> s.b.data.len() >= s.b.cap)
}

pub proof fn init_no_lost_wake(cap: int)
    requires cap > 0,
    ensures no_lost_wake(init(cap)),
{
}

pub proof fn read_preserves_no_lost_wake(s: St, buf: Seq<int>, nonblock: bool)
    requires no_lost_wake(s),
    ensures no_lost_wake(read_op(s, buf, nonblock).st),
{
    if s.b.data.len() > 0 {
        assert(read_op(s, buf, nonblock).st.w.blocked_r == 0);
        assert(read_op(s, buf, nonblock).st.w.blocked_w == 0);
    } else if s.b.write_ends == 0 {
    } else if nonblock {
    } else {
        assert(read_op(s, buf, nonblock).st.b.data.len() == 0);
    }
}

pub proof fn write_preserves_no_lost_wake(s: St, bytes: Seq<int>, nonblock: bool)
    requires no_lost_wake(s),
    ensures no_lost_wake(write_op(s, bytes, nonblock).st),
{
    if s.b.read_ends == 0 {
    } else if s.b.data.len() >= s.b.cap {
        if nonblock {
        } else {
            assert(write_op(s, bytes, nonblock).st.w.blocked_w == s.w.blocked_w + 1);
            assert(write_op(s, bytes, nonblock).st.w.blocked_r == s.w.blocked_r);
            assert(write_op(s, bytes, nonblock).st.b.data.len() == s.b.data.len());
        }
    } else {
        assert(write_op(s, bytes, nonblock).st.w.blocked_r == 0);
        assert(write_op(s, bytes, nonblock).st.w.blocked_w == 0);
    }
}

pub proof fn close_read_preserves_no_lost_wake(s: St)
    requires no_lost_wake(s),
    ensures no_lost_wake(close_read_end(s)),
{
}

pub proof fn close_write_preserves_no_lost_wake(s: St)
    requires no_lost_wake(s),
    ensures no_lost_wake(close_write_end(s)),
{
}

pub proof fn wake_preserves_no_lost_wake(s: St)
    requires no_lost_wake(s),
    ensures no_lost_wake(wake_op(s)),
{
}

pub proof fn run_op_preserves_no_lost_wake(s: St, op: Op)
    requires no_lost_wake(s),
    ensures no_lost_wake(run_op(s, op)),
{
    match op {
        Op::Read(buf, nb) => read_preserves_no_lost_wake(s, buf, nb),
        Op::Write(bytes, nb) => write_preserves_no_lost_wake(s, bytes, nb),
        Op::CloseRead => close_read_preserves_no_lost_wake(s),
        Op::CloseWrite => close_write_preserves_no_lost_wake(s),
        Op::Wake => wake_preserves_no_lost_wake(s),
    }
}

pub proof fn run_preserves_no_lost_wake(s: St, ops: Seq<Op>)
    requires no_lost_wake(s),
    ensures no_lost_wake(run(s, ops)),
    decreases ops.len(),
{
    if ops.len() > 0 {
        run_op_preserves_no_lost_wake(s, ops[0]);
        run_preserves_no_lost_wake(run_op(s, ops[0]), ops.subrange(1, ops.len() as int));
    }
}

/// **P1 + P4 + P5 headline**: any trace from a fresh pipe keeps the byte
/// conservation invariant and never leaves a waiter parked on a satisfied
/// condition.
pub proof fn trace_keeps_invariants(cap: int, ops: Seq<Op>)
    requires cap > 0,
    ensures
        wf(run(init(cap), ops)),
        no_lost_wake(run(init(cap), ops)),
{
    wf_init(cap);
    init_no_lost_wake(cap);
    run_preserves_wf(init(cap), ops);
    run_preserves_no_lost_wake(init(cap), ops);
}

/// The check-then-park window: the kernel records the `PIPE_WAKE_SEQ`
/// baseline when it decides to park and re-checks it under `SCHEDULER`
/// (`tasks/wait.rs:28-34`). `Sleep` only if no wake intervened.
pub enum ParkDecision {
    Sleep,
    Recheck,
}

pub open spec fn park_decision(s: St, baseline: int) -> ParkDecision {
    if s.w.seq == baseline { ParkDecision::Sleep } else { ParkDecision::Recheck }
}

/// A successful write bumps `PIPE_WAKE_SEQ` by exactly one.
pub proof fn write_bumps_seq(s: St, bytes: Seq<int>, nonblock: bool)
    requires wf(s), s.b.read_ends > 0, s.b.data.len() < s.b.cap,
    ensures write_op(s, bytes, nonblock).st.w.seq == s.w.seq + 1,
{
    write_op_unfold(s, bytes, nonblock);
}

/// A reader whose baseline predates a write cannot sleep through it: the
/// park re-check sees the changed sequence and re-reads the buffer.
pub proof fn park_rechecks_after_write(
    s: St,
    bytes: Seq<int>,
    nonblock: bool,
    baseline: int,
)
    requires
        wf(s),
        s.b.read_ends > 0,
        s.b.data.len() < s.b.cap,
        baseline == s.w.seq,
    ensures park_decision(write_op(s, bytes, nonblock).st, baseline)
        == ParkDecision::Recheck,
{
    write_bumps_seq(s, bytes, nonblock);
}

/// Sleeping means nothing woke the thread since its baseline.
pub proof fn sleep_means_no_wake(s: St, baseline: int)
    requires park_decision(s, baseline) == ParkDecision::Sleep,
    ensures s.w.seq == baseline,
{
}

/// **P5 witness**: without the wake, a write leaves a reader parked with
/// data in the buffer -- exactly the lost-wakeup state `no_lost_wake`
/// forbids.
pub open spec fn bad_pipe_state(s: St) -> bool {
    &&& wf(s)
    &&& s.w.blocked_r > 0
    &&& s.b.data.len() > 0
}

pub proof fn lost_wake_witness()
    ensures bad_pipe_state(
        write_op_lost_wake(read_op(init(4), seq![], false).st, seq![7])
    ),
{
    let s0 = init(4);
    let s1 = read_op(s0, seq![], false).st;
    assert(s1.w.blocked_r == 1);
    assert(s1.b.data.len() == 0);
    let s2 = write_op_lost_wake(s1, seq![7]);
    assert(s2.b.data.len() == 1);
    assert(s2.w.blocked_r == 1);
    assert(wf(s2));
}

// ── P6: lseek on a pipe is ESPIPE ──────────────────────────────────────────

/// **P6**: the seek probe always answers `-ESPIPE` and never touches state.
pub proof fn seek_is_espipe(s: St, offset: int, whence: int)
    ensures
        seek_op(s, offset, whence).res == OpResult::Seek(-ESPIPE),
        seek_op(s, offset, whence).res != OpResult::Seek(0),
        seek_op(s, offset, whence).st == s,
{
}

/// Old seek arm: it reported success (0) and moved nothing.
pub proof fn legacy_seek_is_noop(s: St)
    ensures
        legacy_seek_op(s, -2, 1).res == OpResult::Seek(0),
        legacy_seek_op(s, -2, 1).st == s,
{
}

/// A block read of at least the buffered length drains the pipe: this is
/// what bash does when its seek probe reports "seekable".
pub proof fn block_read_drains(s: St, buf: Seq<int>)
    requires wf(s), s.b.data.len() > 0, buf.len() >= s.b.data.len(),
    ensures read_op(s, buf, false).st.b.data.len() == 0,
{
    assert(min_i(buf.len() as int, s.b.data.len() as int) == s.b.data.len());
}

/// The push-back seek on a pipe restores nothing -- combined with
/// `block_read_drains` and `legacy_seek_is_noop`, the surplus bytes bash did
/// not consume are gone (PIPE-FIX2.md).
pub proof fn noop_pushback_restores_nothing(s: St)
    ensures legacy_seek_op(s, -2, 1).st.b.data == s.b.data,
{
}

/// Under ESPIPE the client reads short instead, and the remainder stays
/// queued for the next read.
pub proof fn short_read_keeps_rest(s: St, buf: Seq<int>)
    requires
        wf(s),
        s.b.data.len() > 0,
        0 < buf.len() < s.b.data.len(),
    ensures
        read_op(s, buf, false).st.b.data.len() > 0,
        read_op(s, buf, false).st.b.data
            == s.b.data.subrange(buf.len() as int, s.b.data.len() as int),
{
    assert(min_i(buf.len() as int, s.b.data.len() as int) == buf.len());
    lemma_seq_subrange_len(s.b.data, buf.len() as int, s.b.data.len() as int);
}

/// What the probe result means for the client's read strategy (PIPE-FIX2):
/// ESPIPE -> byte-wise reads; anything else -> block read + push-back.
pub enum ReadMode {
    Unbuffered,
    Buffered,
}

pub open spec fn probe_mode(res: OpResult) -> ReadMode {
    if res == OpResult::Seek(-ESPIPE) { ReadMode::Unbuffered } else { ReadMode::Buffered }
}

pub proof fn pipe_probe_is_unbuffered(s: St, offset: int, whence: int)
    ensures probe_mode(seek_op(s, offset, whence).res) == ReadMode::Unbuffered,
{
}

/// Wrong-end calls fail `EBADF` and move nothing (`fs/vfs.rs:1292-1294`,
/// `:1333-1335`).
pub proof fn wrong_end_is_ebadf(s: St)
    ensures
        read_wrong_end(s).res == OpResult::BadFd,
        write_wrong_end(s).res == OpResult::BadFd,
        read_wrong_end(s).st == s,
        write_wrong_end(s).st == s,
{
}

// ── poll arm agreement ─────────────────────────────────────────────────────

/// When `poll` reports the read end ready, a blocking read makes progress:
/// it returns data or EOF, never parks or EAGAIN.
pub proof fn poll_read_ready_implies_progress(s: St, buf: Seq<int>)
    requires poll_read(s, true).pollin,
    ensures
        read_op(s, buf, false).res != OpResult::Parks,
        read_op(s, buf, false).res != OpResult::WouldBlock,
{
    read_op_unfold(s, buf, false);
    if s.b.data.len() > 0 {
    } else {
        assert(s.b.write_ends == 0);
    }
}

/// When `poll` reports `POLLERR | POLLHUP` on the write end, a write fails
/// with EPIPE rather than blocking or succeeding.
pub proof fn poll_write_err_implies_epipe(s: St)
    requires poll_write(s, true).pollerr,
    ensures write_op(s, seq![1], false).res == OpResult::BrokenPipe,
{
    assert(s.b.read_ends == 0);
}

fn main() {}

} // verus!
