//! Formal verification of epoll readiness and event dispatch invariants.
//!
//! Models `check_fd_readiness_depth` and the `epoll_wait` interest filter
//! in `crates/kernel/src/arch/x86_64/syscalls/epoll.rs` (readiness probe
//! :479-630, wait scan :826-900 at the time of writing).
//!
//! Modelled kernel behaviour:
//! - Inotify arm (:618-625): `EPOLLIN` iff the event queue is non-empty.
//!   No depth check — a direct inotify fd reports readiness at any depth.
//! - Pipe arm (:523-542): end-dependent token counting. Read end:
//!   `EPOLLIN` if the buffer is non-empty, plus `EPOLLHUP|EPOLLIN` iff
//!   `Arc::strong_count(write_token) == 1` (all write ends gone). Write
//!   end: `EPOLLERR|EPOLLHUP` iff `strong_count(read_token) == 1`, plus
//!   `EPOLLOUT` iff `buffer.len() < capacity`. There is no uniform
//!   "closed => HUP" boolean.
//! - Nested epoll arm (:595-617), modelled as one step in
//!   `nested_epoll_readiness`: `depth >= 4` returns 0 **only in this arm**
//!   (:600-602); `try_lock` failure returns 0 (:603-616); otherwise each
//!   member is probed recursively at `depth + 1` (:607) and filtered by
//!   that member's interest mask (:608). The caller supplies the member
//!   readiness already computed at `depth + 1`.
//! - Wait-scan filter (:837): delivered events are
//!   `ready & (interest | EPOLLERR | EPOLLHUP | EPOLLRDHUP)` — note this
//!   includes EPOLLRDHUP, unlike the nested-arm filter at :608.
//!
//! NOT modelled / scope limits (audit I3):
//! - Socket readiness is NOT modelled: `UnixSocket` goes through
//!   `sock_readiness` (`net.rs:1960-2007`, called at epoll.rs:554-556),
//!   `InetSocket` through `inet_readiness` (`net.rs:563+`), `UdpSocket`
//!   through `udp_readiness` (epoll.rs:560-566). The former `Socket`
//!   variant of this model (invented can_read/can_write/hup/err flags)
//!   is deleted.
//! - All other readiness arms are unmodelled: fd 0/1/2 console shortcuts
//!   (:499-513), missing fd (:516-519), eventfd/timerfd (:543-553), DRM
//!   (:567-573), input devices (:574-580), ptys (:581-594), and the
//!   default arm `EPOLLIN|EPOLLOUT` (:626). `check_poll_fd` (:1015-1032)
//!   is a separate path and also unmodelled.
//! - The multi-member nested scan (OR over members, break on first
//!   non-zero at :606-612), the outer wait-scan interest re-filter
//!   (:837, applied again to nested results), edge-triggered
//!   `last_reported_events` logic (:840-877), interest snapshot/locking,
//!   and `epoll_wait` parking/timeout/EINTR (:905-939) are unmodelled.
//! - `compute_readiness` takes no depth: the kernel threads `depth`
//!   through every arm but only the nested arm consumes it, so a direct
//!   fd at depth >= 4 still reports readiness in the kernel — the former
//!   model returned 0 for *any* resource at depth >= `DEPTH_LIMIT`.
//!   `DEPTH_LIMIT = 4` matches the kernel literal `depth >= 4` at
//!   epoll.rs:600 (not pinned by `scripts/verify-verus-pins.sh`; the
//!   value is kept in sync by hand).

use vstd::prelude::*;

verus! {

pub const EPOLLIN: u64 = 0x0001;
pub const EPOLLOUT: u64 = 0x0004;
pub const EPOLLERR: u64 = 0x0008;
pub const EPOLLHUP: u64 = 0x0010;
pub const EPOLLRDHUP: u64 = 0x2000;

pub const DEPTH_LIMIT: usize = 4;

/// Abstracted state of a kernel resource whose readiness arm is modelled
/// in `compute_readiness`. Socket and nested-epoll resources are handled
/// elsewhere / not modelled — see the module header.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ResourceState {
    /// Inotify queue with a count of unconsumed events (epoll.rs:618-625).
    Inotify { event_count: usize },
    /// Pipe / FIFO (epoll.rs:523-542): `is_read_end` selects the arm;
    /// `write_token_count` / `read_token_count` stand for
    /// `Arc::strong_count(&pb.write_token)` / `(&pb.read_token)`.
    Pipe { is_read_end: bool, buffered_bytes: usize, capacity_bytes: usize, write_token_count: usize, read_token_count: usize },
}

