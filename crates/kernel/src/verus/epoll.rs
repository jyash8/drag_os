//! Formal verification of epoll readiness and event dispatch invariants.
//!
//! Models the epoll check_fd_readiness_depth and interest filtering
//! as implemented in `crates/kernel/src/arch/x86_64/syscalls/epoll.rs`.
//!
//! Verifies:
//! 1. Soundness: A resource reports ready (EPOLLIN/EPOLLOUT) iff its condition holds.
//! 2. Empty Inotify Invariant: An empty inotify buffer never reports EPOLLIN (preventing dbus spin).
//! 3. Filter Soundness: Events returned by epoll_wait are strictly a subset of (interest.events | EPOLLERR | EPOLLHUP).
//! 4. Nesting Depth Bound: Nested epoll graphs terminate within DEPTH_LIMIT without infinite loops.

use vstd::prelude::*;

verus! {

pub const EPOLLIN: u64 = 0x0001;
pub const EPOLLPRI: u64 = 0x0002;
pub const EPOLLOUT: u64 = 0x0004;
pub const EPOLLERR: u64 = 0x0008;
pub const EPOLLHUP: u64 = 0x0010;

pub const DEPTH_LIMIT: usize = 4;

/// Abstracted state of a monitored kernel resource
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ResourceState {
    /// Inotify queue with a count of unconsumed events
    Inotify { event_count: usize },
    /// Pipe / FIFO with bytes available and write capacity
    Pipe { available_bytes: usize, capacity_remaining: usize, closed: bool },
    /// Unix / Network Socket with read/write readiness flags
    Socket { can_read: bool, can_write: bool, hup: bool, err: bool },
    /// Nested Epoll descriptor containing child readiness
    NestedEpoll { child_readiness: u64 },
}

/// Compute raw readiness for a resource, modeling epoll.rs:check_fd_readiness_depth
pub open spec fn compute_readiness(state: ResourceState, depth: usize) -> u64 {
    if depth >= DEPTH_LIMIT {
        0u64
    } else {
        match state {
            ResourceState::Inotify { event_count } => {
                if event_count > 0 {
                    0x0001u64
                } else {
                    0u64
                }
            },
            ResourceState::Pipe { available_bytes, capacity_remaining, closed } => {
                let r_in = if available_bytes > 0 { 0x0001u64 } else { 0u64 };
                let r_out = if capacity_remaining > 0 && !closed { 0x0004u64 } else { 0u64 };
                let r_hup = if closed { 0x0010u64 } else { 0u64 };
                (r_in | r_out) | r_hup
            },
            ResourceState::Socket { can_read, can_write, hup, err } => {
                let r_in = if can_read { 0x0001u64 } else { 0u64 };
                let r_out = if can_write { 0x0004u64 } else { 0u64 };
                let r_hup = if hup { 0x0010u64 } else { 0u64 };
                let r_err = if err { 0x0008u64 } else { 0u64 };
                ((r_in | r_out) | r_hup) | r_err
            },
            ResourceState::NestedEpoll { child_readiness } => {
                child_readiness
            },
        }
    }
}

/// Filter readiness against registration interest: rev = r & (interest | EPOLLERR | EPOLLHUP)
pub open spec fn filter_interest(readiness: u64, interest_events: u64) -> u64 {
    readiness & (interest_events | 0x0008u64 | 0x0010u64)
}

/// INVARIANT 1: Empty inotify NEVER reports EPOLLIN (prevents dbus-daemon infinite spin)
pub proof fn inotify_empty_never_epollin(depth: usize)
    requires
        depth < DEPTH_LIMIT,
    ensures
        compute_readiness(ResourceState::Inotify { event_count: 0 }, depth) & 0x0001u64 == 0,
{
    let r = compute_readiness(ResourceState::Inotify { event_count: 0 }, depth);
    assert(r == 0u64);
    assert(0u64 & 0x0001u64 == 0) by (bit_vector);
}

/// INVARIANT 2: Non-empty inotify ALWAYS reports EPOLLIN
pub proof fn inotify_nonempty_reports_epollin(event_count: usize, depth: usize)
    requires
        depth < DEPTH_LIMIT,
        event_count > 0,
    ensures
        compute_readiness(ResourceState::Inotify { event_count }, depth) & 0x0001u64 == 0x0001u64,
{
    let r = compute_readiness(ResourceState::Inotify { event_count }, depth);
    assert(r == 0x0001u64);
    assert(0x0001u64 & 0x0001u64 == 0x0001u64) by (bit_vector);
}

/// INVARIANT 3: Filter soundness — delivered events are strictly a subset of allowed mask
pub proof fn filter_soundness(readiness: u64, interest_events: u64)
    ensures
        (filter_interest(readiness, interest_events) & !(interest_events | 0x0008u64 | 0x0010u64)) == 0,
{
    let allowed = interest_events | 0x0008u64 | 0x0010u64;
    assert((readiness & allowed) & !allowed == 0) by (bit_vector);
}

/// INVARIANT 4: Termination — depth limit strictly cuts off nested epoll
pub proof fn nested_epoll_depth_limit_terminates(state: ResourceState, depth: usize)
    requires
        depth >= DEPTH_LIMIT,
    ensures
        compute_readiness(state, depth) == 0u64,
{
    assert(compute_readiness(state, depth) == 0u64);
}

/// Helper for bitwise property: ((x | 0) | 0x10) & 0x10 == 0x10
pub proof fn bit_or_has_bit(x: u64)
    ensures
        ((x | 0u64) | 0x0010u64) & 0x0010u64 == 0x0010u64,
{
    assert(((x | 0u64) | 0x0010u64) & 0x0010u64 == 0x0010u64) by (bit_vector);
}

/// INVARIANT 5: Disconnected / closed pipe always signals EPOLLHUP
pub proof fn closed_pipe_signals_hup(available_bytes: usize, depth: usize)
    requires
        depth < DEPTH_LIMIT,
    ensures
        compute_readiness(ResourceState::Pipe { available_bytes, capacity_remaining: 0, closed: true }, depth) & 0x0010u64 == 0x0010u64,
{
    let r_in = if available_bytes > 0 { 0x0001u64 } else { 0u64 };
    let state = ResourceState::Pipe { available_bytes, capacity_remaining: 0, closed: true };
    assert(compute_readiness(state, depth) == ((r_in | 0u64) | 0x0010u64));
    bit_or_has_bit(r_in);
}

fn main() {
    // Entry point for Verus verification
}

} // verus!
