//! Formal verification of AF_UNIX peer-credential invariants.
//!
//! Scope (honest, post-audit C3/I4): this module is an *unlinked* miniature
//! model (audit finding C1) of the construction sites in
//! `crates/kernel/src/arch/x86_64/syscalls/net.rs`. It does not import or
//! check kernel code; the verifier proves the model functions below meet
//! the stated relations, and the relations themselves were matched to the
//! kernel by inspection at the cited sites:
//!
//! - `sys_bind` (AF_UNIX): only from `Unbound`; installs
//!   `Listening{backlog: 16, pending: empty}` and captures the binder's
//!   cred into `own_cred`.
//! - `sys_listen`: clamps the requested backlog to `1..=128`.
//! - `sys_connect` (AF_UNIX): rejects when `pending.len() >= backlog`;
//!   otherwise enqueues the *client's* cred in the listener's pending
//!   queue, and installs the *listener's* `own_cred` (falling back to
//!   `(0,0,0)` if absent) as the connecting client's `peer_cred` when it
//!   becomes `Connected`. The client-end peer is the server; using the
//!   client's own cred here was the C3 kernel bug.
//! - `sys_accept4` (AF_UNIX): pops the pending-queue head cred and
//!   installs it as the accepted socket's `peer_cred`; the accepted
//!   socket's `own_cred` copies the listener's.
//! - `sys_socketpair`: both ends get `peer_cred = own_cred = creator`.
//!
//! Payload abstraction: the pending queue is modelled as
//! `(len, head_cred, head_valid)`. Enqueue-to-empty sets the head,
//! enqueue-to-nonempty preserves it, and accept installs the head cred.
//! Ordering of entries behind the head is *not* modelled. Buffer
//! accounting and SCM_RIGHTS are *not* modelled (their previous lemmas
//! required their conclusions; deleted rather than restated). The cred
//! `pid` is an opaque field: the kernel stores the global pid with no
//! pid-namespace translation on this path, and none is modelled here.
//! "Connected is terminal" is not a lemma: it holds only by enumeration
//! of the kind-writing sites above (nothing assigns `Unbound` or
//! `Listening` except bind-from-`Unbound`), not by any runtime guard.

use vstd::prelude::*;