/// Compute raw readiness for a modelled resource, mirroring the Inotify
/// and Pipe arms of `check_fd_readiness_depth` (epoll.rs:523-542,
/// :618-625). Depth is not a parameter: only the nested-epoll arm
/// consults it (see `nested_epoll_readiness`).
pub open spec fn compute_readiness(state: ResourceState) -> u64 {
    match state {
        ResourceState::Inotify { event_count } => {
            if event_count > 0 {
                EPOLLIN
            } else {
                0u64
            }
        },
        ResourceState::Pipe { is_read_end, buffered_bytes, capacity_bytes, write_token_count, read_token_count } => {
            if is_read_end {
                let r_in = if buffered_bytes > 0 { EPOLLIN } else { 0u64 };
                let r_hup = if write_token_count == 1 { EPOLLHUP | EPOLLIN } else { 0u64 };
                r_in | r_hup
            } else {
                let r_err_hup = if read_token_count == 1 { EPOLLERR | EPOLLHUP } else { 0u64 };
                let r_out = if buffered_bytes < capacity_bytes { EPOLLOUT } else { 0u64 };
                r_err_hup | r_out
            }
        },
    }
}

/// Wait-scan filter (epoll.rs:837):
/// `effective_ready = ready & (interest | EPOLLERR | EPOLLHUP | EPOLLRDHUP)`.
pub open spec fn filter_interest(readiness: u64, interest_events: u64) -> u64 {
    readiness & (interest_events | EPOLLERR | EPOLLHUP | EPOLLRDHUP)
}

/// One nested-epoll step (epoll.rs:595-617): at `depth >= DEPTH_LIMIT`
/// the result is 0 regardless of the child; a failed `try_lock`
/// (`lock_ok == false`) also yields 0; otherwise the member readiness —
/// already computed by the kernel at `depth + 1` (:607) — is filtered by
/// the member's interest mask (:608, without EPOLLRDHUP). The kernel's
/// multi-member OR/short-circuit scan (:606-612) is outside this
/// single-step model.
pub open spec fn nested_epoll_readiness(child_readiness: u64, interest_events: u64, lock_ok: bool, depth: usize) -> u64 {
    if depth >= DEPTH_LIMIT {
        0u64
    } else if !lock_ok {
        0u64
    } else {
        child_readiness & (interest_events | EPOLLERR | EPOLLHUP)
    }
}

/// INVARIANT 1: Empty inotify NEVER reports EPOLLIN (prevents dbus-daemon infinite spin)
pub proof fn inotify_empty_never_epollin()
    ensures
        compute_readiness(ResourceState::Inotify { event_count: 0 }) & EPOLLIN == 0,
{
    assert(compute_readiness(ResourceState::Inotify { event_count: 0 }) == 0u64);
    assert(0u64 & EPOLLIN == 0) by (bit_vector);
}

/// INVARIANT 2: Non-empty inotify ALWAYS reports EPOLLIN
pub proof fn inotify_nonempty_reports_epollin(event_count: usize)
    requires
        event_count > 0,
    ensures
        compute_readiness(ResourceState::Inotify { event_count }) & EPOLLIN == EPOLLIN,
{
    assert(compute_readiness(ResourceState::Inotify { event_count }) == EPOLLIN);
    assert(EPOLLIN & EPOLLIN == EPOLLIN) by (bit_vector);
}

/// INVARIANT 3: Filter soundness — delivered events are strictly a subset of allowed mask
pub proof fn filter_soundness(readiness: u64, interest_events: u64)
    ensures
        (filter_interest(readiness, interest_events) & !(interest_events | EPOLLERR | EPOLLHUP | EPOLLRDHUP)) == 0,
{
    let allowed = interest_events | EPOLLERR | EPOLLHUP | EPOLLRDHUP;
    assert((readiness & allowed) & !allowed == 0) by (bit_vector);
}

/// INVARIANT 4a: Termination — the depth limit cuts off nested epoll only
pub proof fn nested_epoll_depth_limit_terminates(child_readiness: u64, interest_events: u64, lock_ok: bool, depth: usize)
    requires
        depth >= DEPTH_LIMIT,
    ensures
        nested_epoll_readiness(child_readiness, interest_events, lock_ok, depth) == 0u64,
{
    assert(nested_epoll_readiness(child_readiness, interest_events, lock_ok, depth) == 0u64);
}

/// INVARIANT 4b: A contended nested-epoll lock reports not-ready
/// (`try_lock` failure, epoll.rs:615), at any depth below the limit.
pub proof fn nested_epoll_unlocked_is_zero(child_readiness: u64, interest_events: u64, depth: usize)
    requires
        depth < DEPTH_LIMIT,
    ensures
        nested_epoll_readiness(child_readiness, interest_events, false, depth) == 0u64,
{
    assert(nested_epoll_readiness(child_readiness, interest_events, false, depth) == 0u64);
}

/// INVARIANT 4c: Nested results are filtered by member interest
/// (epoll.rs:608) — subset of `interest | EPOLLERR | EPOLLHUP`
/// (no EPOLLRDHUP in the nested-arm mask).
pub proof fn nested_epoll_filter_subset(child_readiness: u64, interest_events: u64, depth: usize)
    requires
        depth < DEPTH_LIMIT,
    ensures
        (nested_epoll_readiness(child_readiness, interest_events, true, depth)
            & !(interest_events | EPOLLERR | EPOLLHUP)) == 0,
{
    assert(nested_epoll_readiness(child_readiness, interest_events, true, depth)
        == child_readiness & (interest_events | EPOLLERR | EPOLLHUP));
    assert(((child_readiness & (interest_events | EPOLLERR | EPOLLHUP))
        & !(interest_events | EPOLLERR | EPOLLHUP)) == 0) by (bit_vector);
}

/// INVARIANT 5a: Read-end pipe with all write ends gone
/// (`strong_count(write_token) == 1`) reports `EPOLLHUP|EPOLLIN`
/// (epoll.rs:530-532) — including when the buffer is empty.
pub proof fn pipe_read_end_writers_gone_hup_in(buffered_bytes: usize, capacity_bytes: usize, read_token_count: usize)
    ensures
        compute_readiness(ResourceState::Pipe {
            is_read_end: true, buffered_bytes, capacity_bytes,
            write_token_count: 1, read_token_count }) & (EPOLLHUP | EPOLLIN) == EPOLLHUP | EPOLLIN,
{
    let r_in = if buffered_bytes > 0 { EPOLLIN } else { 0u64 };
    assert(compute_readiness(ResourceState::Pipe {
        is_read_end: true, buffered_bytes, capacity_bytes,
        write_token_count: 1, read_token_count }) == (r_in | (EPOLLHUP | EPOLLIN)));
    assert(((r_in | (EPOLLHUP | EPOLLIN)) & (EPOLLHUP | EPOLLIN)) == EPOLLHUP | EPOLLIN) by (bit_vector);
}

/// INVARIANT 5b: Write-end pipe with all read ends gone
/// (`strong_count(read_token) == 1`) reports `EPOLLERR|EPOLLHUP`
/// (epoll.rs:534-536).
pub proof fn pipe_write_end_readers_gone_err_hup(buffered_bytes: usize, capacity_bytes: usize, write_token_count: usize)
    ensures
        compute_readiness(ResourceState::Pipe {
            is_read_end: false, buffered_bytes, capacity_bytes,
            write_token_count, read_token_count: 1 }) & (EPOLLERR | EPOLLHUP) == EPOLLERR | EPOLLHUP,
{
    let r_out = if buffered_bytes < capacity_bytes { EPOLLOUT } else { 0u64 };
    assert(compute_readiness(ResourceState::Pipe {
        is_read_end: false, buffered_bytes, capacity_bytes,
        write_token_count, read_token_count: 1 }) == ((EPOLLERR | EPOLLHUP) | r_out));
    assert((((EPOLLERR | EPOLLHUP) | r_out) & (EPOLLERR | EPOLLHUP)) == EPOLLERR | EPOLLHUP) by (bit_vector);
}

/// INVARIANT 5c: Read-end pipe with writers still present and an empty
/// buffer reports nothing — there is no uniform closed=>HUP rule
/// (contrast the deleted `closed_pipe_signals_hup`).
pub proof fn pipe_read_end_writers_present_empty_zero(capacity_bytes: usize, write_token_count: usize, read_token_count: usize)
    requires
        write_token_count != 1,
    ensures
        compute_readiness(ResourceState::Pipe {
            is_read_end: true, buffered_bytes: 0, capacity_bytes,
            write_token_count, read_token_count }) == 0u64,
{
    assert(compute_readiness(ResourceState::Pipe {
        is_read_end: true, buffered_bytes: 0, capacity_bytes,
        write_token_count, read_token_count }) == 0u64) by (compute);
}

/// INVARIANT 5d: Write-end pipe with room in the buffer reports
/// `EPOLLOUT` (epoll.rs:537-539) — and with readers still present
/// (`read_token_count != 1`) not `EPOLLERR|EPOLLHUP`.
pub proof fn pipe_write_end_room_reports_out(buffered_bytes: usize, capacity_bytes: usize, write_token_count: usize, read_token_count: usize)
    requires
        buffered_bytes < capacity_bytes,
        read_token_count != 1,
    ensures
        compute_readiness(ResourceState::Pipe {
            is_read_end: false, buffered_bytes, capacity_bytes,
            write_token_count, read_token_count }) & EPOLLOUT == EPOLLOUT,
{
    assert(compute_readiness(ResourceState::Pipe {
        is_read_end: false, buffered_bytes, capacity_bytes,
        write_token_count, read_token_count }) == (0u64 | EPOLLOUT));
    assert(((0u64 | EPOLLOUT) & EPOLLOUT) == EPOLLOUT) by (bit_vector);
}

fn main() {
    // Entry point for Verus verification
}

} // verus!