verus! {

/// Peer credentials `(pid, uid, gid)`, as in `SockInner.peer_cred`.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Cred {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

pub open spec fn zero_cred() -> Cred {
    Cred { pid: 0, uid: 0, gid: 0 }
}

/// `SockKind`, with the payloads the peer-cred mechanism needs: the
/// listener's backlog and pending-queue shape.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum SockKind {
    Unbound,
    Listening {
        backlog: int,
        pending_len: int,
        pending_head: Cred,
        pending_head_valid: bool,
    },
    Connected,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub struct SockState {
    pub kind: SockKind,
    pub peer_some: bool,
    pub peer: Cred,
    pub own_some: bool,
    pub own: Cred,
}

pub open spec fn is_listening(k: SockKind) -> bool {
    matches!(k, SockKind::Listening { .. })
}

pub open spec fn is_connected(k: SockKind) -> bool {
    matches!(k, SockKind::Connected)
}

pub open spec fn backlog_of(k: SockKind) -> int {
    match k {
        SockKind::Listening { backlog, .. } => backlog,
        _ => 0,
    }
}

pub open spec fn pending_len_of(k: SockKind) -> int {
    match k {
        SockKind::Listening { pending_len, .. } => pending_len,
        _ => 0,
    }
}

pub open spec fn pending_head_of(k: SockKind) -> Cred {
    match k {
        SockKind::Listening { pending_head, .. } => pending_head,
        _ => zero_cred(),
    }
}

pub open spec fn pending_head_valid_of(k: SockKind) -> bool {
    match k {
        SockKind::Listening { pending_head_valid, .. } => pending_head_valid,
        _ => false,
    }
}

// -----------------------------------------------------------------------------
// sys_bind / sys_listen
// -----------------------------------------------------------------------------

/// `sys_bind` AF_UNIX arm: `Unbound -> Listening{backlog: 16}` with the
/// binder's cred captured as `own_cred`.
pub open spec fn bind_transition(s: SockState, binder: Cred) -> SockState {
    SockState {
        kind: SockKind::Listening {
            backlog: 16,
            pending_len: 0,
            pending_head: zero_cred(),
            pending_head_valid: false,
        },
        peer_some: s.peer_some,
        peer: s.peer,
        own_some: true,
        own: binder,
    }
}

pub proof fn bind_installs_binder_own_cred(s: SockState, binder: Cred)
    requires
        s.kind == SockKind::Unbound,
    ensures
        bind_transition(s, binder).own_some &&
        bind_transition(s, binder).own == binder &&
        is_listening(bind_transition(s, binder).kind) &&
        backlog_of(bind_transition(s, binder).kind) == 16 &&
        pending_len_of(bind_transition(s, binder).kind) == 0 &&
        !pending_head_valid_of(bind_transition(s, binder).kind) &&
        bind_transition(s, binder).peer_some == s.peer_some,
{
    assert(bind_transition(s, binder).own == binder);
}

/// `sys_listen` backlog clamp, `backlog.clamp(1, 128)` in the kernel.
pub open spec fn clamp_backlog(req: int) -> int {
    if req < 1 {
        1
    } else if req > 128 {
        128
    } else {
        req
    }
}

pub proof fn clamp_backlog_bounds(req: int)
    ensures
        1 <= clamp_backlog(req) && clamp_backlog(req) <= 128,
{
    if req < 1 {
        assert(clamp_backlog(req) == 1);
    } else if req > 128 {
        assert(clamp_backlog(req) == 128);
    } else {
        assert(clamp_backlog(req) == req);
    }
}

/// `sys_listen` on a unix listener: only the backlog changes.
pub open spec fn listen_transition(s: SockState, req: int) -> SockState {
    match s.kind {
        SockKind::Listening { pending_len, pending_head, pending_head_valid, .. } =>
            SockState {
                kind: SockKind::Listening {
                    backlog: clamp_backlog(req),
                    pending_len,
                    pending_head,
                    pending_head_valid,
                },
                peer_some: s.peer_some,
                peer: s.peer,
                own_some: s.own_some,
                own: s.own,
            },
        _ => s,
    }
}

pub proof fn listen_clamps_backlog(s: SockState, req: int)
    requires
        is_listening(s.kind),
    ensures
        1 <= backlog_of(listen_transition(s, req).kind) &&
        backlog_of(listen_transition(s, req).kind) <= 128 &&
        pending_len_of(listen_transition(s, req).kind) == pending_len_of(s.kind) &&
        pending_head_of(listen_transition(s, req).kind) == pending_head_of(s.kind),
{
    clamp_backlog_bounds(req);
    assert(backlog_of(listen_transition(s, req).kind) == clamp_backlog(req));
}

// -----------------------------------------------------------------------------
// sys_connect: pending enqueue (server direction) + client-end install
// -----------------------------------------------------------------------------

/// Listener side of `sys_connect`: enqueue the client's cred. The kernel
/// rejects the connect outright when `pending.len() >= backlog`, which is
/// the precondition of the enqueue lemmas below.
pub open spec fn enqueue_transition(listener: SockState, client_cred: Cred) -> SockState {
    match listener.kind {
        SockKind::Listening { backlog, pending_len, pending_head, pending_head_valid } =>
            SockState {
                kind: SockKind::Listening {
                    backlog,
                    pending_len: pending_len + 1,
                    pending_head: if pending_len == 0 { client_cred } else { pending_head },
                    pending_head_valid: if pending_len == 0 { true } else { pending_head_valid },
                },
                peer_some: listener.peer_some,
                peer: listener.peer,
                own_some: listener.own_some,
                own: listener.own,
            },
        _ => listener,
    }
}

pub proof fn enqueue_sets_head_when_empty(listener: SockState, client_cred: Cred)
    requires
        is_listening(listener.kind) && pending_len_of(listener.kind) == 0,
    ensures
        pending_head_of(enqueue_transition(listener, client_cred).kind) == client_cred &&
        pending_head_valid_of(enqueue_transition(listener, client_cred).kind) &&
        pending_len_of(enqueue_transition(listener, client_cred).kind) == 1,
{
    assert(pending_head_of(enqueue_transition(listener, client_cred).kind) == client_cred);
}

pub proof fn enqueue_preserves_head_when_nonempty(listener: SockState, client_cred: Cred)
    requires
        is_listening(listener.kind) && pending_len_of(listener.kind) > 0,
    ensures
        pending_head_of(enqueue_transition(listener, client_cred).kind) ==
            pending_head_of(listener.kind) &&
        pending_head_valid_of(enqueue_transition(listener, client_cred).kind) ==
            pending_head_valid_of(listener.kind) &&
        pending_len_of(enqueue_transition(listener, client_cred).kind) ==
            pending_len_of(listener.kind) + 1,
{
    assert(
        pending_head_of(enqueue_transition(listener, client_cred).kind) ==
            pending_head_of(listener.kind)
    );
}

pub proof fn enqueue_respects_backlog(listener: SockState, client_cred: Cred)
    requires
        is_listening(listener.kind) &&
        pending_len_of(listener.kind) < backlog_of(listener.kind),
    ensures
        pending_len_of(enqueue_transition(listener, client_cred).kind) <=
            backlog_of(enqueue_transition(listener, client_cred).kind) &&
        backlog_of(enqueue_transition(listener, client_cred).kind) == backlog_of(listener.kind),
{
    assert(
        backlog_of(enqueue_transition(listener, client_cred).kind) == backlog_of(listener.kind)
    );
    assert(
        pending_len_of(enqueue_transition(listener, client_cred).kind) ==
            pending_len_of(listener.kind) + 1
    );
}

/// Client side of `sys_connect`: the connecting socket becomes
/// `Connected` with the *listener's* cred as its peer (the kernel applies
/// no precondition on the client socket's prior kind — it overwrites it).
pub open spec fn connect_client_transition(client: SockState, listener: SockState) -> SockState {
    SockState {
        kind: SockKind::Connected,
        peer_some: true,
        peer: if listener.own_some { listener.own } else { zero_cred() },
        own_some: client.own_some,
        own: client.own,
    }
}

pub proof fn connect_client_peer_is_listener_own(client: SockState, listener: SockState)
    requires
        listener.own_some,
    ensures
        connect_client_transition(client, listener).peer == listener.own &&
        connect_client_transition(client, listener).peer_some &&
        is_connected(connect_client_transition(client, listener).kind),
{
    assert(connect_client_transition(client, listener).peer == listener.own);
}

pub proof fn connect_client_peer_zero_when_listener_cred_absent(
    client: SockState,
    listener: SockState,
)
    requires
        !listener.own_some,
    ensures
        connect_client_transition(client, listener).peer == zero_cred() &&
        connect_client_transition(client, listener).peer_some &&
        is_connected(connect_client_transition(client, listener).kind),
{
    assert(connect_client_transition(client, listener).peer == zero_cred());
}

// -----------------------------------------------------------------------------
// sys_accept4 / sys_socketpair
// -----------------------------------------------------------------------------

/// Listener side of `sys_accept4`: pop the pending head, returning the
/// cred the accepted socket is built with.
pub open spec fn accept_transition(listener: SockState) -> (SockState, Cred) {
    match listener.kind {
        SockKind::Listening { backlog, pending_len, pending_head, .. } => (
            SockState {
                kind: SockKind::Listening {
                    backlog,
                    pending_len: if pending_len > 0 { pending_len - 1 } else { 0 },
                    pending_head,
                    pending_head_valid: false,
                },
                peer_some: listener.peer_some,
                peer: listener.peer,
                own_some: listener.own_some,
                own: listener.own,
            },
            pending_head,
        ),
        _ => (listener, zero_cred()),
    }
}

pub open spec fn accepted_cred(listener: SockState) -> Cred {
    accept_transition(listener).1
}

pub open spec fn after_accept(listener: SockState) -> SockState {
    accept_transition(listener).0
}

/// The accepted socket constructed by `sys_accept4` from the popped cred:
/// `Connected`, peer = that cred, own = the listener's own cred.
pub open spec fn accepted_socket(listener: SockState) -> SockState {
    SockState {
        kind: SockKind::Connected,
        peer_some: true,
        peer: accepted_cred(listener),
        own_some: listener.own_some,
        own: listener.own,
    }
}

pub proof fn accept_installs_pending_head_cred(listener: SockState)
    requires
        is_listening(listener.kind) &&
        pending_head_valid_of(listener.kind) &&
        pending_len_of(listener.kind) > 0,
    ensures
        accepted_socket(listener).peer == pending_head_of(listener.kind) &&
        accepted_socket(listener).peer_some &&
        is_connected(accepted_socket(listener).kind),
{
    assert(accepted_socket(listener).peer == pending_head_of(listener.kind));
}

pub proof fn accept_from_singleton_pending_empties_queue(listener: SockState)
    requires
        is_listening(listener.kind) && pending_len_of(listener.kind) == 1,
    ensures
        pending_len_of(after_accept(listener).kind) == 0,
{
    assert(pending_len_of(after_accept(listener).kind) == 0);
}

/// One end of an AF_UNIX `sys_socketpair`: peer and own are both the
/// creator (both ends belong to the creator).
pub open spec fn socketpair_end(creator: Cred) -> SockState {
    SockState {
        kind: SockKind::Connected,
        peer_some: true,
        peer: creator,
        own_some: true,
        own: creator,
    }
}

pub proof fn socketpair_peer_and_own_are_creator(creator: Cred)
    ensures
        socketpair_end(creator).peer == creator &&
        socketpair_end(creator).peer_some &&
        socketpair_end(creator).own == creator &&
        is_connected(socketpair_end(creator).kind),
{
    assert(socketpair_end(creator).peer == creator);
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!
