//! Minimal AF_UNIX SOCK_STREAM + AF_INET via smoltcp.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use crate::sync::spinlock::SpinLock;
use crate::fs::vfs::{OpenFile, VNode};
use crate::tasks::{block_current_thread, PendingBlock};
use shared::memory::address::PAGE_SIZE;

use super::{
    EAGAIN, EALREADY, EBADF, EADDRINUSE, ECONNREFUSED, EDESTADDRREQ, EFAULT,
    EINPROGRESS, EINVAL, ENOENT, ENOTSOCK, EOPNOTSUPP, EPROTONOSUPPORT,
};
use super::epoll::{EPOLLRDHUP, EPOLLHUP, EPOLLIN, EPOLLOUT, EPOLLERR};

const MSG_NOSIGNAL: i32 = 0x4000;

const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;
const AF_INET6: u64 = 10;
const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_RAW: u64 = 3;
const SOCK_SEQPACKET: u64 = 5;
const SOCK_NONBLOCK: u64 = 0o4000;
const SOCK_CLOEXEC: u64 = 0o2000000;

pub const SOL_SOCKET: u32 = 1;
pub const SCM_RIGHTS: u32 = 1;
const SCM_CREDENTIALS: u32 = 2;
const MSG_DONTWAIT: i32 = 0x40;
const MSG_PEEK: i32 = 0x2;
const MSG_TRUNC: i32 = 0x20;
const MSG_CTRUNC: i32 = 0x8;
/// Set FD_CLOEXEC atomically on fds received over SCM_RIGHTS (Linux
/// `recvmsg(2)`); without it the received fds have FD_CLOEXEC cleared.
const MSG_CMSG_CLOEXEC: i32 = 0x40000000;

/// Linux errno for "unknown option at a level this socket handles". Kept
/// local because the shared errno table in `syscalls/mod.rs` does not
/// export ENOPROTOOPT.
const ENOPROTOOPT: u64 = (-92i64) as u64;

/// Fixed ring-buffer capacity per direction (64 KiB).
const RING_BUF_SIZE: usize = 65536;

/// Byte cap per direction; wayland messages are small.
const SOCK_BUF_LIMIT: usize = RING_BUF_SIZE;

/// One message boundary in the ring buffer, plus optional SCM_RIGHTS fds
/// and the sender's credentials (pid, uid, gid) for SO_PASSCRED.
pub struct RingMsg {
    pub len: usize,
    pub fds: Vec<Arc<SpinLock<OpenFile>>>,
    pub cred: (u32, u32, u32),
}

/// Credentials of the sending process for SCM_CREDENTIALS delivery
/// (Linux `struct ucred`): (pid, uid, gid).
fn current_ucred() -> (u32, u32, u32) {
    let pid = crate::tasks::get_current_pid() as u32;
    let (uid, gid) = crate::tasks::current_thread()
        .map(|t| {
            let proc_tmp = t.lock().process.clone();
            let p = proc_tmp.lock();
            (p.uid, p.gid)
        })
        .unwrap_or((0, 0));
    (pid, uid, gid)
}

/// Fixed-capacity 64 KiB ring buffer for one direction of a Unix stream.
pub struct SockBuf {
    pub buf: Box<[u8; RING_BUF_SIZE]>,
    pub head: usize,
    pub tail: usize,
    pub count: usize,
    pub msgs: VecDeque<RingMsg>,
    /// EPOLLET producer generations for this ring direction (plain
    /// u64s under this lock): in_gen bumps when the writer enqueues
    /// into this ring (the reader's edge), out_gen when the reader
    /// drains it (the writer's space-freed edge).
    pub in_gen: u64,
    pub out_gen: u64,
    /// TEMP-DIAG (mojo stream integrity): cumulative byte offset and rolling
    /// FNV-1a hash of the byte stream written into / read out of this ring.
    pub wr_off: u64,
    pub rd_off: u64,
    pub wr_hash: u64,
    pub rd_hash: u64,
}

fn fnv1a64(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;

fn mo_diag_pid() -> bool {
    let p = crate::tasks::get_current_pid();
    p == 4 || p >= 11
}

pub struct UnixStream {
    /// bufs[0]: written by end 0, read by end 1. bufs[1]: reverse.
    pub bufs: [SpinLock<SockBuf>; 2],
    pub buffered: [core::sync::atomic::AtomicUsize; 2],
    /// 1 while the owning end lives, 0 once its last SockInner dropped.
    pub opened: [core::sync::atomic::AtomicUsize; 2],
    /// Per-end shutdown state: bit 0 = read shut down (SHUT_RD), bit 1 = write shut down (SHUT_WR).
    pub shutdown: [core::sync::atomic::AtomicUsize; 2],
}

impl UnixStream {
    fn new() -> Self {
        use core::sync::atomic::AtomicUsize;
        Self {
            bufs: [
                SpinLock::new(SockBuf {
                    buf: Box::new([0u8; RING_BUF_SIZE]),
                    head: 0,
                    tail: 0,
                    count: 0,
                    msgs: VecDeque::new(),
                    in_gen: 0,
                    out_gen: 0,
                    wr_off: 0,
                    rd_off: 0,
                    wr_hash: FNV_OFFSET,
                    rd_hash: FNV_OFFSET,
                }),
                SpinLock::new(SockBuf {
                    buf: Box::new([0u8; RING_BUF_SIZE]),
                    head: 0,
                    tail: 0,
                    count: 0,
                    msgs: VecDeque::new(),
                    in_gen: 0,
                    out_gen: 0,
                    wr_off: 0,
                    rd_off: 0,
                    wr_hash: FNV_OFFSET,
                    rd_hash: FNV_OFFSET,
                }),
            ],
            buffered: [AtomicUsize::new(0), AtomicUsize::new(0)],
            opened: [AtomicUsize::new(1), AtomicUsize::new(1)],
            shutdown: [AtomicUsize::new(0), AtomicUsize::new(0)],
        }
    }

    fn peer_open(&self, my_end: usize) -> bool {
        self.opened[my_end ^ 1]
            .load(core::sync::atomic::Ordering::Acquire)
            > 0
    }

    /// Peer closed its write side (drop or SHUT_WR): our readers see EOF
    /// after draining queued data. Writes toward the peer are governed
    /// separately (EPIPE only on peer drop or peer SHUT_RD).
    fn peer_write_closed(&self, my_end: usize) -> bool {
        !self.peer_open(my_end)
            || self.shutdown[my_end ^ 1].load(core::sync::atomic::Ordering::Acquire) & 2 != 0
    }
}

pub enum SockKind {
    Unbound,
    Listening {
        addr: Vec<u8>,
        backlog: usize,
        pending: VecDeque<(Arc<UnixStream>, usize, (u32, u32, u32), Option<Vec<u8>>)>,
    },
    Connected(Arc<UnixStream>, usize),
}

pub struct SockInner {
    pub kind: SockKind,
    pub nonblock: bool,
    /// The type the fd was created with (`SOCK_* & 0xF`), reported by
    /// `SO_TYPE` (an ICMP ping socket created `SOCK_DGRAM` must not claim
    /// `SOCK_RAW`).
    pub sock_type: u16,
    pub is_netlink: bool,
    /// Netlink protocol (0 = NETLINK_ROUTE, 15 = NETLINK_KOBJECT_UEVENT).
    pub netlink_proto: u16,
    /// Netlink port id recorded at `bind` (0 = unbound; a bind request with
    /// nl_pid 0 autobinds to the caller's namespace-local pid, like Linux).
    pub nl_pid: u32,
    /// Netlink multicast group mask recorded at `bind` (bit `g-1` =
    /// RTNLGRP group `g`). Notifications are delivered to every NETLINK_ROUTE
    /// socket whose mask has the message's group bit set (see
    /// `netlink_notify`).
    pub nl_groups: u32,
    /// Network namespace the netlink socket was created in: group
    /// notifications are scoped to it. None = initial namespace / not a
    /// netlink socket.
    pub netns: Option<Arc<crate::fs::ns::NetNamespace>>,
    /// Replies queued for this netlink socket (route ACKs, dumps and group
    /// notifications). Kept per socket because unlike uevents these are
    /// addressed to one sender.
    pub netlink_rx: VecDeque<Vec<u8>>,
    /// Peer credentials (pid, uid, gid) for SO_PEERCRED.
    pub peer_cred: Option<(u32, u32, u32)>,
    /// This socket's own (binder/creator) credentials. Set at `sys_bind`
    /// for AF_UNIX listeners; a connecting client copies it into its
    /// `peer_cred` at connect time — the client end's peer is the server.
    pub own_cred: Option<(u32, u32, u32)>,
    /// Local address bound to this socket. Encoded as raw bytes:
    ///   - filesystem path: the path bytes (never starts with NUL)
    ///   - abstract name:   [0] + name bytes (always starts with NUL)
    ///   - unnamed:         None
    /// The leading NUL on abstract keys guarantees they can never collide with
    /// a filesystem path (a NUL-terminated path can never begin with NUL).
    pub local_addr: Option<Vec<u8>>,
    /// Peer address of a connected socket, same encoding as local_addr. None
    /// when the peer is unnamed or unknown.
    pub peer_addr: Option<Vec<u8>>,
    /// EPOLLET producer generation for listener/netlink arrivals
    /// (accept enqueue into `pending`, netlink reply queueing),
    /// bumped under this lock at those sites. Connected-stream
    /// edges live on the shared UnixStream rings instead.
    pub edge_gen: u64,
    /// SO_RCVTIMEO/SO_SNDTIMEO in microseconds (0 = infinite), the
    /// Ferrite Socket shape. Unix sockets honor them too (FF sets
    /// timeouts on IPC sockets via PR_SockOpt and relies on EAGAIN
    /// expiry instead of parking forever).
    pub rcvtimeo_us: u64,
    pub sndtimeo_us: u64,
    /// Generic per-socket options (SOL_SOCKET + IP_TOS/TTL). One copy per
    /// socket so `setsockopt`/`getsockopt` can round-trip them; the option
    /// handlers reach it through whichever inner the fd names.
    pub opts: SockOpts,
}

impl Drop for SockInner {
    fn drop(&mut self) {
        match &mut self.kind {
            SockKind::Connected(stream, my_end) => {
                let prev = stream.opened[*my_end]
                    .fetch_sub(1, core::sync::atomic::Ordering::Release);
                #[cfg(feature = "trace_syscalls")]
                crate::dprintln!(
                    "[uxdrop] st={:#x} end={} opened_prev={} pid={}",
                    Arc::as_ptr(stream) as usize,
                    *my_end,
                    prev,
                    crate::tasks::get_current_pid()
                );
                #[cfg(not(feature = "trace_syscalls"))]
                let _ = prev;
                // Drain our ring buffer so buffered counts stay honest.
                let mut q = stream.bufs[*my_end].lock();
                q.msgs.clear();
                q.head = 0;
                q.tail = 0;
                q.count = 0;
                stream.buffered[*my_end].store(0, core::sync::atomic::Ordering::Release);
            }
            SockKind::Listening { addr, .. } => {
                // The registry holds only a Weak (see LISTENERS), so this
                // Drop is the last-fd close of the listening socket and the
                // bound address must be released now (Linux: unix_release_sock
                // -> unix_remove_socket). Never remove a live entry: another
                // socket may have rebound the same name after we were
                // unlinked. A failed try_lock leaves a dead Weak that
                // listener_at prunes on the next lookup.
                if let Some(mut l) = LISTENERS.try_lock() {
                    let dead = l.get(addr).map_or(false, |w| w.upgrade().is_none());
                    if dead {
                        l.remove(addr);
                    }
                }
            }
            _ => {}
        }
        crate::tasks::wake_pipe_waiters();
    }
}

/// Bound AF_UNIX addresses, keyed by `sockaddr_unix_addr` bytes.
///
/// Holds **Weak** references: the fd table owns the socket, so closing the
/// last fd drops `SockInner`, whose Drop removes this entry and thereby
/// releases the address (Linux unix_release_sock). A strong Arc here would
/// keep every bound - even never-listened - socket and its name alive
/// forever, so `bind` on the same path could never succeed again and
/// `connect` would keep queueing to a socket nobody holds.
static LISTENERS: SpinLock<BTreeMap<Vec<u8>, Weak<SpinLock<SockInner>>>> =
    SpinLock::new(BTreeMap::new());

/// Live listener at `key`, pruning a dead Weak entry (a closed socket whose
/// Drop could not take the map lock) on the way.
fn listener_at(key: &[u8]) -> Option<Arc<SpinLock<SockInner>>> {
    let mut l = LISTENERS.lock();
    let live = l.get(key).and_then(|w| w.upgrade());
    if live.is_none() {
        l.remove(key);
    }
    live
}

/// Release a bound AF_UNIX address at the last close of its descriptor.
///
/// The LISTENERS entry alone is not enough to release the name: the dentry
/// cache keeps a `VNode::UnixSocket` (a strong Arc) for every socket path that
/// was ever looked up, so `SockInner`'s Drop may run long after the fd is
/// gone. Called from the fd-release paths (`release_open_file` and the exit
/// teardown) with no locks held.
///
/// Lock order: SockInner is locked and released first, then LISTENERS - the
/// same LISTENERS -> SockInner order bind uses is never inverted. Linux:
/// unix_release_sock -> unix_remove_socket on the last close.
/// TEMP-DIAG: identify a connected unix socket's shared stream and end.
pub fn unix_diag_tag(sock: &Arc<SpinLock<SockInner>>) -> Option<(usize, usize)> {
    let g = sock.try_lock()?;
    match &g.kind {
        SockKind::Connected(st, e) => Some((Arc::as_ptr(st) as usize, *e)),
        _ => None,
    }
}

pub fn unix_socket_closed(sock: &Arc<SpinLock<SockInner>>) {
    let addr = {
        let s = sock.lock();
        match &s.kind {
            SockKind::Listening { addr, .. } => addr.clone(),
            _ => return,
        }
    };
    let mut l = LISTENERS.lock();
    let ours = l
        .get(&addr)
        .and_then(|w| w.upgrade())
        .map_or(false, |s| Arc::ptr_eq(&s, sock));
    if ours {
        l.remove(&addr);
    }
}

/// Remove a listener by filesystem path. Filesystem-path keys are also tried
/// with/without a leading '/' (historic behavior). Abstract keys are never
/// passed here by existing callers; the Drop impl removes abstract keys
/// directly on the LISTENERS map.
pub fn remove_listener(path: &str) {
    let key = path.as_bytes();
    let mut l = LISTENERS.lock();
    l.remove(key);
    if !key.is_empty() && key[0] != 0 {
        let trimmed: Vec<u8> = key.iter().skip_while(|b| **b == b'/').copied().collect();
        if !trimmed.is_empty() && trimmed != key {
            l.remove(&trimmed);
        }
        if trimmed[0] != b'/' {
            let with_slash: Vec<u8> = alloc::vec![b'/'].into_iter().chain(trimmed).collect();
            l.remove(&with_slash);
        }
    }
}

/// Look up a listener by filesystem path. Same normalization rules as
/// `remove_listener`.
pub fn has_listener(path: &str) -> Option<Arc<SpinLock<SockInner>>> {
    let key = path.as_bytes();
    if let Some(sock) = listener_at(key) {
        return Some(sock);
    }
    if !key.is_empty() && key[0] != 0 {
        let trimmed: Vec<u8> = key.iter().skip_while(|b| **b == b'/').copied().collect();
        if !trimmed.is_empty() {
            if let Some(sock) = listener_at(&trimmed) {
                return Some(sock);
            }
            if trimmed[0] != b'/' {
                let with_slash: Vec<u8> = alloc::vec![b'/'].into_iter().chain(trimmed).collect();
                if let Some(sock) = listener_at(&with_slash) {
                    return Some(sock);
                }
            }
        }
    }
    None
}

fn get_sock(fd: i32) -> Option<Arc<SpinLock<SockInner>>> {
    // Keep process.lock() innermost (AGENTS.md §1): drop it before
    // taking the OpenFile lock.
    let open_file = {
        let thread = crate::tasks::current_thread()?;
        let proc_tmp = thread.lock().process.clone();
        let p = proc_tmp.lock();
        (*p.files.lock().fd_table.get(fd.max(0) as usize)?).clone()?
    };
    match &open_file.lock().vnode {
        VNode::UnixSocket(s) => Some(s.clone()),
        _ => None,
    }
}

fn get_sock_and_file(fd: i32) -> Option<(Arc<SpinLock<SockInner>>, Arc<SpinLock<OpenFile>>)> {
    // Keep process.lock() innermost (AGENTS.md §1): drop it before
    // taking the OpenFile lock. Holding it across open_file.lock()
    // inverted against check_fd_readiness_depth (OpenFile -> Process).
    let open_file = {
        let thread = crate::tasks::current_thread()?;
        let proc_tmp = thread.lock().process.clone();
        let p = proc_tmp.lock();
        (*p.files.lock().fd_table.get(fd.max(0) as usize)?).clone()?
    };
    let sock = match &open_file.lock().vnode {
        VNode::UnixSocket(s) => s.clone(),
        _ => return None,
    };
    Some((sock, open_file))
}

// ----- Inet -----

use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address, Ipv6Address};

/// TCP per-socket buffers (was 16 KiB/direction): 256 KiB arms RFC 1323
/// window scaling (smoltcp derives shift 3 from rx capacity:
/// log2(256 KiB) - 16) and removes the 16 KiB receive-window ceiling on
/// bulk transfers. Nagle stays at smoltcp's default ON (Linux default;
/// TCP_NODELAY opts out).
///
/// N4 - TCP timestamps (TSval/PAWS): NOT AVAILABLE in smoltcp 0.11.
/// `wire::tcp::TcpOption` is exactly {EndOfList, NoOperation, MaxSegmentSize,
/// WindowScale, SackPermitted, SackRange, Unknown} - there is no timestamp
/// option, no PAWS check and no user knob, so there is nothing to enable
/// here. (The `timestamp` field inside `socket::tcp` is RTT estimation
/// state, not the wire option.) PAWS protection is therefore absent; the
/// gap is closed only by upgrading smoltcp or adding the option upstream.
const TCP_BUF_LEN: usize = 256 * 1024;
/// UDP per-socket queues (was 8 packets / 16 KiB): 64 packets / 64 KiB
/// absorbs DNS answer bursts and QUIC-like datagram traffic. Max IPv4
/// packet is 65535 < 64 KiB, so every legal datagram still fits.
const UDP_PKT_COUNT: usize = 64;
const UDP_BUF_LEN: usize = 64 * 1024;

/// Pick the explicit source IPv6 address for `peer` in `netns`.
/// smoltcp 0.14's `get_source_address_ipv6` compares `x_multicast_scope()`
/// on unicast addresses and picks `::1` over `fec0::15` for global IPv6
/// destinations, sending `src=::1` onto the wire. Pin the matching address
/// explicitly so global/link-local/loopback traffic uses the right source.
fn ipv6_source_for(
    peer: Ipv6Address,
    netns: &crate::fs::ns::NetNamespace,
) -> Option<Ipv6Address> {
    if peer == Ipv6Address::LOCALHOST {
        return Some(Ipv6Address::LOCALHOST);
    }
    if !netns.is_root {
        return None;
    }
    let oct = peer.octets();
    // IPv4-mapped IPv6 (::ffff:a.b.c.d): return the matching v4-mapped source
    // so getsockname() satisfies glibc getaddrinfo.c's
    // `assert(IN6_IS_ADDR_V4MAPPED(sin6->sin6_addr.s6_addr32))` (Firefox 159).
    if oct[..10] == [0; 10] && oct[10] == 0xff && oct[11] == 0xff {
        let (a, b, c, d) = if oct[12] == 127 {
            (127, 0, 0, 1)
        } else {
            (10, 0, 2, 15)
        };
        return Some(Ipv6Address::from_octets([
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d,
        ]));
    }
    if oct[0] == 0xfe && (oct[1] & 0xc0) == 0x80 {
        Some(Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x15))
    } else {
        Some(Ipv6Address::new(0xfec0, 0, 0, 0, 0, 0, 0, 0x15))
    }
}

/// Local listen endpoint for an implicit UDP bind toward `peer`: pin
/// the loopback source for loopback destinations. smoltcp 0.11 v4
/// source selection is first-address-wins and dst-blind, so an
/// unspecified bind would pick eth0's 10.0.2.15 and send the peer's
/// loopback replies to the wire; IPv6 pins via `ipv6_source_for`.
fn implicit_bind_endpoint(
    peer: IpAddress,
    port: u16,
    netns: &crate::fs::ns::NetNamespace,
) -> IpListenEndpoint {
    match peer {
        IpAddress::Ipv4(ip) if ip.is_loopback() => {
            IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)), port).into()
        }
        IpAddress::Ipv6(ip) => match ipv6_source_for(ip, netns) {
            Some(src) => IpEndpoint::new(IpAddress::Ipv6(src), port).into(),
            None => port.into(),
        },
        _ => port.into(),
    }
}

pub struct InetInner {
    pub handle: SocketHandle,
    /// Additional listening sockets on the same port (listeners only).
    ///
    /// smoltcp dispatches an incoming SYN to the first socket that accepts it,
    /// and a listener with a completed handshake (`SynReceived`) has a 4-tuple
    /// and therefore does not accept other SYNs. So while an accepted
    /// connection waits for `accept4`, the *primary* listen socket can no
    /// longer queue new connections unless other sockets are listening on the
    /// same port. This pool is that set of spare listeners.
    pub spares: Vec<SocketHandle>,
    pub nonblock: bool,
    pub bound_port: Option<u16>,
    /// TCP port this socket reserved in `TCP_BOUND_PORTS` (bind, or listen's
    /// ephemeral pick), released when the InetInner drops. `bound_port` is
    /// informational and is also set on accepted sockets, which never own a
    /// reservation; this field is the ownership record.
    pub reserved_port: Option<u16>,
    pub is_listener: bool,
    pub backlog: usize,
    /// SO_REUSEADDR / SO_REUSEPORT: allow binding/listening on a port that a
    /// previous (possibly still-lingering) socket holds. Without this, a
    /// server restart (dropbear/SSH/web) can fail with EADDRINUSE.
    pub reuse_addr: bool,
    /// Half-close state (Ferrite `St.shut_rd/shut_wr` shape): smoltcp 0.11
    /// has no receive-half close API, so SHUT_RD EOF-after-drain is
    /// enforced here — `rd_drain` snapshots the bytes buffered at
    /// SHUT_RD time that readers may still consume; once spent, reads
    /// return EOF and later arrivals stay undelivered in the smoltcp
    /// buffer (its window then closes, stalling the peer sender).
    pub shut_rd: bool,
    pub shut_wr: bool,
    pub rd_drain: u32,
    /// EPOLLERR transition tracking: smoltcp 0.11 exposes no reset/error
    /// flag (an RST and a completed graceful close both land in
    /// State::Closed). `ever_active` records an observed Established /
    /// SynReceived state, `saw_graceful_fin` an observed
    /// CloseWait/LastAck/FinWait*/Closing/TimeWait; only Closed with the
    /// former set and the latter clear counts as reset-like EPOLLERR.
    pub ever_active: bool,
    pub saw_graceful_fin: bool,
    /// EPOLLET producer generations + last probed readiness mask
    /// (plain fields under this lock). `inet_readiness` bumps
    /// in_gen/out_gen when the corresponding readiness bits
    /// transition 0 -> set against `ready_cache`; `inet_read`
    /// (drain-to-empty), `inet_write` (send buffer filled) and
    /// accept clear the cached bits so a drain-and-refill between
    /// epoll scans still produces a bump instead of being lost
    /// behind an unchanged mask. See `fd_edge_gens` in epoll.rs.
    pub ready_cache: u32,
    pub in_gen: u64,
    pub out_gen: u64,
    /// SO_RCVTIMEO/SO_SNDTIMEO in microseconds (0 = infinite).
    pub rcvtimeo_us: u64,
    pub sndtimeo_us: u64,
    /// Socket domain (AF_INET / AF_INET6 as u16): selects the sockaddr
    /// form written by recvfrom/recvmsg/getsockname/getpeername/accept.
    pub family: u16,
    pub netns: Arc<crate::fs::ns::NetNamespace>,
    /// Generic per-socket options (see `SockInner::opts`).
    pub opts: SockOpts,
}

/// TCP local ports reserved by `bind(2)` (and by `listen(2)` when it picks an
/// ephemeral), keyed by `(netns address, port)`; the value counts owning
/// `InetInner` sockets. Linux reserves the port in `inet_csk_get_port` at
/// bind time and drops it when the socket dies: a second bind without
/// SO_REUSEADDR is EADDRINUSE even before listen, and closing the first makes
/// the port available again.
///
/// Lock order: innermost. It is only held for a map operation and no other
/// lock is taken while it is held.
static TCP_BOUND_PORTS: SpinLock<BTreeMap<(usize, u16), usize>> =
    SpinLock::new(BTreeMap::new());

fn tcp_port_reserve(netns: &Arc<crate::fs::ns::NetNamespace>, port: u16, reuse: bool) -> bool {
    let key = (Arc::as_ptr(netns) as usize, port);
    let mut m = TCP_BOUND_PORTS.lock();
    if let Some(n) = m.get_mut(&key) {
        // SO_REUSEADDR lets a second socket bind a port a non-listening
        // socket already holds (approximation of inet_csk_get_port's reuse
        // rules; concurrent listeners stay unsupported).
        if !reuse {
            return false;
        }
        *n += 1;
        return true;
    }
    m.insert(key, 1);
    true
}

fn tcp_port_release(netns: &Arc<crate::fs::ns::NetNamespace>, port: u16) {
    let key = (Arc::as_ptr(netns) as usize, port);
    let mut m = TCP_BOUND_PORTS.lock();
    if let Some(n) = m.get_mut(&key) {
        if *n > 1 {
            *n -= 1;
            return;
        }
    }
    m.remove(&key);
}

/// Next ephemeral port from the single global counter, skipping 0.
fn next_ephemeral_port() -> u16 {
    let p = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if p == 0 { 49152 } else { p }
}

/// Pick an ephemeral port and reserve it. The counter can land on a port an
/// explicit `bind` already holds, so retry a bounded number of times.
fn reserve_ephemeral_port(netns: &Arc<crate::fs::ns::NetNamespace>) -> Option<u16> {
    for _ in 0..64 {
        let p = next_ephemeral_port();
        if tcp_port_reserve(netns, p, false) {
            return Some(p);
        }
    }
    None
}

impl Drop for InetInner {
    fn drop(&mut self) {
        // Release the bind-time TCP port reservation first: Linux frees the
        // local port together with the socket, so a later bind of the same
        // port succeeds once this one is closed.
        if let Some(port) = self.reserved_port {
            tcp_port_release(&self.netns, port);
        }
        // Gracefully close the TCP socket so a FIN is sent to the peer before
        // we drop the socket from the smoltcp set. Without this, the peer
        // never sees the connection close and blocks forever waiting for data
        // (e.g. dropbear's session shell exits but the client hangs on read).
        //
        // sock.close() only queues the FIN in smoltcp; it is transmitted on
        // the next poll(). We close, release the lock, poll to send the FIN,
        // then remove the socket from the set. Storage is the socket's own
        // namespace (an inherited socket keeps its creator's netns).
        if let Some(mut guard) = crate::net::try_sockets_for(&self.netns) {
            if let Some(set) = guard.as_mut() {
                let sock = set.get_mut::<TcpSocket>(self.handle);
                sock.close();
                for spare in &self.spares {
                    set.get_mut::<TcpSocket>(*spare).close();
                }
            }
        }
        crate::net::poll_ns(&self.netns);
        if let Some(mut guard) = crate::net::try_sockets_for(&self.netns) {
            if let Some(set) = guard.as_mut() {
                let _ = set.remove(self.handle);
                for spare in &self.spares {
                    let _ = set.remove(*spare);
                }
            }
        }
        crate::tasks::wake_pipe_waiters();
    }
}

pub struct UdpInner {
    pub handle: SocketHandle,
    pub nonblock: bool,
    /// The type the fd was created with (`SOCK_* & 0xF`), reported by
    /// `SO_TYPE`: a ping socket made by `socket(..., SOCK_DGRAM,
    /// IPPROTO_ICMP)` is still SOCK_DGRAM even though it rides the ICMP
    /// socket.
    pub sock_type: u16,
    /// Handle names a `smoltcp::socket::icmp::Socket` instead of a UDP
    /// socket: created by `socket(AF_INET/6, SOCK_RAW|SOCK_DGRAM,
    /// IPPROTO_ICMP/ICMPV6)`, shares all of the fd/peer/shutdown
    /// plumbing. Every downcast site must branch on this flag - a
    /// `get_mut::<udp::Socket>` on an ICMP handle panics.
    pub icmp: bool,
    /// Connected peer. The address variant depends on how the socket was
    /// connected: a v6 socket may carry a v4 peer (v4-mapped form) or a
    /// native v6 peer.
    pub peer: SpinLock<Option<(IpAddress, u16)>>,
    /// shutdown() half-close flags (see InetInner::shut_rd).
    pub shut_rd: bool,
    pub shut_wr: bool,
    /// SO_RCVTIMEO/SO_SNDTIMEO in microseconds (0 = infinite), the
    /// Ferrite Socket shape - same semantics as InetInner's pair.
    pub rcvtimeo_us: u64,
    pub sndtimeo_us: u64,
    /// Socket domain (AF_INET / AF_INET6 as u16): selects the sockaddr
    /// form written back to userspace.
    pub family: u16,
    /// Created via AF_INET6 socket(): v4-mapped addressing (sockaddr
    /// filled as ::ffff:a.b.c.d for v4 sources). Kept as-is now that
    /// native v6 exists: glibc getaddrinfo AF_UNSPEC source selection
    /// requires v6 sockets to exist and the mapped form to work (else
    /// EAI_AGAIN hang/fail, dnsprobe2), and v4 sources on a v6 socket
    /// must still be reported mapped.
    pub v6_mapped: bool,
    pub netns: Arc<crate::fs::ns::NetNamespace>,
    /// Generic per-socket options (see `SockInner::opts`).
    pub opts: SockOpts,
}

impl Drop for UdpInner {
    fn drop(&mut self) {
        if let Some(mut guard) = crate::net::try_sockets_for(&self.netns) {
            if let Some(set) = guard.as_mut() {
                let _ = set.remove(self.handle);
            }
        }
        crate::tasks::wake_pipe_waiters();
    }
}

fn get_udp(fd: i32) -> Option<Arc<SpinLock<UdpInner>>> {
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let open_file = (*p.files.lock().fd_table.get(fd.max(0) as usize)?).clone()?;
    match &open_file.lock().vnode {
        VNode::UdpSocket(s) => Some(s.clone()),
        _ => None,
    }
}

/// Clone a socket's owning network namespace, releasing the socket lock
/// before returning: callers must never hold a socket inner lock while
/// taking namespace storage (AGENTS.md §1). Every data-path site resolves
/// the namespace through these instead of the global NET/SOCKETS.
fn inet_netns(inet: &Arc<SpinLock<InetInner>>) -> Arc<crate::fs::ns::NetNamespace> {
    Arc::clone(&inet.lock().netns)
}

fn udp_netns(udp: &Arc<SpinLock<UdpInner>>) -> Arc<crate::fs::ns::NetNamespace> {
    Arc::clone(&udp.lock().netns)
}

/// Size of the next queued datagram for `ioctl(FIONREAD)` on a UDP socket.
pub fn udp_fionread(udp: &Arc<SpinLock<UdpInner>>) -> i32 {
    let (handle, icmp, netns) = match udp.try_lock() {
        Some(g) => (g.handle, g.icmp, Arc::clone(&g.netns)),
        None => return 0,
    };
    let Some(mut guard) = crate::net::try_sockets_for(&netns) else { return 0; };
    let Some(set) = guard.as_mut() else { return 0; };
    if icmp {
        // smoltcp's ICMP socket has no peek(); FIONREAD is advisory
        // (ping sizes a buffer with it), so report 0 rather than
        // consuming the datagram.
        return 0;
    }
    match set.get_mut::<smoltcp::socket::udp::Socket>(handle).peek() {
        Ok((data, _)) => data.len() as i32,
        Err(_) => 0,
    }
}

pub fn udp_readiness(udp: &Arc<SpinLock<UdpInner>>) -> (bool, bool) {
    let (handle, icmp, shut_rd, shut_wr) = {
        let u = udp.lock();
        (u.handle, u.icmp, u.shut_rd, u.shut_wr)
    };
    let netns = udp_netns(udp);
    let readable = crate::net::try_sockets_for(&netns)
        .and_then(|mut guard| {
            guard.as_mut().map(|set| {
                if icmp {
                    set.get::<smoltcp::socket::icmp::Socket>(handle).can_recv()
                } else {
                    set.get::<smoltcp::socket::udp::Socket>(handle).can_recv()
                }
            })
        })
        .unwrap_or(false);
    // SHUT_RD: EOF-readable; queued datagrams still deliver first.
    (readable || shut_rd, !shut_wr)
}

static NEXT_EPHEMERAL: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(49152);

/// RFC 7323 TSval source: milliseconds since boot (monotonic, wraps u32).
/// smoltcp 0.14 negotiates the TCP timestamp option only when a generator
/// is installed; PAWS then protects against wrapped sequence numbers.
fn tcp_tsval() -> u32 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u32
}

fn get_inet(fd: i32) -> Option<Arc<SpinLock<InetInner>>> {
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let open_file = (*p.files.lock().fd_table.get(fd.max(0) as usize)?).clone()?;
    match &open_file.lock().vnode {
        VNode::InetSocket(s) => Some(s.clone()),
        _ => None,
    }
}

fn parse_sockaddr_in(addr: u64, len: u64) -> Option<(Ipv4Address, u16)> {
    if addr == 0 || len < 8 {
        return None;
    }
    if !crate::memory::space::validate_user_read_range(addr, 8) {
        return None;
    }
    unsafe {
        let family = *(addr as *const u16);
        if family != AF_INET as u16 {
            return None;
        }
        let port_be = *(addr.wrapping_add(2) as *const u16);
        let port = u16::from_be(port_be);
        let ip_raw = *(addr.wrapping_add(4) as *const u32);
        let ip_host = u32::from_be(ip_raw);
        let ipv4 = Ipv4Address::from(ip_host.to_be_bytes());
        Some((ipv4, port))
    }
}

/// General inet destination parse (TCP connect, UDP send/bind/connect):
/// accepts AF_INET and AF_INET6. A v4-mapped AF_INET6 address
/// (::ffff:a.b.c.d) unwraps to its v4 form (existing behaviour, keeps
/// mapped connects working); any other v6 address is kept native.
fn parse_sockaddr_udp(addr: u64, len: u64) -> Result<(IpAddress, u16), u64> {
    if addr == 0 || len < 2 {
        return Err(EINVAL);
    }
    if !crate::memory::space::validate_user_read_range(addr, 2) {
        return Err(super::EFAULT);
    }
    let family = unsafe { *(addr as *const u16) };
    if family == AF_INET as u16 {
        return parse_sockaddr_in(addr, len)
            .map(|(ip, port)| (IpAddress::Ipv4(ip), port))
            .ok_or(EINVAL);
    }
    if family == AF_INET6 as u16 {
        if len < 28 {
            return Err(EINVAL);
        }
        if !crate::memory::space::validate_user_read_range(addr, 28) {
            return Err(super::EFAULT);
        }
        // SAFETY: addr..addr+28 was validated as a readable user range
        // above; the port is the u16 at +2 and the address the 16 bytes
        // at +8 of sockaddr_in6 (family 2, port 2, flowinfo 4, addr 16).
        let port = u16::from_be(unsafe { *(addr.wrapping_add(2) as *const u16) });
        let b = unsafe { core::slice::from_raw_parts((addr as *const u8).add(8), 16) };
        if b[..10].iter().all(|x| *x == 0) && b[10] == 0xff && b[11] == 0xff {
            return Ok((IpAddress::Ipv4(Ipv4Address::new(b[12], b[13], b[14], b[15])), port));
        }
        let mut o = [0u8; 16];
        o.copy_from_slice(&b[..16]);
        return Ok((IpAddress::Ipv6(Ipv6Address::from(o)), port));
    }
    Err(EINVAL)
}

/// The unspecified address of `family` (0.0.0.0 / ::).
fn unspec_addr(family: u16) -> IpAddress {
    if family == AF_INET6 as u16 {
        IpAddress::Ipv6(Ipv6Address::UNSPECIFIED)
    } else {
        IpAddress::Ipv4(Ipv4Address::UNSPECIFIED)
    }
}

/// Write `ep` as a sockaddr into user memory at `addr` and store the
/// sockaddr's true length into the u32 at `addr_len_ptr`.
///
/// The form is chosen like Linux: an AF_INET6 socket reports a v6 source
/// natively (sockaddr_in6: family 2, port 2, flowinfo 4, address 16,
/// scope 4 = 28 B) and a v4 source v4-mapped (::ffff:a.b.c.d - glibc's
/// __check_pf depends on that); an AF_INET socket reports sockaddr_in
/// (16 B). The copy is truncated to the caller's buffer length (read
/// from `*addr_len_ptr`) exactly like the kernel's
/// copy_to_user(min(addrlen, sizeof)), while the stored length is always
/// the full sockaddr size.
///
/// Both pointers are user addresses; this function validates them
/// itself (callers only check non-NULL).
fn write_inet_sockaddr(addr: u64, addr_len_ptr: u64, family: u16, ep: IpEndpoint) -> bool {
    if addr == 0 || !crate::memory::space::validate_user_write_range(addr_len_ptr, 4) {
        return false;
    }
    // SAFETY: addr_len_ptr..+4 was validated as a readable user range
    // above; reading the caller's buffer length does not fault.
    let avail = unsafe { *(addr_len_ptr as *const u32) } as usize;
    let mut sa = [0u8; 28];
    let need: usize;
    match ep.addr {
        IpAddress::Ipv4(ip) if family == AF_INET6 as u16 => {
            // v4-mapped ::ffff:a.b.c.d at +8 (flowinfo 0, scope 0).
            need = 28;
            sa[0..2].copy_from_slice(&(AF_INET6 as u16).to_ne_bytes());
            sa[2..4].copy_from_slice(&ep.port.to_be_bytes());
            sa[18] = 0xff;
            sa[19] = 0xff;
            sa[20..24].copy_from_slice(&ip.octets());
        }
        IpAddress::Ipv6(ip) if family == AF_INET6 as u16 => {
            need = 28;
            sa[0..2].copy_from_slice(&(AF_INET6 as u16).to_ne_bytes());
            sa[2..4].copy_from_slice(&ep.port.to_be_bytes());
            sa[8..24].copy_from_slice(&ip.octets());
        }
        IpAddress::Ipv4(ip) => {
            need = 16;
            sa[0..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
            sa[2..4].copy_from_slice(&ep.port.to_be_bytes());
            sa[4..8].copy_from_slice(&ip.octets());
        }
        // A v6 peer on an AF_INET socket cannot be represented, and
        // Linux never produces one (v6 traffic demuxes to v6 sockets):
        // report an unnamed address rather than lie about the family.
        IpAddress::Ipv6(_) => {
            // SAFETY: addr_len_ptr..+4 was validated writable above.
            unsafe { *(addr_len_ptr as *mut u32) = 0 };
            return true;
        }
    }
    let w = need.min(avail);
    // A zero-length name copy is a no-op success in Linux (move_addr_to_user
    // only stores the true length), even for a pointer that is not usable.
    if w > 0 && !crate::memory::space::validate_user_write_range(addr, w) {
        return false;
    }
    // SAFETY: addr..addr+w was validated as a writable user range above
    // when w > 0 (w <= 28 = size of the local `sa`); a zero-length copy is
    // a no-op, so the copy is in bounds on both sides; addr_len_ptr was
    // validated for the 4-byte store.
    unsafe {
        core::ptr::copy_nonoverlapping(sa.as_ptr(), addr as *mut u8, w);
        *(addr_len_ptr as *mut u32) = need as u32;
    }
    true
}

/// SO_RCVTIMEO/SNDTIMEO is in microseconds (0 = infinite, Linux).
/// Deadlines are in TICKS (ms) for the tick-sweep parks.
fn sock_deadline_us(us: u64) -> u64 {
    if us == 0 {
        u64::MAX
    } else {
        crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
            + (us / 1000).max(1)
    }
}

fn sock_timeout_expired(deadline: u64) -> bool {
    deadline != u64::MAX
        && crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64 >= deadline
}

/// timeval (sec, usec) copy-out for SO_RCVTIMEO/SNDTIMEO getsockopt.
fn timeo_to_user(us: u64) -> (i64, i64) {
    ((us / 1_000_000) as i64, (us % 1_000_000) as i64)
}

pub fn inet_read(inet: &Arc<SpinLock<InetInner>>, buf: &mut [u8], nonblock_flag: bool, peek: bool) -> Result<usize, u64> {
    let _span = crate::prof::span(crate::prof::P::Recv);
    let handle = inet.lock().handle;
    let nonblock = inet.lock().nonblock || nonblock_flag;
    let deadline = sock_deadline_us(inet.lock().rcvtimeo_us);
    let netns = inet_netns(inet);
    loop {
        crate::net::poll_ns(&netns);
        let (shut_rd, rd_drain) = {
            let g = inet.lock();
            (g.shut_rd, g.rd_drain)
        };
        // Hold SOCKETS lock only briefly per iteration.
        let mut drained_empty = false;
        let mut zero_arm: &'static str = "";
        let result = {
            let mut guard = crate::net::sockets_for(&netns);
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(EINVAL),
            };
            let sock = set.get_mut::<TcpSocket>(handle);
            if sock.can_recv() {
                if shut_rd && rd_drain == 0 {
                    // SHUT_RD drain budget spent: EOF. Bytes arriving
                    // after the shutdown stay in the smoltcp buffer.
                    zero_arm = "shut_rd_drain";
                    Some(Ok(0))
                } else {
                    let lim = if shut_rd {
                        (rd_drain as usize).min(buf.len())
                    } else {
                        buf.len()
                    };
                    // MSG_PEEK (NSS peeks the next TLS record header
                    // before reading app data): peek_slice copies
                    // without consuming and never errors (0 = EOF);
                    // anything else must consume via recv_slice.
                    match if peek {
                        sock.peek_slice(&mut buf[..lim])
                    } else {
                        sock.recv_slice(&mut buf[..lim])
                    } {
                        Ok(n) => {
                            if n == 0 { zero_arm = "can_recv_zero"; }
                            if !peek && n > 0 && !sock.can_recv() {
                                drained_empty = true;
                            }
                            Some(Ok(n))
                        }
                        Err(smoltcp::socket::tcp::RecvError::Finished) => { zero_arm = "finished"; Some(Ok(0)) },
                        Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                            // Not recv-capable yet (connecting) or
                            // already closed: Linux blocks/EAGAINs
                            // while connecting and EOFs after close;
                            // EINVAL here made FF's socket thread
                            // treat every early read as fatal.
                            match sock.state() {
                                smoltcp::socket::tcp::State::Closed
                                | smoltcp::socket::tcp::State::TimeWait => { zero_arm = "invalid_closed_tw"; Some(Ok(0)) },
                                _ => None,
                            }
                        }
                    }
                }
            } else if shut_rd || !sock.is_open()
                || matches!(
                    sock.state(),
                    smoltcp::socket::tcp::State::CloseWait
                        | smoltcp::socket::tcp::State::LastAck
                        | smoltcp::socket::tcp::State::Closing
                )
            {
                // Closed and no data -> EOF. CloseWait/LastAck/Closing with an
                // empty buffer means the remote FIN arrived and all data was
                // consumed (is_open stays true there, so match states too).
                zero_arm = if shut_rd {
                    "eof_shut_rd"
                } else if !sock.is_open() {
                    "eof_not_open"
                } else if matches!(sock.state(), smoltcp::socket::tcp::State::CloseWait) {
                    "eof_closewait"
                } else {
                    "eof_arm"
                };
                Some(Ok(0))
            } else {
                None
            }
        };
        if let Some(r) = result {
            if drained_empty {
                // Drained to empty: clear the cached in-bits so the
                // next arrival re-bumps in_gen in inet_readiness
                // (the drain-and-refill edge-generation reset).
                if let Some(mut g) = inet.try_lock() {
                    g.ready_cache &= !(EPOLLIN | EPOLLHUP | EPOLLRDHUP | EPOLLERR);
                }
            }
            if shut_rd && !peek {
                if let Ok(n) = r {
                    if n > 0 {
                        let mut g = inet.lock();
                        g.rd_drain = g.rd_drain.saturating_sub(n as u32);
                    }
                }
            }
            // TEMP-DIAG (FF Http2 preface NS_BASE_STREAM_CLOSED hunt):
            // pid 6/10 inet_read returns; Ok(0) dumps socket state.
            if matches!(crate::tasks::get_current_pid(), 6 | 10) {
                static FFRET: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if FFRET.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 300 {
                    crate::dprintln!("[ffinetret] pid={} peek={} nb={} -> {:?}", crate::tasks::get_current_pid(), peek, nonblock, r);
                }
                if matches!(r, Ok(0)) {
                    static FFZERO: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                    if FFZERO.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 60 {
                        let (st, cr, q) = {
                            let mut guard = crate::net::sockets_for(&netns);
                            match guard.as_mut() {
                                Some(set) => {
                                    let sock = set.get_mut::<smoltcp::socket::tcp::Socket>(handle);
                                    (sock.state(), sock.can_recv(), sock.recv_queue())
                                }
                                None => (smoltcp::socket::tcp::State::Closed, false, 0),
                            }
                        };
                        crate::dprintln!("[ffzero] pid={} peek={} arm={} handle={:?} state={:?} can_recv={} qlen={} shut_rd={}", crate::tasks::get_current_pid(), peek, zero_arm, handle, st, cr, q, shut_rd);
                    }
                }
            }
            return r;
        }
        if nonblock || sock_timeout_expired(deadline) {
            return Err(EAGAIN);
        }
        if deadline == u64::MAX {
            block_current_thread(PendingBlock::PipeWait);
        } else {
            block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
        }
    }
}

pub fn inet_write(inet: &Arc<SpinLock<InetInner>>, buf: &[u8], nonblock_flag: bool) -> Result<usize, u64> {
    if buf.is_empty() {
        return Ok(0);
    }
    let _span = crate::prof::span(crate::prof::P::Send);
    let handle = inet.lock().handle;
    let nonblock = inet.lock().nonblock || nonblock_flag;
    let deadline = sock_deadline_us(inet.lock().sndtimeo_us);
    let netns = inet_netns(inet);
    loop {
        if inet.lock().shut_wr {
            return Err(super::EPIPE);
        }
        crate::net::poll_ns(&netns);
        let mut filled = false;
        let result = {
            let mut guard = crate::net::sockets_for(&netns);
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(EINVAL),
            };
            let sock = set.get_mut::<TcpSocket>(handle);
            if sock.can_send() {
                match sock.send_slice(buf) {
                    Ok(n) => {
                        // n may be less than buf.len() if buffer limited; smoltcp send_slice returns enqueued amount
                        // If it enqueued 0 but can_send was true, treat as not ready
                        if n == 0 {
                            None
                        } else {
                            if !sock.can_send() {
                                filled = true;
                            }
                            Some(Ok(n))
                        }
                    }
                    Err(_) => Some(Err(super::EPIPE)),
                }
            } else if !sock.may_send() {
                // Not open for sending (SynSent, Closed, etc). For blocking, wait; for nonblock EAGAIN.
                // If socket is closed, EPIPE.
                if !sock.is_open() {
                    Some(Err(super::EPIPE))
                } else {
                    None
                }
            } else {
                // may_send true but buffer full
                None
            }
        };
        if let Some(r) = result {
            if r.is_ok() {
                if filled {
                    // Send buffer now full: clear the cached EPOLLOUT
                    // bit so the peer draining it re-bumps out_gen in
                    // inet_readiness (edge-generation reset).
                    if let Some(mut g) = inet.try_lock() {
                        g.ready_cache &= !EPOLLOUT;
                    }
                }
                crate::tasks::wake_pipe_waiters();
            }
            return r;
        }
        if nonblock || sock_timeout_expired(deadline) {
            return Err(EAGAIN);
        }
        if deadline == u64::MAX {
            block_current_thread(PendingBlock::PipeWait);
        } else {
            block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
        }
    }
}

pub fn udp_read(udp: &Arc<SpinLock<UdpInner>>, buf: &mut [u8], nonblock_flag: bool) -> Result<usize, u64> {
    let (handle, icmp, nonblock, shut_rd, deadline) = {
        let u = udp.lock();
        (
            u.handle,
            u.icmp,
            u.nonblock || nonblock_flag,
            u.shut_rd,
            sock_deadline_us(u.rcvtimeo_us),
        )
    };
    let netns = udp_netns(udp);
    loop {
        crate::net::poll_ns(&netns);
        let got = {
            let mut guard = crate::net::sockets_for(&netns);
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(super::ENOMEM),
            };
            if icmp {
                // Raw ICMP: recv() yields the ICMP message (header
                // included) and the source address.
                let sock = set.get_mut::<smoltcp::socket::icmp::Socket>(handle);
                if sock.can_recv() {
                    match sock.recv() {
                        Ok((payload, _src)) => {
                            let n = payload.len().min(buf.len());
                            buf[..n].copy_from_slice(&payload[..n]);
                            Some(Ok(n))
                        }
                        Err(_) => None,
                    }
                } else if shut_rd {
                    Some(Ok(0))
                } else {
                    None
                }
            } else {
                let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
                if sock.can_recv() {
                    match sock.recv() {
                        Ok((payload, _meta)) => {
                            let n = payload.len().min(buf.len());
                            buf[..n].copy_from_slice(&payload[..n]);
                            Some(Ok(n))
                        }
                        Err(_) => None,
                    }
                } else if shut_rd {
                    // No queued datagram and read side shut down: EOF.
                    Some(Ok(0))
                } else {
                    None
                }
            }
        };
        if let Some(r) = got {
            return r;
        }
        if nonblock || sock_timeout_expired(deadline) {
            return Err(EAGAIN);
        }
        if deadline == u64::MAX {
            block_current_thread(PendingBlock::PipeWait);
        } else {
            block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
        }
    }
}

/// Enqueue one outbound ICMP message. A raw ICMP socket payload
/// includes the ICMP header (type/code/checksum/id/seq); smoltcp
/// re-parses it and recomputes the checksum on dispatch, so the caller's
/// checksum may be zero. The socket's receive filter is bound to the
/// echo identifier of the first message sent - smoltcp delivers replies
/// only to an ident-bound socket, and ping-style programs keep one
/// identifier per socket.
fn icmp_send(sock: &mut smoltcp::socket::icmp::Socket<'_>, data: &[u8], dst: IpAddress) -> bool {
    if !sock.is_open() && data.len() >= 8 {
        let ident = u16::from_be_bytes([data[4], data[5]]);
        let _ = sock.bind(smoltcp::socket::icmp::Endpoint::Ident(ident));
    }
    sock.send_slice(data, dst).is_ok()
}

pub fn udp_write(udp: &Arc<SpinLock<UdpInner>>, buf: &[u8], nonblock_flag: bool) -> Result<usize, u64> {
    if buf.len() > 65535 {
        return Err(EINVAL);
    }
    if udp.lock().shut_wr {
        return Err(super::EPIPE);
    }
    let (handle, icmp, nonblock, peer, deadline) = {
        let u = udp.lock();
        (
            u.handle,
            u.icmp,
            u.nonblock || nonblock_flag,
            *u.peer.lock(),
            sock_deadline_us(u.sndtimeo_us),
        )
    };
    let peer = match peer {
        Some(p) => p,
        None => return Err(EDESTADDRREQ),
    };
    let netns = udp_netns(udp);
    let remote = IpEndpoint::new(peer.0, peer.1);
    loop {
        crate::net::poll_ns(&netns);
        let sent = {
            let mut guard = crate::net::sockets_for(&netns);
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(super::ENOMEM),
            };
            if icmp {
                let sock = set.get_mut::<smoltcp::socket::icmp::Socket>(handle);
                icmp_send(sock, buf, peer.0)
            } else {
                let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
                if !sock.is_open() {
                    let port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    let port = if port == 0 { 49152 } else { port };
                    if sock.bind(implicit_bind_endpoint(peer.0, port, &netns)).is_err() {
                        return Err(EINVAL);
                    }
                }
                match sock.send_slice(buf, remote) {
                    Ok(()) => true,
                    Err(_) => false,
                }
            }
        };
        if sent {
            return Ok(buf.len());
        }
        if nonblock || sock_timeout_expired(deadline) {
            return Err(EAGAIN);
        }
        if deadline == u64::MAX {
            block_current_thread(PendingBlock::PipeWait);
        } else {
            block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
        }
    }
}


/// Bytes available for `ioctl(FIONREAD)` on a TCP socket: the smoltcp
/// receive-queue length. Listeners report 0 (no readable byte stream).
pub fn inet_fionread(inet: &Arc<SpinLock<InetInner>>) -> i32 {
    let (handle, is_listener, shut_rd, rd_drain, netns) = match inet.try_lock() {
        Some(g) => (
            g.handle,
            g.is_listener,
            g.shut_rd,
            g.rd_drain,
            Arc::clone(&g.netns),
        ),
        None => return 0,
    };
    if is_listener {
        return 0;
    }
    let Some(mut guard) = crate::net::try_sockets_for(&netns) else { return 0; };
    let Some(set) = guard.as_mut() else { return 0; };
    let q = set.get::<TcpSocket>(handle).recv_queue() as u32;
    // After SHUT_RD only the pre-shutdown drain budget is readable.
    if shut_rd { rd_drain.min(q) as i32 } else { q as i32 }
}

pub fn inet_readiness(inet: &Arc<SpinLock<InetInner>>) -> u32 {
    // Use try_lock to avoid deadlock in poll context (fsio.rs holds process
    // lock then calls readiness). Lock order is SOCKETS -> InetInner, so the
    // listener pool is copied out first (fixed array, no allocation) and the
    // inner lock released before SOCKETS is taken.
    let (pool, pool_len, is_listener, shut_rd, shut_wr, rd_drain, netns) = {
        match inet.try_lock() {
            Some(g) => {
                // 1 primary + up to 16 spares, matching sys_listen.
                let mut pool = [g.handle; 17];
                let mut n = 1;
                for &h in g.spares.iter() {
                    if n == pool.len() {
                        break;
                    }
                    pool[n] = h;
                    n += 1;
                }
                (pool, n, g.is_listener, g.shut_rd, g.shut_wr, g.rd_drain, Arc::clone(&g.netns))
            }
            None => return 0,
        }
    };
    let Some(mut guard) = crate::net::try_sockets_for(&netns) else { return 0; };
    let Some(set) = guard.as_mut() else { return 0; };
    if is_listener {
        let mut rev = 0;
        for &handle in pool.iter().take(pool_len) {
            let sock = set.get_mut::<TcpSocket>(handle);
            let readable = sock.state() == smoltcp::socket::tcp::State::Established
                || (sock.is_active()
                    && sock.state() != smoltcp::socket::tcp::State::Listen
                    && sock.state() != smoltcp::socket::tcp::State::SynReceived);
            if readable {
                rev |= EPOLLIN;
                break;
            }
        }
        // EPOLLET edge generation (listener): bump in_gen on the
        // not-ready -> ready transition against the cache baseline.
        // accept clears the cached EPOLLIN bit (and
        // note_accept_drained clears the reporter's last_reported),
        // so the next SYN re-bumps even if it arrives before the
        // acceptor's next wait.
        if let Some(mut g) = inet.try_lock() {
            if rev & EPOLLIN != 0 && g.ready_cache & EPOLLIN == 0 {
                g.in_gen += 1;
            }
            g.ready_cache = rev;
        }
        return rev;
    }
    let handle = pool[0];
    let sock = set.get_mut::<TcpSocket>(handle);
    let state = sock.state();
    // EPOLLERR transition tracking (see InetInner fields): smoltcp 0.11
    // has no reset/error flag — RST and graceful close both end in
    // Closed — so ERR is reported only for Closed reached with no
    // observed graceful-FIN state after an observed Established.
    // try_lock only: readiness runs under try_lock discipline.
    let reset_like = if let Some(mut g) = inet.try_lock() {
        if matches!(
            state,
            smoltcp::socket::tcp::State::Established
                | smoltcp::socket::tcp::State::SynReceived
        ) {
            g.ever_active = true;
        }
        if matches!(
            state,
            smoltcp::socket::tcp::State::CloseWait
                | smoltcp::socket::tcp::State::LastAck
                | smoltcp::socket::tcp::State::FinWait1
                | smoltcp::socket::tcp::State::FinWait2
                | smoltcp::socket::tcp::State::Closing
                | smoltcp::socket::tcp::State::TimeWait
        ) {
            g.saw_graceful_fin = true;
        }
        state == smoltcp::socket::tcp::State::Closed && g.ever_active && !g.saw_graceful_fin
    } else {
        false
    };
    let mut rev = 0;
    // SHUT_RD makes the socket EOF-readable (after buffered drain bytes).
    let readable = sock.can_recv() || !sock.is_open() || shut_rd;
    if readable { rev |= EPOLLIN; }
    // Peer close (RDHUP/HUP): CloseWait/LastAck/Closing mean the remote FIN
    // arrived; !is_open means the socket is fully closed.
    if matches!(
        state,
        smoltcp::socket::tcp::State::CloseWait
            | smoltcp::socket::tcp::State::LastAck
            | smoltcp::socket::tcp::State::Closing
    ) || !sock.is_open()
    {
        rev |= EPOLLHUP | EPOLLRDHUP;
    } else if shut_rd && rd_drain == 0 {
        rev |= EPOLLRDHUP;
    }
    if reset_like {
        rev |= EPOLLERR;
    }
    let writable = sock.can_send()
        || state == smoltcp::socket::tcp::State::Established
        || state == smoltcp::socket::tcp::State::Closed
        || state == smoltcp::socket::tcp::State::TimeWait;
    if writable && !shut_wr { rev |= EPOLLOUT; }
    // EPOLLET edge generation: bump on 0 -> set transitions against
    // the cached mask. inet_read/inet_write clear the cached bits
    // when the consumer drains/fills, so a drain-and-refill between
    // epoll scans re-bumps here instead of hiding behind an
    // unchanged mask (the remote producer itself is smoltcp poll,
    // outside this file).
    if let Some(mut g) = inet.try_lock() {
        const IN_BITS: u32 = EPOLLIN | EPOLLHUP | EPOLLRDHUP | EPOLLERR;
        if rev & IN_BITS != 0 && g.ready_cache & IN_BITS == 0 {
            g.in_gen += 1;
        }
        if rev & EPOLLOUT != 0 && g.ready_cache & EPOLLOUT == 0 {
            g.out_gen += 1;
        }
        g.ready_cache = rev;
    }
    rev
}

fn user_str(ptr: u64) -> Option<String> {
    if ptr == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    unsafe {
        let mut p = ptr as *const u8;
        loop {
            if !crate::memory::space::validate_user_read_range(p as u64, 1usize) {
                return None;
            }
            let b = *p;
            if b == 0 {
                break;
            }
            bytes.push(b);
            if bytes.len() >= 108 {
                break;
            }
            p = p.add(1);
        }
    }
    String::from_utf8(bytes).ok()
}

const AF_NETLINK: u64 = 16;

fn current_has_cap(bit: u32) -> bool {
    if let Some(t) = crate::tasks::current_thread() {
        let proc_arc = t.lock().process.clone();
        let eff = proc_arc.lock().cap_effective;
        eff & bit != 0
    } else {
        true
    }
}

/// 41
pub fn sys_socket(domain: u64, sock_type: u64, _protocol: u64) -> u64 {
    // TEMP-DIAG (gai-trace): v6/netlink socket creation trace.
    if domain == AF_INET6 || domain == AF_NETLINK {
        use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
        static NS: AtomicU32 = AtomicU32::new(0);
        if NS.fetch_add(1, Relaxed) < 48 {
            crate::dprintln!("[gaisock] dom={} type={:#x} proto={}", domain, sock_type, _protocol);
        }
    }
    // Allow Unix/Netlink as before, plus Inet.
    if domain == AF_UNIX || domain == AF_NETLINK {
        let inner = SockInner {
            kind: SockKind::Unbound,
            nonblock: sock_type & SOCK_NONBLOCK != 0,
            sock_type: (sock_type & 0xF) as u16,
            is_netlink: domain == AF_NETLINK,
            netlink_proto: if domain == AF_NETLINK { _protocol as u16 } else { 0 },
            nl_pid: 0,
            nl_groups: 0,
            netns: if domain == AF_NETLINK {
                crate::net::current_netns()
            } else {
                None
            },
            netlink_rx: VecDeque::new(),
            peer_cred: None,
            own_cred: None,
            local_addr: None,
            peer_addr: None,
            edge_gen: 0,
            rcvtimeo_us: 0,
            sndtimeo_us: 0,
            opts: SockOpts::new(),
        };
        match super::epoll::alloc_fd_for_vnode(
            VNode::UnixSocket(Arc::new(SpinLock::new(inner))),
            if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
        ) {
            Ok((_, fd)) => return fd as u64,
            Err(e) => return e,
        }
    }
    // AF_INET6 gets real sockets of both types now (native IPv6); the
    // v6_mapped flag below still records the domain for the mapped-form
    // sockaddr formatting that glibc's getaddrinfo relies on.
    if domain == AF_INET || domain == AF_INET6 {
        let stype = sock_type & 0xF;
        if stype == SOCK_RAW && !current_has_cap(crate::fs::perm::CAP_NET_RAW) {
            return super::EPERM;
        }
        // Raw ICMP (ping): SOCK_RAW, or the Linux "ping socket"
        // (SOCK_DGRAM), with IPPROTO_ICMP(1) / IPPROTO_ICMPV6(58).
        // smoltcp's ICMP socket shares the UDP fd plumbing through
        // UdpInner::icmp - every downcast site branches on that flag.
        if (stype == SOCK_RAW || stype == SOCK_DGRAM) && (_protocol == 1 || _protocol == 58) {
            if !current_has_cap(crate::fs::perm::CAP_NET_RAW) {
                return super::EPERM;
            }
            use smoltcp::socket::icmp::{
                PacketBuffer as IcmpBuffer, PacketMetadata as IcmpMetadata,
                Socket as IcmpSocket,
            };
            let rx = IcmpBuffer::new(
                alloc::vec![IcmpMetadata::EMPTY; 16],
                alloc::vec![0u8; 16 * 1024],
            );
            let tx = IcmpBuffer::new(
                alloc::vec![IcmpMetadata::EMPTY; 16],
                alloc::vec![0u8; 16 * 1024],
            );
            let sock = IcmpSocket::new(rx, tx);
            let netns = match crate::net::current_netns() {
                Some(n) => n,
                None => return super::ESRCH,
            };
            // First socket in a child namespace builds its loopback-only
            // stack (no-op for the initial namespace). No namespace lock
            // is held here.
            crate::net::ensure_netns_stack(&netns);
            let handle = {
                let mut guard = crate::net::sockets_for(&netns);
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => {
                        // ensure_netns_stack() ran above; a child set
                        // missing here means its initialization failed
                        // (allocation). Refuse honestly instead of
                        // leaking the socket into the initial
                        // namespace's set.
                        return if netns.is_root { super::ENOMEM } else { super::ENETUNREACH };
                    }
                };
                set.add(sock)
            };
            let cleanup_netns = Arc::clone(&netns);
            let inner = UdpInner {
                handle,
                nonblock: sock_type & SOCK_NONBLOCK != 0,
                sock_type: stype as u16,
                icmp: true,
                peer: SpinLock::new(None),
                shut_rd: false,
                shut_wr: false,
                rcvtimeo_us: 0,
                sndtimeo_us: 0,
                family: if domain == AF_INET6 { AF_INET6 as u16 } else { AF_INET as u16 },
                v6_mapped: domain == AF_INET6,
                netns,
                opts: SockOpts::new(),
            };
            match super::epoll::alloc_fd_for_vnode(
                VNode::UdpSocket(Arc::new(SpinLock::new(inner))),
                if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
            ) {
                Ok((_, fd)) => return fd as u64,
                Err(e) => {
                    if let Some(mut guard) = crate::net::try_sockets_for(&cleanup_netns) {
                        if let Some(set) = guard.as_mut() {
                            let _ = set.remove(handle);
                        }
                    }
                    return e;
                }
            }
        }
        if stype == SOCK_DGRAM {
            use smoltcp::socket::udp::Socket as UdpSocket;
            use smoltcp::storage::{PacketBuffer, PacketMetadata};
            let rx = PacketBuffer::new(
                alloc::vec![PacketMetadata::EMPTY; UDP_PKT_COUNT],
                alloc::vec![0u8; UDP_BUF_LEN],
            );
            let tx = PacketBuffer::new(
                alloc::vec![PacketMetadata::EMPTY; UDP_PKT_COUNT],
                alloc::vec![0u8; UDP_BUF_LEN],
            );
            let udp = UdpSocket::new(rx, tx);
            let netns = match crate::net::current_netns() {
                Some(n) => n,
                None => return super::ESRCH,
            };
            crate::net::ensure_netns_stack(&netns);
            // Storage is selected by the creating namespace: the initial
            // namespace uses the global set that poll()/connect/sendto/
            // recvfrom operate on; a child namespace uses its own
            // loopback-only set (built above) rather than leaking into
            // the initial namespace.
            let handle = {
                let mut guard = crate::net::sockets_for(&netns);
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => {
                        return if netns.is_root { super::ENOMEM } else { super::ENETUNREACH };
                    }
                };
                set.add(udp)
            };
            let inner = UdpInner {
                handle,
                nonblock: sock_type & SOCK_NONBLOCK != 0,
                sock_type: stype as u16,
                icmp: false,
                peer: SpinLock::new(None),
                shut_rd: false,
                shut_wr: false,
                rcvtimeo_us: 0,
                sndtimeo_us: 0,
                family: if domain == AF_INET6 { AF_INET6 as u16 } else { AF_INET as u16 },
                v6_mapped: domain == AF_INET6,
                netns,
                opts: SockOpts::new(),
            };
            match super::epoll::alloc_fd_for_vnode(
                VNode::UdpSocket(Arc::new(SpinLock::new(inner))),
                if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
            ) {
                Ok((_, fd)) => return fd as u64,
                Err(e) => return e,
            }
        }
        // 256 KiB rx/tx per socket; Nagle left at smoltcp's default ON.
        let rx = SocketBuffer::new(alloc::vec![0u8; TCP_BUF_LEN]);
        let tx = SocketBuffer::new(alloc::vec![0u8; TCP_BUF_LEN]);
        let mut tcp = TcpSocket::new(rx, tx);
        tcp.set_tsval_generator(Some(tcp_tsval));
        let netns = match crate::net::current_netns() {
            Some(n) => n,
            None => return super::ESRCH,
        };
        crate::net::ensure_netns_stack(&netns);
        // Add to the creating namespace's set (see sys_socket: the data
        // path resolves the owning socket's namespace; a child namespace
        // has its own loopback-only stack, built above).
        let handle = {
            let mut guard = crate::net::sockets_for(&netns);
            let set = match guard.as_mut() {
                Some(s) => s,
                None => {
                    return if netns.is_root { super::ENOMEM } else { super::ENETUNREACH };
                }
            };
            set.add(tcp)
        };
        let cleanup_netns = Arc::clone(&netns);
        let inner = InetInner {
            handle,
            spares: Vec::new(),
            nonblock: sock_type & SOCK_NONBLOCK != 0,
            bound_port: None,
            reserved_port: None,
            is_listener: false,
            backlog: 16,
            reuse_addr: false,
            shut_rd: false,
            shut_wr: false,
            rd_drain: 0,
            ever_active: false,
            saw_graceful_fin: false,
            ready_cache: 0,
            in_gen: 0,
            out_gen: 0,
            rcvtimeo_us: 0,
            sndtimeo_us: 0,
            family: if domain == AF_INET6 { AF_INET6 as u16 } else { AF_INET as u16 },
            netns,
            opts: SockOpts::new(),
        };
        match super::epoll::alloc_fd_for_vnode(
            VNode::InetSocket(Arc::new(SpinLock::new(inner))),
            if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
        ) {
            Ok((_, fd)) => return fd as u64,
            Err(e) => {
                // clean up handle on failure
                if let Some(mut guard) = crate::net::try_sockets_for(&cleanup_netns) {
                    if let Some(set) = guard.as_mut() {
                        let _ = set.remove(handle);
                    }
                }
                return e;
            }
        }
    }
    EPROTONOSUPPORT
}

pub fn sockaddr_path(addr_ptr: u64, len: u64) -> Option<String> {
    if addr_ptr == 0 || len < 3 {
        return None;
    }
    user_str(addr_ptr + 2)
}

/// Parse an AF_UNIX sockaddr into an address key encoded as raw bytes:
///   - filesystem path: the path bytes (never starts with NUL)
///   - abstract name:   [0] + name bytes (always starts with NUL)
///   - unnamed (addrlen == sizeof(sa_family_t) == 2): empty Vec
/// Returns None if the address is invalid. The leading NUL on abstract keys
/// guarantees they can never collide with a filesystem path key.
fn sockaddr_unix_addr(addr_ptr: u64, len: u64) -> Option<Vec<u8>> {
    if addr_ptr == 0 || len < 2 {
        return None;
    }
    if !crate::memory::space::validate_user_read_range(addr_ptr, 2) {
        return None;
    }
    // SAFETY: addr_ptr + 2 bytes were validated as a readable user range
    // above (validate_user_read_range(addr_ptr, 2)); reading a u16 does
    // not fault and is within the user/kernel split.
    let family = unsafe { *(addr_ptr as *const u16) };
    if family != AF_UNIX as u16 {
        return None;
    }
    // addrlen == 2: just sa_family, an unnamed socket.
    if len <= 2 {
        return Some(Vec::new());
    }
    let n = (len as usize) - 2; // number of sun_path bytes available
    if !crate::memory::space::validate_user_read_range(addr_ptr + 2, n) {
        return None;
    }
    unsafe {
        // SAFETY: addr_ptr + 2 .. addr_ptr + 2 + n were validated as a
        // readable user range above (validate_user_read_range(addr_ptr+2, n)).
        // All reads below stay within [0, n) of sun_path and never fault.
        let sun_path = (addr_ptr + 2) as *const u8;
        let first = *sun_path;
        if first == 0 {
            // Abstract namespace: name is bytes sun_path[1..n], not
            // NUL-terminated, may contain NUL bytes, not subject to path
            // lookup. Linux encoded length = 2 + 1 + namelen (namelen = n - 1).
            let mut key = Vec::with_capacity(n);
            key.push(0); // leading NUL marks the abstract namespace
            for i in 1..n {
                key.push(*sun_path.add(i));
            }
            Some(key)
        } else {
            // Filesystem path: NUL-terminated string in sun_path.
            let mut path = Vec::new();
            for i in 0..n {
                let b = *sun_path.add(i);
                if b == 0 {
                    break;
                }
                path.push(b);
            }
            Some(path)
        }
    }
}

/// Write a `sockaddr_un` for the given address key to user memory, and store
/// the resulting address length in `*addr_len_ptr`.
///   - None / empty key: unnamed (family only, addrlen = 2)
///   - Some(key) with key[0] == 0: abstract (sun_path[0] = 0, then name bytes;
///     Linux encoded length = 2 + 1 + namelen)
///   - Some(key) otherwise: filesystem path (sun_path = path bytes + NUL;
///     addrlen = 2 + path.len() + 1)
unsafe fn write_unix_sockaddr(addr_ptr: u64, max_len: usize, addr: Option<&[u8]>, addr_len_ptr: u64) {
    // SAFETY: this fn is only called with addr_ptr/addr_len_ptr that the
    // caller has validated as writable user ranges (validate_user_write_range)
    // for the lengths written below; each write is additionally bounds-checked
    // individually. addr_len_ptr is assumed aligned for u32.
    *(addr_ptr as *mut u16) = AF_UNIX as u16;
    let addr = match addr {
        Some(a) if !a.is_empty() => a,
        _ => {
            // Unnamed: just the family, addrlen = 2.
            if max_len > 2 && crate::memory::space::validate_user_write_range(addr_ptr.wrapping_add(2), 1) {
                *(addr_ptr.wrapping_add(2) as *mut u8) = 0;
            }
            *(addr_len_ptr as *mut u32) = 2;
            return;
        }
    };
    if addr[0] == 0 {
        // Abstract namespace: sun_path[0] = 0, then name bytes at sun_path[1..].
        // Linux encoded length = 2 + 1 + namelen.
        let name = &addr[1..];
        let need = 2 + 1 + name.len();
        let w = need.min(max_len);
        // Leading NUL marks the abstract namespace (sun_path[0]).
        if w > 2 && crate::memory::space::validate_user_write_range(addr_ptr.wrapping_add(2), 1) {
            *(addr_ptr.wrapping_add(2) as *mut u8) = 0;
        }
        // Name bytes at sun_path[1..], capped at w-3 so we never read past
        // `name` or write past the validated range.
        let copy = name.len().min(w.saturating_sub(3));
        if copy > 0 && crate::memory::space::validate_user_write_range(addr_ptr.wrapping_add(3), copy) {
            core::ptr::copy_nonoverlapping(name.as_ptr(), addr_ptr.wrapping_add(3) as *mut u8, copy);
        }
        *(addr_len_ptr as *mut u32) = need as u32;
    } else {
        // Filesystem path: sun_path = path bytes + NUL.
        let need = 2 + addr.len() + 1;
        let w = need.min(max_len);
        let copy = (w - 2).min(addr.len());
        if copy > 0 && crate::memory::space::validate_user_write_range(addr_ptr.wrapping_add(2), copy) {
            core::ptr::copy_nonoverlapping(addr.as_ptr(), addr_ptr.wrapping_add(2) as *mut u8, copy);
        }
        if w > 2 + copy && crate::memory::space::validate_user_write_range(addr_ptr.wrapping_add((2 + copy) as u64), 1) {
            *(addr_ptr.wrapping_add((2 + copy) as u64) as *mut u8) = 0;
        }
        *(addr_len_ptr as *mut u32) = need as u32;
    }
}

/// 49
pub fn sys_bind(fd: u64, addr: u64, len: u64) -> u64 {
    // Inet bind: parse sockaddr_in and record bound port
    if let Some(inet) = get_inet(fd as i32) {
        if addr == 0 || len < 2 {
            return EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(addr, 2) {
            return super::EFAULT;
        }
        let family = unsafe { *(addr as *const u16) };
        if family != AF_INET as u16 && family != AF_INET6 as u16 {
            return EINVAL;
        }
        // General parse: AF_INET or AF_INET6. Only the port is recorded -
        // the smoltcp listener binds at listen() - but the port itself is
        // reserved HERE, not lazily at listen (Linux inet_bind ->
        // inet_csk_get_port), so a second bind of the same port fails
        // EADDRINUSE and a bind-then-close releases it.
        if let Ok((_ip, port)) = parse_sockaddr_udp(addr, len) {
            if port != 0 && port < 1024 && !current_has_cap(crate::fs::perm::CAP_NET_BIND_SERVICE) {
                return super::EACCES;
            }
            let (reuse, netns) = {
                let g = inet.lock();
                if g.is_listener || g.bound_port.is_some() {
                    // Linux inet_bind: a second bind on an already-bound
                    // socket, or bind after listen, is EINVAL.
                    return EINVAL;
                }
                (g.reuse_addr, Arc::clone(&g.netns))
            };
            // Port 0 means "assign one now": Linux picks an ephemeral port
            // at bind time, so getsockname() reports it and it is held.
            let port = if port == 0 {
                match reserve_ephemeral_port(&netns) {
                    Some(p) => p,
                    None => return EADDRINUSE,
                }
            } else {
                if !tcp_port_reserve(&netns, port, reuse) {
                    return EADDRINUSE;
                }
                port
            };
            let mut g = inet.lock();
            g.bound_port = Some(port);
            g.reserved_port = Some(port);
            return 0;
        }
        return EINVAL;
    }
    if let Some(udp) = get_udp(fd as i32) {
        if addr == 0 || len < 2 {
            return EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(addr, 2) {
            return super::EFAULT;
        }
        let family = unsafe { *(addr as *const u16) };
        if family != AF_INET as u16 && family != AF_INET6 as u16 {
            return EINVAL;
        }
        if let Ok((ip, port)) = parse_sockaddr_udp(addr, len) {
            if port != 0 && port < 1024 && !current_has_cap(crate::fs::perm::CAP_NET_BIND_SERVICE) {
                return super::EACCES;
            }
            let (handle, icmp, netns) = {
                let u = udp.lock();
                (u.handle, u.icmp, Arc::clone(&u.netns))
            };
            let mut guard = crate::net::sockets_for(&netns);
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return super::ENOMEM,
            };
            if icmp {
                // Raw ICMP has no port space: sockaddr's port is the
                // echo identifier the receive filter binds to.
                if port == 0 {
                    return 0;
                }
                let sock = set.get_mut::<smoltcp::socket::icmp::Socket>(handle);
                return match sock.bind(smoltcp::socket::icmp::Endpoint::Ident(port)) {
                    Ok(()) => 0,
                    Err(_) => EINVAL,
                };
            }
            let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
            // Pin a concrete bind address (getsockname round-trips it).
            // An unspecified address keeps smoltcp's per-destination
            // source selection, exactly as before.
            let ep: IpListenEndpoint = if ip.is_unspecified() {
                port.into()
            } else {
                IpEndpoint::new(ip, port).into()
            };
            return match sock.bind(ep) {
                Ok(()) => 0,
                Err(_) => EINVAL,
            };
        }
        return EINVAL;
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => return ENOTSOCK,
    };
    if addr == 0 || len < 2 {
        return EINVAL;
    }
    let family = unsafe { *(addr as *const u16) };
    if family == AF_NETLINK as u16 {
        // Record the netlink port id and multicast group mask (N2). A
        // request with nl_pid 0 autobinds to the caller's
        // namespace-local pid, exactly like Linux; nl_groups is the
        // RTNLGRP mask (bit g-1 = group g) that `netlink_notify` fans
        // out to. A short address keeps the historic
        // accept-without-record (sizeof(sockaddr_nl) == 12).
        if len >= 12 && crate::memory::space::validate_user_read_range(addr, 12) {
            // SAFETY: addr..addr+12 was validated as a readable user
            // range; read_unaligned matches Linux's sockaddr_nl
            // handling (the caller's buffer has no alignment contract).
            let (req_pid, req_groups) = unsafe {
                let p = addr as *const u8;
                (
                    core::ptr::read_unaligned(p.add(4) as *const u32),
                    core::ptr::read_unaligned(p.add(8) as *const u32),
                )
            };
            let pid = if req_pid == 0 { netlink_reply_pid() } else { req_pid };
            {
                let mut s = sock.lock();
                s.nl_pid = pid;
                s.nl_groups = req_groups;
            }
            if req_groups != 0 {
                netlink_subscribe(&sock);
            }
        }
        return 0;
    }
    let key = match sockaddr_unix_addr(addr, len) {
        Some(k) => k,
        None => return EINVAL,
    };
    // Bind is the identity-establishing moment for a server socket:
    // capture the binder's cred so a future connecting client's
    // SO_PEERCRED reports the server, not itself.
    let binder_cred = crate::tasks::current_thread()
        .map(|t| {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.pid as u32, p.uid, p.gid)
        })
        .unwrap_or((0, 0, 0));
    // Reserve the address first, publishing the listening state only once
    // the reservation is ours. Lock order is LISTENERS -> SockInner (no
    // path takes them the other way: connect/has_listener drop the map
    // guard before locking the socket).
    let mut l = LISTENERS.lock();
    if l.get(&key).map_or(false, |w| w.upgrade().is_some()) {
        // Abstract-name (and filesystem-path) bind already exists:
        // Linux returns EADDRINUSE instead of silently overwriting.
        return EADDRINUSE;
    }
    {
        let mut s = sock.lock();
        if !matches!(s.kind, SockKind::Unbound) {
            return EINVAL;
        }
        s.own_cred = Some(binder_cred);
        s.local_addr = Some(key.clone());
        s.kind = SockKind::Listening {
            addr: key.clone(),
            backlog: 16,
            pending: VecDeque::new(),
        };
    }
    // Weak: the fd table owns the socket; closing it releases the name.
    l.insert(key, Arc::downgrade(&sock));
    drop(l);
    0
}

/// 50
pub fn sys_listen(fd: u64, backlog: i32) -> u64 {
    if let Some(inet) = get_inet(fd as i32) {
        // Lock order: SOCKETS before InetInner. Copy what is needed out of the
        // inner first, then drop it, then take SOCKETS (the old code held the
        // two in the opposite order from accept4, which is a cross-core
        // deadlock).
        let (is_listener, port_opt, reuse_addr, handle, netns, mut reserved) = {
            let inner = inet.lock();
            (
                inner.is_listener,
                inner.bound_port,
                inner.reuse_addr,
                inner.handle,
                Arc::clone(&inner.netns),
                inner.reserved_port,
            )
        };
        // nginx calls listen(2) twice on the same fd; the second call must
        // succeed and just update the backlog.
        if is_listener {
            inet.lock().backlog = backlog.clamp(1, 128) as usize;
            return 0;
        }
        let port = match port_opt {
            Some(p) => p,
            None => match reserve_ephemeral_port(&netns) {
                Some(p) => {
                    let mut g = inet.lock();
                    g.bound_port = Some(p);
                    g.reserved_port = Some(p);
                    reserved = Some(p);
                    p
                }
                None => return super::EADDRINUSE,
            },
        };
        // bind() already reserved this socket's port. A listen() without a
        // prior bind reserves now, so a concurrent bind of the same port
        // cannot claim it between here and smoltcp's listen below.
        if reserved != Some(port) {
            if !tcp_port_reserve(&netns, port, reuse_addr) {
                return super::EADDRINUSE;
            }
            inet.lock().reserved_port = Some(port);
        }

        // One socket per queued connection is what lets smoltcp keep
        // accepting while earlier connections wait for accept4. 16 spares is
        // ~7.5 MiB of rx/tx buffers at 256 KiB per direction, so the
        // zero-filled buffers are allocated BEFORE taking SOCKETS: holding
        // the socket lock across that memset stalled every other socket
        // syscall and poll().
        let pool_size = (backlog.clamp(1, 128) as usize).clamp(1, 16);
        let mut spare_socks: Vec<TcpSocket<'static>> = Vec::new();
        for _ in 1..pool_size {
            let rx = SocketBuffer::new(alloc::vec![0u8; TCP_BUF_LEN]);
            let tx = SocketBuffer::new(alloc::vec![0u8; TCP_BUF_LEN]);
            let mut spare = TcpSocket::new(rx, tx);
            spare.set_tsval_generator(Some(tcp_tsval));
            spare_socks.push(spare);
        }
        let mut spares: Vec<SocketHandle> = Vec::new();
        {
            let mut sockets_guard = match crate::net::sockets_for(&netns) {
                guard if guard.is_some() => guard,
                _ => return super::ENOMEM,
            };
            let sockets = sockets_guard.as_mut().unwrap();
            let sock = sockets.get_mut::<TcpSocket>(handle);
            if sock.listen(port).is_err() {
                // SO_REUSEADDR/SO_REUSEPORT: allow binding a port that a
                // previous (possibly still-lingering) socket holds — the
                // server-restart case. Without reuse_addr we report EADDRINUSE.
                if !reuse_addr {
                    return super::EADDRINUSE;
                }
            }
            for mut spare in spare_socks {
                if spare.listen(port).is_err() {
                    break;
                }
                spares.push(sockets.add(spare));
            }
        }
        {
            let mut inner = inet.lock();
            inner.is_listener = true;
            inner.backlog = backlog.clamp(1, 128) as usize;
            inner.spares = spares;
        }
        return 0;
    }
    if get_udp(fd as i32).is_some() {
        return EOPNOTSUPP;
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => return ENOTSOCK,
    };
    let mut s = sock.lock();
    match &mut s.kind {
        SockKind::Listening { backlog: b, .. } => {
            *b = backlog.clamp(1, 128) as usize;
            0
        }
        _ => EOPNOTSUPP,
    }
}

/// 42
#[allow(unused_assignments)]
pub fn sys_connect(fd: u64, addr: u64, len: u64) -> u64 {
    // TEMP-DIAG (ffspin): rate-limited connect trace; REMOVE after diagnosis.
    #[cfg(feature = "trace_syscalls")]
    {
        let cpid = crate::tasks::get_current_pid();
        if cpid == 5 || cpid == 8 || cpid == 10 {
            use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Relaxed);
            if n < 40 {
                let mut preview = alloc::string::String::new();
                if addr != 0 && len >= 2 && crate::memory::space::validate_user_read_range(addr, len.min(48) as usize) {
                    let fam = unsafe { *(addr as *const u16) };
                    let raw = unsafe { core::slice::from_raw_parts((addr + 2) as *const u8, (len.min(48) - 2) as usize) };
                    preview = alloc::format!("fam={} path={:?}", fam, alloc::string::String::from_utf8_lossy(raw));
                }
                crate::dprintln!("[ffconnect] n={} pid={} fd={} len={} {}", n, cpid, fd, len, preview);
            }
        }
    }
    if let Some(udp) = get_udp(fd as i32) {
        if addr == 0 || len < 2 {
            return EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(addr, 2) {
            return super::EFAULT;
        }
        let family = unsafe { *(addr as *const u16) };
        if family == 0 {
            // AF_UNSPEC: disconnect
            *udp.lock().peer.lock() = None;
            return 0;
        }
        let (ip, port) = match parse_sockaddr_udp(addr, len) {
            Ok(v) => v,
            Err(e) => return e,
        };
        *udp.lock().peer.lock() = Some((ip, port));
        return 0;
    }

    // Try Inet first
    if let Some(inet) = get_inet(fd as i32) {
        let (ip, port) = match parse_sockaddr_udp(addr, len) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let (handle, nonblock, netns) = {
            let inner = inet.lock();
            (inner.handle, inner.nonblock, Arc::clone(&inner.netns))
        };
        let local_port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let local_port = if local_port == 0 { 49152 } else { local_port };
        let remote = IpEndpoint::new(ip, port);
        // Loopback destination: pin the loopback source. smoltcp 0.11 v4
        // source selection is first-address-wins and dst-blind, so an
        // unspecified local endpoint would pick eth0's 10.0.2.15 and the
        // peer's loopback replies would head for the wire (same for ::1).
        let local_ep: IpListenEndpoint = match ip {
            IpAddress::Ipv4(ipv4) if ipv4.is_loopback() => {
                IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)), local_port).into()
            }
            IpAddress::Ipv6(ipv6) => match ipv6_source_for(ipv6, &netns) {
                Some(src) => IpEndpoint::new(IpAddress::Ipv6(src), local_port).into(),
                None => local_port.into(),
            },
            _ => local_port.into(),
        };

        // Initiate connection if not already connecting/connected
        let mut initiated = false;
        {
            let mut net_guard = crate::net::iface_for(&netns);
            let iface = match net_guard.as_mut() {
                Some(i) => i,
                None => return ECONNREFUSED,
            };
            let mut sockets_guard = crate::net::sockets_for(&netns);
            let sockets = match sockets_guard.as_mut() {
                Some(s) => s,
                None => return ECONNREFUSED,
            };
            let sock = sockets.get_mut::<TcpSocket>(handle);
            match sock.state() {
                smoltcp::socket::tcp::State::Closed => {
                    match sock.connect(iface.context(), remote, local_ep) {
                        Ok(()) => {
                            initiated = true;
                        }
                        Err(_) => return EINVAL,
                    }
                }
                smoltcp::socket::tcp::State::SynSent => {
                    if nonblock {
                        return EALREADY;
                    }
                }
                smoltcp::socket::tcp::State::Established => {
                    return 0;
                }
                _ => return EINVAL,
            }
        }
        if initiated {
            crate::net::poll_ns(&netns);
        }

        if nonblock {
            return EINPROGRESS;
        }

        // Blocking wait until Established or Closed
        loop {
            crate::net::poll_ns(&netns);
            let state = {
                let mut sockets_guard = crate::net::sockets_for(&netns);
                let sockets = match sockets_guard.as_mut() {
                    Some(s) => s,
                    None => return ECONNREFUSED,
                };
                let sock = sockets.get_mut::<TcpSocket>(handle);
                sock.state()
            };
            match state {
                smoltcp::socket::tcp::State::Established => return 0,
                smoltcp::socket::tcp::State::Closed | smoltcp::socket::tcp::State::TimeWait => return ECONNREFUSED,
                _ => {}
            }
            block_current_thread(PendingBlock::PipeWait);
        }
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => return ENOTSOCK,
    };
    let key = match sockaddr_unix_addr(addr, len) {
        Some(k) => k,
        None => return EINVAL,
    };
    let listener = match listener_at(&key) {
        Some(l) => l,
        None => {
            // key[0] == 0 marks the abstract namespace: a connect to a
            // never-bound (or closed) abstract name is ECONNREFUSED. For a
            // filesystem path key, the path does not exist -> ENOENT.
            if key.first() == Some(&0) {
                return ECONNREFUSED;
            }
            return ENOENT;
        }
    };

    let client_cred = crate::tasks::current_thread()
        .map(|t| {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.pid as u32, p.uid, p.gid)
        })
        .unwrap_or((0, 0, 0));

    let stream = Arc::new(UnixStream::new());
    let mut dbus_log_pid: Option<u32> = None;
    // Installed as the client end's peer_cred below: the *listener's*
    // cred (captured at its bind), never `client_cred`.
    let mut listener_cred: (u32, u32, u32) = (0, 0, 0);
    let mut listener_local_addr: Vec<u8> = Vec::new();
    // Capture the client's own bound address (if any) before we overwrite the
    // socket kind; it becomes the peer address seen by the accepted socket.
    let client_local_addr = {
        let s = sock.lock();
        s.local_addr.clone()
    };
    {
        let mut l = listener.lock();
        listener_cred = l.own_cred.unwrap_or((0, 0, 0));
        listener_local_addr = l.local_addr.clone().unwrap_or_default();
        match &mut l.kind {
            SockKind::Listening { pending, backlog, addr: laddr, .. } => {
                if pending.len() >= *backlog {
                    return ECONNREFUSED;
                }
                pending.push_back((stream.clone(), 0, client_cred, client_local_addr));
                // dbus path matching: check the listener's address key for "bus"
                if laddr.windows(3).any(|w| w == b"bus") {
                    dbus_log_pid = Some(client_cred.0);
                }
            }
            _ => return ECONNREFUSED,
        }
        l.edge_gen += 1;
    }
    if let Some(pid) = dbus_log_pid {
        crate::dprintln!("[dbus-connect] pid={} fd={}", pid, fd);
    }
    crate::tasks::wake_pipe_waiters();

    {
        let mut s = sock.lock();
        // The peer (listener) address is what we connected to. The client's
        // own local address is whatever it was bound to before (None = unnamed).
        s.peer_addr = Some(listener_local_addr);
        // Client end's peer is the server: install the listener's cred
        // captured at its bind (read under the listener lock above, so no
        // nested sock -> listener lock here).
        s.peer_cred = Some(listener_cred);
        s.kind = SockKind::Connected(stream, 0);
    }
    0
}

/// Record the close-on-exec flag for a newly allocated fd (parallel to
/// `Process::fd_cloexec`). `alloc_fd_for_vnode` already pushed a matching
/// `false` entry, so the index is guaranteed to exist.
fn set_fd_cloexec(fd: usize, val: bool) {
    if let Some(t) = crate::tasks::current_thread() {
        let proc_tmp = t.lock().process.clone(); let mut p = proc_tmp.lock();
        if fd < p.files.lock().fd_cloexec.len() {
            p.files.lock().fd_cloexec[fd] = val;
        }
    }
}

/// 43 / 288 (accept4)
pub fn sys_accept4(fd: u64, addr: u64, addr_len_ptr: u64, flags: u64) -> u64 {
    // TEMP-DIAG (ffspin): result trace wraps the inner impl below.
    if crate::tasks::get_current_pid() == 8 {
        let r = sys_accept4_inner(fd, addr, addr_len_ptr, flags);
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 40 {
            crate::dprintln!("[ffaccept-ret] n={} fd={} -> {}", n, fd, r);
        }
        return r;
    }
    sys_accept4_inner(fd, addr, addr_len_ptr, flags)
}

fn sys_accept4_inner(fd: u64, addr: u64, addr_len_ptr: u64, flags: u64) -> u64 {
    let (ap, at) = crate::tasks::current_thread().map(|t| (crate::tasks::thread_process(&t).lock().pid, t.lock().id)).unwrap_or((0, 0));
    // TEMP-DIAG (ffspin): rate-limited accept trace; REMOVE after diagnosis.
    if ap == 8 {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 40 {
            crate::dprintln!("[ffaccept] n={} fd={} tid={}", n, fd, at);
        }
    }
    if let Some(inet) = get_inet(fd as i32) {
        let is_listener = inet.lock().is_listener;
        if !is_listener {
            return EINVAL;
        }
        let port = inet.lock().bound_port.unwrap_or(0);
        let netns = inet_netns(&inet);
        loop {
            crate::net::poll_ns(&netns);

            // Snapshot the listener pool. 1 + 16 is the maximum `sys_listen`
            // can create; a fixed array keeps the readiness/accept path free of
            // heap allocation.
            let mut pool = [inet.lock().handle; 17];
            let pool_len = {
                let inner = inet.lock();
                pool[0] = inner.handle;
                let mut n = 1;
                for &h in inner.spares.iter() {
                    if n == pool.len() {
                        break;
                    }
                    pool[n] = h;
                    n += 1;
                }
                n
            };

            let mut accept_res: Option<(SocketHandle, Option<IpEndpoint>, SocketHandle)> = None;
            // Phase 1: locate a connected socket in the pool under SOCKETS.
            let candidate = {
                let mut sockets_guard = match crate::net::sockets_for(&netns) {
                    guard if guard.is_some() => guard,
                    _ => return super::ENOMEM,
                };
                let sockets = sockets_guard.as_mut().unwrap();

                // The pool is what makes this work: a socket that has finished
                // its handshake has a 4-tuple and no longer accepts other SYNs,
                // so smoltcp queues new connections on the next listening cue.
                // The snapshot can be stale across the lock handoff (another
                // accept swaps a handle out; its client fd closes; Drop removes
                // the socket). get_mut panics on a removed handle, so re-check
                // membership under SOCKETS -> InetInner first. Removal needs
                // SOCKETS, which we hold, so the check stays valid.
                let mut found = None;
                for &handle in pool.iter().take(pool_len) {
                    let member = {
                        let inner = inet.lock();
                        inner.handle == handle || inner.spares.iter().any(|h| *h == handle)
                    };
                    if !member {
                        continue;
                    }
                    let sock = sockets.get_mut::<TcpSocket>(handle);
                    let is_connected = sock.state() == smoltcp::socket::tcp::State::Established
                        || (sock.is_active()
                            && sock.state() != smoltcp::socket::tcp::State::Listen
                            && sock.state() != smoltcp::socket::tcp::State::SynReceived);
                    if !is_connected {
                        continue;
                    }
                    found = Some((handle, sock.remote_endpoint()));
                    break;
                }
                found
            };

            if let Some((client_handle, remote_opt)) = candidate {
                // Refill the freed slot with a fresh listener so the pool
                // never shrinks below the size sys_listen created. The
                // 512 KiB of zero-filled buffers is built OUTSIDE SOCKETS:
                // the old in-lock refill stalled every other socket syscall.
                let rx = SocketBuffer::new(alloc::vec![0u8; TCP_BUF_LEN]);
                let tx = SocketBuffer::new(alloc::vec![0u8; TCP_BUF_LEN]);
                let mut new_listener = TcpSocket::new(rx, tx);
                new_listener.set_tsval_generator(Some(tcp_tsval));
                let _ = new_listener.listen(port);

                // Phase 2: re-verify the candidate is still a connected
                // pool member, then swap+publish under SOCKETS. The
                // re-scan replaces the single-lock atomicity: a concurrent
                // accept that already swapped this handle out is visible
                // here, so one established socket is never accepted twice.
                let mut sockets_guard = match crate::net::sockets_for(&netns) {
                    guard if guard.is_some() => guard,
                    _ => return super::ENOMEM,
                };
                let sockets = sockets_guard.as_mut().unwrap();
                let still_member = {
                    let inner = inet.lock();
                    inner.handle == client_handle
                        || inner.spares.iter().any(|h| *h == client_handle)
                };
                // Short-circuit: get_mut panics on a handle that is no
                // longer in the set, and only a member handle is guaranteed
                // present (the owning InetInner is alive under our Arc).
                let still_connected = still_member
                    && {
                        let sock = sockets.get_mut::<TcpSocket>(client_handle);
                        sock.state() == smoltcp::socket::tcp::State::Established
                            || (sock.is_active()
                                && sock.state() != smoltcp::socket::tcp::State::Listen
                                && sock.state() != smoltcp::socket::tcp::State::SynReceived)
                    };
                if still_member && still_connected {
                    let new_handle = sockets.add(new_listener);

                    // Publish the swap while SOCKETS is still held, so a
                    // concurrent accept cannot pick the same established
                    // socket twice. Lock order is SOCKETS -> InetInner.
                    {
                        let mut inner = inet.lock();
                        inner.ready_cache &= !EPOLLIN;
                        if inner.handle == client_handle {
                            inner.handle = new_handle;
                        } else if let Some(slot) =
                            inner.spares.iter_mut().find(|h| **h == client_handle)
                        {
                            *slot = new_handle;
                        }
                    }
                    accept_res = Some((client_handle, remote_opt, new_handle));
                }
            }

            if let Some((client_handle, remote_opt, _replacement)) = accept_res {
                // Peer address in the listener's family form (native
                // sockaddr_in6 for AF_INET6 listeners; the helper validates
                // the user memory itself).
                // The accepted socket belongs to the listener's network
                // namespace, not the caller's: accept() must not migrate a
                // socket between namespaces (Linux semantics).
                let (fam, listener_netns) = {
                    let g = inet.lock();
                    (g.family, Arc::clone(&g.netns))
                };
                if addr != 0 && addr_len_ptr != 0 {
                    let remote_ep =
                        remote_opt.unwrap_or_else(|| IpEndpoint::new(unspec_addr(fam), 0));
                    let _ = write_inet_sockaddr(addr, addr_len_ptr, fam, remote_ep);
                }

                let client_inner = InetInner {
                    handle: client_handle,
                    spares: Vec::new(),
                    nonblock: flags & SOCK_NONBLOCK != 0,
                    bound_port: Some(port),
                    reserved_port: None,
                    is_listener: false,
                    backlog: 0,
                    reuse_addr: false,
                    shut_rd: false,
                    shut_wr: false,
                    rd_drain: 0,
                    ever_active: false,
                    saw_graceful_fin: false,
                    ready_cache: 0,
                    in_gen: 0,
                    out_gen: 0,
                    rcvtimeo_us: 0,
                    sndtimeo_us: 0,
                    family: fam,
                    netns: listener_netns,
                    opts: SockOpts::new(),
                };
                let cloexec = flags & SOCK_CLOEXEC != 0;
                match super::epoll::alloc_fd_for_vnode(
                    VNode::InetSocket(Arc::new(SpinLock::new(client_inner))),
                    if flags & SOCK_NONBLOCK != 0 { 0x800 } else { 0 },
                ) {
                    Ok((_, nfd)) => {
                        set_fd_cloexec(nfd as usize, cloexec);
                        super::epoll::note_accept_drained(fd as i32);
                        return nfd as u64;
                    }
                    Err(e) => return e,
                }
            }

            if flags & SOCK_NONBLOCK != 0 || inet.lock().nonblock {
                return EAGAIN;
            }
            block_current_thread(PendingBlock::PipeWait);
        }
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => return ENOTSOCK,
    };
    loop {
        {
            let lpath = match &sock.lock().kind {
                SockKind::Listening { addr, .. } => {
                    if addr.is_empty() {
                        alloc::string::String::from("empty")
                    } else if addr[0] == 0 {
                        alloc::format!("abstract({:?})", &addr[1..])
                    } else {
                        alloc::string::String::from_utf8_lossy(addr).into_owned()
                    }
                }
                _ => alloc::string::String::from("?"),
            };
            let _ = lpath;
            let mut s = sock.lock();
            let listener_own_cred = s.own_cred;
            if let SockKind::Listening { pending, addr: laddr, .. } = &mut s.kind {
                if let Some((stream, client_end, peer_cred, client_addr)) = pending.pop_front() {
                    let listener_addr = laddr.clone();
                    drop(s);
                    super::epoll::note_accept_drained(fd as i32);
                    // Build the accepted socket's inner, recording both its own
                    // address (the listener's) and the peer's (the client's).
                    let inner = SockInner {
                        kind: SockKind::Connected(stream, client_end ^ 1),
                        nonblock: flags & SOCK_NONBLOCK != 0,
                        sock_type: SOCK_STREAM as u16,
                        is_netlink: false,
                        netlink_proto: 0,
                        nl_pid: 0,
                        nl_groups: 0,
                        netns: None,
                        netlink_rx: VecDeque::new(),
                        peer_cred: Some(peer_cred),
                        own_cred: listener_own_cred,
                        local_addr: Some(listener_addr),
                        peer_addr: client_addr,
                        edge_gen: 0,
                        rcvtimeo_us: 0,
                        sndtimeo_us: 0,
                        opts: SockOpts::new(),
                    };
                    // Write the peer address if the caller requested it.
                    if addr != 0 && addr_len_ptr != 0 {
                        if crate::memory::space::validate_user_write_range(addr_len_ptr, 4) {
                            let max_len = unsafe { *(addr_len_ptr as *const u32) } as usize;
                            if max_len >= 2 && crate::memory::space::validate_user_write_range(addr, 2) {
                                unsafe {
                                    write_unix_sockaddr(addr, max_len, inner.peer_addr.as_deref(), addr_len_ptr);
                                }
                            }
                        }
                    }
                    let cloexec = flags & SOCK_CLOEXEC != 0;
                    let of_flags = if flags & SOCK_NONBLOCK != 0 { 0x800 } else { 0 };
                    match super::epoll::alloc_fd_for_vnode(
                        VNode::UnixSocket(Arc::new(SpinLock::new(inner))),
                        of_flags,
                    ) {
                        Ok((_, nfd)) => {
                            set_fd_cloexec(nfd as usize, cloexec);
                            return nfd as u64;
                        }
                        Err(e) => return e,
                    }
                }
            } else {
                return EINVAL;
            }
        }
        // ponytail: honor the listener's own O_NONBLOCK (fcntl), not just accept4 flags.
        if flags & SOCK_NONBLOCK != 0 || sock.lock().nonblock {
            return EAGAIN;
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}

/// 44
/// `nlmsg_pid` to stamp on kernel netlink replies.
///
/// This is the *sender's* port id, which callers bind to their own pid and
/// verify on receive. Because a caller may run in a PID namespace
/// (`bwrap --unshare-all` includes `CLONE_NEWPID`), `getpid()` returns the
/// namespace-local pid, not the global kernel pid, so translate through pidns.
fn netlink_reply_pid() -> u32 {
    crate::tasks::current_thread()
        .map(|t| {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            p.namespaces
                .pidns
                .to_local(p.pid as u64)
                .unwrap_or(p.pid as u32)
        })
        .unwrap_or(0)
}

/// Append a netlink attribute (header + payload, 4-byte aligned) to `out`.
fn nl_attr(out: &mut alloc::vec::Vec<u8>, attr_type: u16, payload: &[u8]) {
    let len = (4 + payload.len()) as u16;
    out.extend_from_slice(&len.to_ne_bytes());
    out.extend_from_slice(&attr_type.to_ne_bytes());
    out.extend_from_slice(payload);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Build an RTM_NEWLINK message for one interface (ifinfomsg + attrs).
fn build_newlink(
    seq: u32,
    pid: u32,
    index: i32,
    flags: u32,
    ifi_type: u16,
    name: &str,
    mtu: u32,
    mac: Option<[u8; 6]>,
) -> alloc::vec::Vec<u8> {
    let mut attrs: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut name_nul = name.as_bytes().to_vec();
    name_nul.push(0);
    nl_attr(&mut attrs, 3, &name_nul); // IFLA_IFNAME
    nl_attr(&mut attrs, 4, &mtu.to_ne_bytes()); // IFLA_MTU
    nl_attr(&mut attrs, 16, &[6u8]); // IFLA_OPERSTATE = IF_OPER_UP
    if let Some(mac) = mac {
        nl_attr(&mut attrs, 1, &mac); // IFLA_ADDRESS
        if ifi_type == 1 {
            // Ethernet broadcast address (ARPHRD_ETHER only).
            nl_attr(&mut attrs, 2, &[0xffu8; 6]); // IFLA_BROADCAST
        }
    }
    let total = 32 + attrs.len();
    let mut m = alloc::vec![0u8; total];
    m[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    m[4..6].copy_from_slice(&16u16.to_ne_bytes()); // RTM_NEWLINK
    m[6..8].copy_from_slice(&2u16.to_ne_bytes()); // NLM_F_MULTI
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m[12..16].copy_from_slice(&pid.to_ne_bytes());
    // ifinfomsg @16: family=0 (AF_UNSPEC), pad, type, index, flags, change.
    m[18..20].copy_from_slice(&ifi_type.to_ne_bytes());
    m[20..24].copy_from_slice(&index.to_ne_bytes());
    m[24..28].copy_from_slice(&flags.to_ne_bytes());
    m[28..32].copy_from_slice(&flags.to_ne_bytes());
    m[32..].copy_from_slice(&attrs);
    m
}

/// Build an RTM_NEWADDR message for one interface address (ifaddrmsg +
/// attrs). `family` is AF_INET (2) or AF_INET6 (10); `addr` holds the
/// address in its leading bytes (4 for v4, 16 for v6, zero-padded).
fn build_newaddr(
    seq: u32,
    pid: u32,
    family: u8,
    prefixlen: u8,
    scope: u8,
    index: i32,
    addr: [u8; 16],
) -> alloc::vec::Vec<u8> {
    let alen = if family == 10 { 16 } else { 4 };
    let mut attrs: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    nl_attr(&mut attrs, 1, &addr[..alen]); // IFA_ADDRESS
    nl_attr(&mut attrs, 2, &addr[..alen]); // IFA_LOCAL
    let total = 24 + attrs.len();
    let mut m = alloc::vec![0u8; total];
    m[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    m[4..6].copy_from_slice(&20u16.to_ne_bytes()); // RTM_NEWADDR
    m[6..8].copy_from_slice(&2u16.to_ne_bytes()); // NLM_F_MULTI
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m[12..16].copy_from_slice(&pid.to_ne_bytes());
    // ifaddrmsg @16: family, prefixlen, flags=0, scope, index.
    m[16] = family;
    m[17] = prefixlen;
    m[19] = scope;
    m[20..24].copy_from_slice(&index.to_ne_bytes());
    m[24..].copy_from_slice(&attrs);
    m
}

/// Build an RTM_NEWROUTE reply for one destination (rtmsg + attrs):
/// RTA_DST, optional RTA_GATEWAY, RTA_OIF, RTA_PREFSRC. glibc's
/// getaddrinfo source selection (AF_UNSPEC) waits for this reply;
/// ACK-only made UNSPEC fail EAI_AGAIN (dnsprobe2 discriminator).
fn build_newroute(
    seq: u32,
    pid: u32,
    dst: [u8; 4],
    prefsrc: [u8; 4],
    gateway: Option<[u8; 4]>,
    oif: u32,
    scope: u8,
) -> alloc::vec::Vec<u8> {
    let mut attrs: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    nl_attr(&mut attrs, 1, &dst); // RTA_DST
    if let Some(g) = gateway {
        nl_attr(&mut attrs, 5, &g); // RTA_GATEWAY
    }
    nl_attr(&mut attrs, 4, &oif.to_ne_bytes()); // RTA_OIF
    nl_attr(&mut attrs, 7, &prefsrc); // RTA_PREFSRC
    let total = 16 + 12 + attrs.len();
    let mut m = alloc::vec![0u8; total];
    m[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    m[4..6].copy_from_slice(&24u16.to_ne_bytes()); // RTM_NEWROUTE
    m[6..8].copy_from_slice(&2u16.to_ne_bytes()); // NLM_F_MULTI
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m[12..16].copy_from_slice(&pid.to_ne_bytes());
    // rtmsg @16: family, dst_len, src_len, tos, table=254(main),
    // protocol=3(static), scope, type=1(unicast), flags(u32)=0.
    m[16] = 2;
    m[17] = 32;
    m[20] = 254;
    m[21] = 3;
    m[22] = scope;
    m[23] = 1;
    m[28..].copy_from_slice(&attrs);
    m
}

/// IPv6 twin of [`build_newroute`]: same rtmsg + attribute layout with
/// 16-byte RTA_DST/RTA_GATEWAY/RTA_PREFSRC. `prefix_len == 0` is the
/// default route and omits RTA_DST, exactly like Linux's `::/0` entry.
fn build_newroute_v6(
    seq: u32,
    pid: u32,
    dst: [u8; 16],
    prefix_len: u8,
    prefsrc: [u8; 16],
    gateway: Option<[u8; 16]>,
    oif: u32,
    scope: u8,
) -> alloc::vec::Vec<u8> {
    let mut attrs: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if prefix_len != 0 {
        nl_attr(&mut attrs, 1, &dst); // RTA_DST
    }
    if let Some(g) = gateway {
        nl_attr(&mut attrs, 5, &g); // RTA_GATEWAY
    }
    nl_attr(&mut attrs, 4, &oif.to_ne_bytes()); // RTA_OIF
    nl_attr(&mut attrs, 7, &prefsrc); // RTA_PREFSRC
    let total = 16 + 12 + attrs.len();
    let mut m = alloc::vec![0u8; total];
    m[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    m[4..6].copy_from_slice(&24u16.to_ne_bytes()); // RTM_NEWROUTE
    m[6..8].copy_from_slice(&2u16.to_ne_bytes()); // NLM_F_MULTI
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m[12..16].copy_from_slice(&pid.to_ne_bytes());
    // rtmsg @16: family=AF_INET6(10), dst_len, src_len=0, tos=0,
    // table=254(main), protocol=3(static), scope, type=1(unicast).
    m[16] = 10;
    m[17] = prefix_len;
    m[20] = 254;
    m[21] = 3;
    m[22] = scope;
    m[23] = 1;
    m[28..].copy_from_slice(&attrs);
    m
}

/// Interface ioctls on socket fds (SIOCGIF* family, numbers from
/// <linux/sockios.h>): `lo` (index 1) exists in every netns; `eth0`
/// (index 2, the root ns's virtio-net) only in the root netns.
/// Returns None when `fd` is not a socket or `cmd` is not an interface
/// ioctl (caller falls through to ENOTTY). bwrap's loopback setup
/// starts with SIOCGIFINDEX("lo") — ENOTTY there was fatal.
pub fn interface_ioctl(fd: i32, cmd: u64, argp: u64) -> Option<u64> {
    if get_sock(fd).is_none() && get_inet(fd).is_none() && get_udp(fd).is_none() {
        return None;
    }
    let netns = crate::net::current_netns()?;
    let is_root = netns.is_root;

    struct IfInfo {
        index: i32,
        flags: u32,
        mtu: i32,
        addr: [u8; 4],
        netmask: [u8; 4],
        hw_type: u16,
    }
    let resolve = |name: &str| -> Option<IfInfo> {
        match name {
            "lo" => Some(IfInfo {
                index: 1,
                flags: netns.lo_flags.load(core::sync::atomic::Ordering::Relaxed),
                mtu: 65536,
                addr: [127, 0, 0, 1],
                netmask: [255, 0, 0, 0],
                hw_type: 772, // ARPHRD_LOOPBACK
            }),
            "eth0" if is_root => Some(IfInfo {
                index: 2,
                flags: 0x1043, // UP|BROADCAST|RUNNING|MULTICAST
                mtu: 1500,
                addr: [10, 0, 2, 15],
                netmask: [255, 255, 255, 0],
                hw_type: 1, // ARPHRD_ETHER (no MAC accessor yet: zero addr)
            }),
            _ => None,
        }
    };
    // struct ifreq is 32 bytes: name[16] @0, union @16.
    if !crate::memory::space::validate_user_read_range(argp, 32)
        || !crate::memory::space::validate_user_write_range(argp, 32)
    {
        return Some(super::EFAULT);
    }
    let read_name = || -> Option<alloc::string::String> {
        let bytes = unsafe { core::slice::from_raw_parts(argp as *const u8, 16) };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(16);
        alloc::string::String::from_utf8(bytes[..end].to_vec()).ok()
    };
    let write_sockaddr_in = |off: u64, addr: [u8; 4]| unsafe {
        let p = argp.wrapping_add(off) as *mut u8;
        core::ptr::write_bytes(p, 0, 16);
        *(p as *mut u16) = 2; // AF_INET
        core::ptr::copy_nonoverlapping(addr.as_ptr(), p.add(4), 4);
    };

    match cmd {
        0x8933 => {
            // SIOCGIFINDEX
            let name = read_name()?;
            match resolve(&name) {
                Some(i) => {
                    unsafe { *(argp.wrapping_add(16) as *mut i32) = i.index };
                    Some(0)
                }
                None => Some(super::ENODEV),
            }
        }
        0x8910 => {
            // SIOCGIFNAME
            let index = unsafe { *(argp.wrapping_add(16) as *const i32) };
            let name = match index {
                1 => "lo",
                2 if is_root => "eth0",
                _ => return Some(super::ENODEV),
            };
            unsafe {
                let p = argp as *mut u8;
                core::ptr::write_bytes(p, 0, 16);
                core::ptr::copy_nonoverlapping(name.as_ptr(), p, name.len());
            }
            Some(0)
        }
        0x8913 => {
            // SIOCGIFFLAGS
            let name = read_name()?;
            match resolve(&name) {
                Some(i) => {
                    unsafe { *(argp.wrapping_add(16) as *mut u16) = i.flags as u16 };
                    Some(0)
                }
                None => Some(super::ENODEV),
            }
        }
        0x8914 => {
            // SIOCSIFFLAGS
            if !current_has_cap(crate::fs::perm::CAP_NET_ADMIN) {
                return Some(super::EPERM);
            }
            let name = read_name()?;
            match resolve(&name) {
                Some(_) => {
                    let flags = unsafe { *(argp.wrapping_add(16) as *const u16) } as u32;
                    if name == "lo" {
                        let old = netns
                            .lo_flags
                            .swap(flags, core::sync::atomic::Ordering::Relaxed);
                        // N2: a real state change - multicast RTM_NEWLINK
                        // to this namespace's RTNLGRP_LINK subscribers
                        // (no locks are held here; the delivery path takes
                        // its own).
                        if old != flags {
                            netlink_notify_link(&netns, flags);
                        }
                    }
                    Some(0)
                }
                None => Some(super::ENODEV),
            }
        }
        0x8915 => {
            // SIOCGIFADDR
            let name = read_name()?;
            match resolve(&name) {
                Some(i) => {
                    write_sockaddr_in(16, i.addr);
                    Some(0)
                }
                None => Some(super::ENODEV),
            }
        }
        0x8916 => {
            // SIOCSIFADDR (accepted, recorded nowhere — v1)
            if !current_has_cap(crate::fs::perm::CAP_NET_ADMIN) {
                return Some(super::EPERM);
            }
            let name = read_name()?;
            if resolve(&name).is_some() {
                Some(0)
            } else {
                Some(super::ENODEV)
            }
        }
        0x891b => {
            // SIOCGIFNETMASK
            let name = read_name()?;
            match resolve(&name) {
                Some(i) => {
                    write_sockaddr_in(16, i.netmask);
                    Some(0)
                }
                None => Some(super::ENODEV),
            }
        }
        0x8921 => {
            // SIOCGIFMTU
            let name = read_name()?;
            match resolve(&name) {
                Some(i) => {
                    unsafe { *(argp.wrapping_add(16) as *mut i32) = i.mtu };
                    Some(0)
                }
                None => Some(super::ENODEV),
            }
        }
        0x8927 => {
            // SIOCGIFHWADDR
            let name = read_name()?;
            match resolve(&name) {
                Some(i) => unsafe {
                    let p = argp.wrapping_add(16) as *mut u8;
                    core::ptr::write_bytes(p, 0, 16);
                    *(p as *mut u16) = i.hw_type;
                },
                None => return Some(super::ENODEV),
            }
            Some(0)
        }
        _ => None,
    }
}

/// Route a NETLINK_ROUTE (proto 0) send payload: dump enumeration
/// (GETLINK/GETADDR) and ACK replies queued on the socket. Shared by
/// sys_sendto and sys_sendmsg — bwrap's rtnl helpers use sendmsg, and
/// without this branch they got EPIPE and fell back to failing ioctls.
fn netlink_route_send(sock: &Arc<SpinLock<SockInner>>, data: &[u8]) {
    #[cfg(feature = "diag")]
    if data.len() >= 16 {
        let mut ty = [0u8; 2];
        ty.copy_from_slice(&data[4..6]);
        let msg_type = u16::from_ne_bytes(ty);
        let mut fl = [0u8; 2];
        fl.copy_from_slice(&data[6..8]);
        let flags = u16::from_ne_bytes(fl);
        crate::dprintln!(
            "[nl-send] type={} flags={:#x} sock={:#x} qlen={}",
            msg_type, flags, alloc::sync::Arc::as_ptr(sock) as u64,
            sock.lock().netlink_rx.len()
        );
    }
    if sock.lock().netlink_proto != 0 || data.len() < 16 {
        return;
    }
    let msg_len = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let msg_type = u16::from_ne_bytes([data[4], data[5]]);
    let msg_flags = u16::from_ne_bytes([data[6], data[7]]);
    let msg_seq = u32::from_ne_bytes([data[8], data[9], data[10], data[11]]);
    // TEMP-DIAG (getaddrinfo UNSPEC hang): request pattern trace.
    {
        static NNLR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NNLR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
            crate::dprintln!(
                "[nlreq] type={} flags={:#x} seq={} len={} fam={}",
                msg_type, msg_flags, msg_seq, msg_len,
                if data.len() > 16 { data[16] } else { 99 }
            );
        }
    }
    if msg_flags & 0x300 != 0 && msg_type != 26 {
        // NLM_F_DUMP (NLM_F_ROOT|NLM_F_MATCH): enumerate this netns's
        // interfaces/addresses, then NLMSG_DONE. The terminator is
        // load-bearing: glibc's __check_pf (getaddrinfo) loops until
        // DONE, and bwrap's loopback setup looks up `lo` via this dump
        // first (ioctl only as fallback). Loopback always exists; eth0
        // (the root ns's virtio-net, 10.0.2.15/24) only in root.
        let reply_pid = netlink_reply_pid();
        let (is_root_ns, lo_flags) = match crate::net::current_netns() {
            Some(n) => {
                let f = n.lo_flags.load(core::sync::atomic::Ordering::Relaxed);
                (n.is_root, f | if f & 0x1 != 0 { 0x40 } else { 0 })
            }
            None => (true, 0x49),
        };
        let mut replies: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
        if msg_type == 18 {
            // RTM_GETLINK: lo flags from netns state (+RUNNING when UP),
            // ARPHRD_LOOPBACK; eth0 only in the root ns. Multi-message
            // dump terminated by NLMSG_DONE below.
            replies.push(build_newlink(
                msg_seq,
                reply_pid,
                1,
                lo_flags,
                772,
                "lo",
                65536,
                Some([0u8; 6]),
            ));
            if is_root_ns {
                replies.push(build_newlink(
                    msg_seq,
                    reply_pid,
                    2,
                    0x1043,
                    1,
                    "eth0",
                    1500,
                    Some(crate::net::mac()),
                ));
            }
        } else if msg_type == 22 {
            // RTM_GETADDR: dump BOTH families of the interface's real
            // addresses. glibc's __check_pf issues one dump per family
            // for AI_ADDRCONFIG; while AF_INET6 reported nothing,
            // getaddrinfo claimed no IPv6 connectivity and Firefox
            // never received AAAA results. Reply only with the
            // requested family: glibc treats unexpected-family replies
            // as failure (getaddrinfo AF_UNSPEC EAI_AGAIN, dnsprobe2
            // v115).
            // v4 address in the 16-byte form build_newaddr takes.
            let v4 = |a: [u8; 4]| -> [u8; 16] {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&a);
                b
            };
            // Same list the loopback shunt uses for local delivery.
            let [v6_slirp, v6_lo, v6_link] = crate::net::local_v6_addrs();
            let req_fam = if data.len() > 16 { data[16] } else { 0 };
            if req_fam == 0 || req_fam == 2 {
                replies.push(build_newaddr(
                    msg_seq,
                    reply_pid,
                    2,
                    8,
                    254,
                    1,
                    v4([127, 0, 0, 1]),
                ));
                if is_root_ns {
                    replies.push(build_newaddr(
                        msg_seq,
                        reply_pid,
                        2,
                        24,
                        0,
                        2,
                        v4([10, 0, 2, 15]),
                    ));
                }
            }
            if req_fam == 0 || req_fam == 10 {
                // lo: ::1/128 (host); eth0: fec0::15/64 (global) and
                // fe80::15/64 (link scope, 253).
                replies.push(build_newaddr(
                    msg_seq, reply_pid, 10, 128, 254, 1, v6_lo,
                ));
                if is_root_ns {
                    replies.push(build_newaddr(
                        msg_seq, reply_pid, 10, 64, 0, 2, v6_slirp,
                    ));
                    replies.push(build_newaddr(
                        msg_seq, reply_pid, 10, 64, 253, 2, v6_link,
                    ));
                }
            }
        }
        for r in replies {
            let mut s = sock.lock();
            s.netlink_rx.push_back(r);
            s.edge_gen += 1;
        }
        let mut done = alloc::vec![0u8; 20];
        done[0..4].copy_from_slice(&(20u32).to_ne_bytes());
        done[4..6].copy_from_slice(&(3u16).to_ne_bytes()); // NLMSG_DONE
        done[8..12].copy_from_slice(&msg_seq.to_ne_bytes());
        done[12..16].copy_from_slice(&reply_pid.to_ne_bytes());
        // done[16..20] = 0: nlmsgerr.error = 0, "no error".
        {
            let mut s = sock.lock();
            s.netlink_rx.push_back(done);
            s.edge_gen += 1;
        }
        #[cfg(feature = "diag")]
        crate::dprintln!(
            "[nl-sent] type={} sock={:#x} qlen={}",
            msg_type, alloc::sync::Arc::as_ptr(sock) as u64,
            sock.lock().netlink_rx.len()
        );
        crate::tasks::wake_pipe_waiters();
    } else if msg_type == 26 {
        // RTM_GETROUTE (single-destination source selection, glibc
        // getaddrinfo AF_UNSPEC): answer with one RTM_NEWROUTE for
        // RTA_DST, then DONE. v4: loopback via lo, else the default
        // route via 10.0.2.2 (a v4-mapped v6 dst unwraps to its v4
        // form). v6: ::1 via lo, :: or no RTA_DST echoes the ::/0
        // default route, any other destination resolves through it.
        // Previously fell into the ACK branch: glibc waited for
        // NEWROUTE until timeout -> EAI_AGAIN (dnsprobe2 UNSPEC fail,
        // AF_INET + raw dump + getifaddrs all passing).
        let reply_pid = netlink_reply_pid();
        // Namespace selection: the initial namespace owns the NIC and
        // its routes; a child namespace has only loopback (no iface yet).
        // current_netns() is the N10 read side - never read the global
        // statics for this decision.
        let is_root_ns = crate::net::current_netns()
            .map(|n| n.is_root)
            .unwrap_or(true);
        let req_family = if data.len() > 16 { data[16] } else { 0 };
        let mut dst4: Option<[u8; 4]> = None;
        let mut dst6: Option<[u8; 16]> = None;
        let mut off = 28usize; // nlmsghdr(16) + rtmsg(12)
        while off + 4 <= data.len() {
            let alen = u16::from_ne_bytes([data[off], data[off + 1]]) as usize;
            let atype = u16::from_ne_bytes([data[off + 2], data[off + 3]]);
            if alen < 4 || off + alen > data.len() {
                break;
            }
            if atype == 1 {
                let pay = &data[off + 4..off + alen];
                if pay.len() == 4 {
                    dst4 = Some([pay[0], pay[1], pay[2], pay[3]]);
                } else if pay.len() == 16 {
                    if pay[..10].iter().all(|b| *b == 0) && pay[10] == 0xff && pay[11] == 0xff {
                        dst4 = Some([pay[12], pay[13], pay[14], pay[15]]);
                    } else {
                        let mut a = [0u8; 16];
                        a.copy_from_slice(pay);
                        dst6 = Some(a);
                    }
                }
            }
            off += (alen + 3) & !3;
        }
        // Same address list the local-delivery shunt and RTM_GETADDR use:
        // [slirp guest fec0::15, loopback ::1, link-local fe80::15].
        let [v6_slirp, v6_lo, v6_link] = crate::net::local_v6_addrs();
        // QEMU slirp's IPv6 virtual gateway (init() adds it as ::/0).
        let mut v6_gw = [0u8; 16];
        v6_gw[0] = 0xfe;
        v6_gw[1] = 0xc0;
        v6_gw[15] = 0x02;
        let mut replies: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
        let mut replied = false;
        if let Some(dst) = dst4 {
            if dst[0] == 127 {
                replies.push(build_newroute(msg_seq, reply_pid, dst, [127, 0, 0, 1], None, 1, 254));
                replied = true;
            } else if is_root_ns {
                replies.push(build_newroute(
                    msg_seq,
                    reply_pid,
                    dst,
                    [10, 0, 2, 15],
                    Some([10, 0, 2, 2]),
                    2,
                    0,
                ));
                replied = true;
            }
        } else if let Some(dst) = dst6 {
            if dst == v6_lo {
                // ::1 is always local, like 127/8 on the v4 side.
                replies.push(build_newroute_v6(
                    msg_seq, reply_pid, dst, 128, v6_lo, None, 1, 254,
                ));
                replied = true;
            } else if is_root_ns {
                // Link-local destinations take the link-local source and
                // link scope; everything else the global source.
                let link = dst[0] == 0xfe && (dst[1] & 0xc0) == 0x80;
                let prefsrc = if link { v6_link } else { v6_slirp };
                let scope = if link { 253 } else { 0 };
                if dst == [0u8; 16] {
                    // Echo the ::/0 default route (no RTA_DST, dst_len 0).
                    replies.push(build_newroute_v6(
                        msg_seq,
                        reply_pid,
                        dst,
                        0,
                        prefsrc,
                        Some(v6_gw),
                        2,
                        scope,
                    ));
                } else {
                    replies.push(build_newroute_v6(
                        msg_seq,
                        reply_pid,
                        dst,
                        128,
                        prefsrc,
                        Some(v6_gw),
                        2,
                        scope,
                    ));
                }
                replied = true;
            }
        } else if req_family == 10 && is_root_ns {
            // No RTA_DST: a family-only v6 lookup wants the default route.
            replies.push(build_newroute_v6(
                msg_seq,
                reply_pid,
                [0u8; 16],
                0,
                v6_slirp,
                Some(v6_gw),
                2,
                0,
            ));
            replied = true;
        }
        if !replied {
            // NLMSG_ERROR -ENETUNREACH (echo first 16B of request).
            let mut err = alloc::vec![0u8; 36];
            err[0..4].copy_from_slice(&(36u32).to_ne_bytes());
            err[4..6].copy_from_slice(&2u16.to_ne_bytes());
            err[8..12].copy_from_slice(&msg_seq.to_ne_bytes());
            err[12..16].copy_from_slice(&reply_pid.to_ne_bytes());
            err[16..20].copy_from_slice(&(-101i32).to_ne_bytes());
            let copy = msg_len.min(16).min(data.len());
            err[20..20 + copy].copy_from_slice(&data[..copy]);
            replies.push(err);
        }
        for r in replies {
            let mut s = sock.lock();
            s.netlink_rx.push_back(r);
            s.edge_gen += 1;
        }
        let mut done = alloc::vec![0u8; 20];
        done[0..4].copy_from_slice(&(20u32).to_ne_bytes());
        done[4..6].copy_from_slice(&(3u16).to_ne_bytes()); // NLMSG_DONE
        done[8..12].copy_from_slice(&msg_seq.to_ne_bytes());
        done[12..16].copy_from_slice(&reply_pid.to_ne_bytes());
        {
            let mut s = sock.lock();
            s.netlink_rx.push_back(done);
            s.edge_gen += 1;
        }
        #[cfg(feature = "diag")]
        crate::dprintln!(
            "[nl-sent] type={} sock={:#x} qlen={}",
            msg_type, alloc::sync::Arc::as_ptr(sock) as u64,
            sock.lock().netlink_rx.len()
        );
        crate::tasks::wake_pipe_waiters();
    } else if msg_flags & 0x4 != 0 {
        // NLM_F_ACK: reply with NLMSG_ERROR carrying error 0 and the
        // echoed request header, which is what `rtnl_do_request` reads
        // to decide the request succeeded.
        let mut ack = alloc::vec![0u8; 36];
        ack[0..4].copy_from_slice(&(36u32).to_ne_bytes());
        ack[4..6].copy_from_slice(&(2u16).to_ne_bytes()); // NLMSG_ERROR
        ack[8..12].copy_from_slice(&msg_seq.to_ne_bytes());
        ack[12..16].copy_from_slice(&netlink_reply_pid().to_ne_bytes());
        // ack[16..20] = 0: nlmsgerr.error = 0 at offset 16.
        let copy = msg_len.min(16).min(data.len());
        ack[20..20 + copy].copy_from_slice(&data[..copy]);
        {
            let mut s = sock.lock();
            s.netlink_rx.push_back(ack);
            s.edge_gen += 1;
        }
        crate::tasks::wake_pipe_waiters();
    }
}

// ── Netlink route notifications (N2) ───────────────────────────────────────
//
// NETLINK_ROUTE sockets subscribe to multicast groups with bind's
// nl_groups mask (RTNLGRP_LINK=1, RTNLGRP_IPV4_IFADDR=5,
// RTNLGRP_IPV4_ROUTE=7, RTNLGRP_IPV6_IFADDR=9, RTNLGRP_IPV6_ROUTE=11, ...).
// The registry below holds Weak refs - the fd table owns each socket - so
// announcements never keep a closed socket alive; dead entries prune on
// every registration/announcement. Lock order: registry -> SockInner ->
// (nothing); wake_pipe_waiters runs after both are released.

/// Bound NETLINK_ROUTE sockets that asked for a non-zero group mask.
static NETLINK_GROUP_SUBS: SpinLock<Vec<Weak<SpinLock<SockInner>>>> =
    SpinLock::new(Vec::new());

/// Add `sock` to the multicast registry (idempotent). Called after bind
/// recorded a non-zero nl_groups, with no socket lock held.
fn netlink_subscribe(sock: &Arc<SpinLock<SockInner>>) {
    let mut reg = NETLINK_GROUP_SUBS.lock();
    reg.retain(|w| w.upgrade().is_some());
    if reg
        .iter()
        .any(|w| w.upgrade().map_or(false, |s| Arc::ptr_eq(&s, sock)))
    {
        return;
    }
    reg.push(Arc::downgrade(sock));
}

/// RTNLGRP multicast group for a NETLINK_ROUTE message type and family
/// (the nl_groups mask bit is `group - 1`). 0 = not a group message.
fn rtnl_group_for(msg_type: u16, family: u8) -> u32 {
    match msg_type {
        16 | 17 => 1, // RTM_NEWLINK / RTM_DELLINK -> RTNLGRP_LINK
        // RTM_NEWADDR / RTM_DELADDR -> RTNLGRP_IPV4_IFADDR / _IPV6_IFADDR
        20 | 21 => if family == 10 { 9 } else { 5 },
        // RTM_NEWROUTE / RTM_DELROUTE -> RTNLGRP_IPV4_ROUTE / _IPV6_ROUTE
        24 | 25 => if family == 10 { 11 } else { 7 },
        _ => 0,
    }
}

/// True when a subscriber created in `sub` should receive an event from
/// namespace `ev`. Root namespaces compare by the `is_root` flag (they are
/// the same isolation domain); child namespaces by identity. A socket with
/// no recorded namespace (created before a process existed) counts as
/// initial.
fn netlink_ns_matches(
    sub: &Option<Arc<crate::fs::ns::NetNamespace>>,
    ev: Option<&crate::fs::ns::NetNamespace>,
) -> bool {
    match (sub, ev) {
        (Some(s), Some(e)) => {
            (s.is_root && e.is_root)
                || core::ptr::eq(
                    Arc::as_ptr(s),
                    e as *const crate::fs::ns::NetNamespace,
                )
        }
        (None, Some(e)) => e.is_root,
        (Some(s), None) => s.is_root,
        (None, None) => true,
    }
}

/// Deliver one kernel-originated netlink message to every NETLINK_ROUTE
/// socket subscribed to its RTNLGRP group in namespace `ns`
/// (None = the initial namespace).
fn netlink_multicast(
    ns: Option<&crate::fs::ns::NetNamespace>,
    mut msg: Vec<u8>,
    msg_type: u16,
    family: u8,
) {
    let group = rtnl_group_for(msg_type, family);
    if group == 0 || msg.len() < 16 {
        return;
    }
    // Kernel origin, unlike the unicast dump/ACK replies: no NLM_F_MULTI,
    // nlmsg_seq 0, nlmsg_pid 0. Receivers distinguish multicast this way.
    msg[4..6].copy_from_slice(&msg_type.to_ne_bytes());
    msg[6..8].copy_from_slice(&0u16.to_ne_bytes());
    msg[8..12].copy_from_slice(&0u32.to_ne_bytes());
    msg[12..16].copy_from_slice(&0u32.to_ne_bytes());
    let bit = 1u32 << (group - 1);
    let mut targets: Vec<Arc<SpinLock<SockInner>>> = Vec::new();
    {
        let mut reg = NETLINK_GROUP_SUBS.lock();
        reg.retain(|w| w.upgrade().is_some());
        for w in reg.iter() {
            let Some(sock) = w.upgrade() else { continue };
            let subscribed = {
                let s = sock.lock();
                s.netlink_proto == 0
                    && s.nl_groups & bit != 0
                    && netlink_ns_matches(&s.netns, ns)
            };
            if subscribed {
                targets.push(sock);
            }
        }
    }
    if targets.is_empty() {
        return;
    }
    for sock in targets {
        let mut s = sock.lock();
        s.netlink_rx.push_back(msg.clone());
        s.edge_gen += 1;
    }
    crate::tasks::wake_pipe_waiters();
}

/// RTM_NEWROUTE/RTM_DELROUTE notification body (rtmsg + RTA_DST when
/// prefixed, RTA_GATEWAY when known, RTA_OIF). Header type/flags/seq/pid
/// are stamped by `netlink_multicast`.
fn build_route_notify(
    family: u8,
    dst: [u8; 16],
    prefixlen: u8,
    oif: u32,
    gateway: Option<[u8; 16]>,
) -> Vec<u8> {
    let alen = if family == 10 { 16 } else { 4 };
    let mut attrs: Vec<u8> = Vec::new();
    if prefixlen != 0 {
        nl_attr(&mut attrs, 1, &dst[..alen]); // RTA_DST
    }
    if let Some(gw) = gateway {
        nl_attr(&mut attrs, 5, &gw[..alen]); // RTA_GATEWAY
    }
    nl_attr(&mut attrs, 4, &oif.to_ne_bytes()); // RTA_OIF
    let total = 16 + 12 + attrs.len();
    let mut m = alloc::vec![0u8; total];
    m[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    // rtmsg @16: family, dst_len, src_len, tos, table=254(main),
    // protocol=3(static), scope=0(universe), type=1(unicast).
    m[16] = family;
    m[17] = prefixlen;
    m[20] = 254;
    m[21] = 3;
    m[23] = 1;
    m[28..].copy_from_slice(&attrs);
    m
}

/// Announce an address or route change recorded by the stack (N2). The
/// message is multicast to the matching RTNLGRP subscribers.
pub fn netlink_notify(ns: Option<&crate::fs::ns::NetNamespace>, ev: crate::net::NlEvent) {
    match ev {
        crate::net::NlEvent::Addr {
            family,
            prefixlen,
            scope,
            index,
            addr,
            added,
        } => {
            let msg = build_newaddr(0, 0, family, prefixlen, scope, index, addr);
            // RTM_NEWADDR / RTM_DELADDR
            netlink_multicast(ns, msg, if added { 20 } else { 21 }, family);
        }
        crate::net::NlEvent::Route {
            family,
            dst,
            prefixlen,
            oif,
            gateway,
            added,
        } => {
            let msg = build_route_notify(family, dst, prefixlen, oif, gateway);
            // RTM_NEWROUTE / RTM_DELROUTE
            netlink_multicast(ns, msg, if added { 24 } else { 25 }, family);
        }
    }
}

/// Announce that `lo`'s IFF_* flags changed (SIOCSIFFLAGS) as an
/// RTM_NEWLINK to this namespace's RTNLGRP_LINK subscribers.
pub fn netlink_notify_link(netns: &crate::fs::ns::NetNamespace, flags: u32) {
    let msg = build_newlink(0, 0, 1, flags, 772, "lo", 65536, Some([0u8; 6]));
    netlink_multicast(Some(netns), msg, 16, 0); // RTM_NEWLINK
}

/// Linux user-copy semantics for a source buffer: the leading run of
/// readable bytes in `[ptr, ptr+len)`. Validates page by page
/// (demand-faulting where the fault path allows), stopping at the first
/// page that cannot be made readable. `None` when not even the first
/// byte is readable (EFAULT).
///
/// Mirrors `fsio::readable_prefix`, which is private to `fsio.rs`;
/// duplicated here rather than widened (net.rs does not own that file).
fn readable_prefix(ptr: u64, len: usize) -> Option<usize> {
    if len == 0 {
        return Some(0);
    }
    if !crate::memory::space::validate_user_read_range(ptr, 1) {
        return None;
    }
    let end = ptr.checked_add(len as u64)?;
    let mut cur = ptr;
    while cur < end {
        let page_end = (cur & !(PAGE_SIZE - 1)) + PAGE_SIZE;
        let chunk_end = end.min(page_end);
        let chunk = (chunk_end - cur) as usize;
        if !crate::memory::space::validate_user_read_range(cur, chunk) {
            break;
        }
        cur = chunk_end;
    }
    Some((cur - ptr) as usize)
}

/// Write-side twin of [`readable_prefix`] for destination buffers.
fn writable_prefix(ptr: u64, len: usize) -> Option<usize> {
    if len == 0 {
        return Some(0);
    }
    if !crate::memory::space::validate_user_write_range(ptr, 1) {
        return None;
    }
    let end = ptr.checked_add(len as u64)?;
    let mut cur = ptr;
    while cur < end {
        let page_end = (cur & !(PAGE_SIZE - 1)) + PAGE_SIZE;
        let chunk_end = end.min(page_end);
        let chunk = (chunk_end - cur) as usize;
        if !crate::memory::space::validate_user_write_range(cur, chunk) {
            break;
        }
        cur = chunk_end;
    }
    Some((cur - ptr) as usize)
}

/// Gather the payload of an iovec array (already validated readable as
/// an array by `parse_msghdr`) with Linux copy semantics.
///
/// `stream == true` (TCP / AF_UNIX stream): copies each iov's readable
/// prefix and stops at the first faulting iov, returning the partial
/// total -- a fault before any byte is EFAULT. `stream == false`
/// (datagram): every iov must be fully readable; a datagram is atomic,
/// so a partial payload is EFAULT, never a shortened datagram.
fn gather_iov(iov: u64, iovlen: u64, stream: bool) -> Result<Vec<u8>, u64> {
    let mut payload = Vec::new();
    for i in 0..iovlen as usize {
        let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
        let l =
            unsafe { *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64) } as usize;
        if l == 0 {
            continue;
        }
        let avail = if b == 0 { None } else { readable_prefix(b, l) };
        match avail {
            Some(n) if n == l => {
                payload
                    .extend_from_slice(unsafe { core::slice::from_raw_parts(b as *const u8, l) });
            }
            Some(n) => {
                if n > 0 {
                    payload.extend_from_slice(unsafe {
                        core::slice::from_raw_parts(b as *const u8, n)
                    });
                }
                if stream && !payload.is_empty() {
                    return Ok(payload);
                }
                return Err(super::EFAULT);
            }
            None => {
                if stream && !payload.is_empty() {
                    return Ok(payload);
                }
                return Err(super::EFAULT);
            }
        }
    }
    Ok(payload)
}

/// The recvmsg msghdr fields the kernel writes back (`msg_namelen` @8,
/// `msg_controllen` @40, `msg_flags` @48) must be writable before any
/// data is consumed; otherwise the write-back would fault in kernel
/// mode after the message was already dequeued. `msg_namelen` is an
/// output only when `msg_name != NULL` (a NULL name leaves it
/// untouched, so it is not required to be writable then).
fn msghdr_out_ok(msg_ptr: u64) -> bool {
    // SAFETY: callers run parse_msghdr first, so msg_ptr..+56 is readable.
    let name = unsafe { *(msg_ptr as *const u64) };
    (name == 0
        || crate::memory::space::validate_user_write_range(msg_ptr.wrapping_add(8), 4))
        && crate::memory::space::validate_user_write_range(msg_ptr.wrapping_add(40), 8)
        && crate::memory::space::validate_user_write_range(msg_ptr.wrapping_add(48), 4)
}

pub fn sys_sendto(fd: u64, buf: u64, len: u64, flags: u64, dest_addr: u64, addr_len: u64) -> u64 {
    // Real UDP via smoltcp.
    if let Some(udp) = get_udp(fd as i32) {
        if len > 65535 {
            return EINVAL;
        }
        // Datagram send is atomic: the whole message must be readable
        // before it is queued (Linux copy_from_iter_full -> EFAULT). A
        // partial prefix cannot be sent as a shorter datagram.
        if !crate::memory::space::validate_user_read_range(buf, len as usize) {
            return super::EFAULT;
        }
        let data: Vec<u8> = unsafe { core::slice::from_raw_parts(buf as *const u8, len as usize).to_vec() };
        let peer = if dest_addr != 0 {
            match parse_sockaddr_udp(dest_addr, addr_len) {
                Ok(p) => p,
                Err(e) => return e,
            }
        } else {
            match *udp.lock().peer.lock() {
                Some(p) => p,
                None => return EINVAL,
            }
        };
        *udp.lock().peer.lock() = Some(peer);
        let (handle, icmp, deadline, netns) = {
            let u = udp.lock();
            (
                u.handle,
                u.icmp,
                sock_deadline_us(u.sndtimeo_us),
                Arc::clone(&u.netns),
            )
        };
        let nonblock = udp.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let remote = IpEndpoint::new(peer.0, peer.1);
        loop {
            crate::net::poll_ns(&netns);
            let sent = {
                let mut guard = crate::net::sockets_for(&netns);
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => return super::ENOMEM,
                };
                if icmp {
                    let sock = set.get_mut::<smoltcp::socket::icmp::Socket>(handle);
                    icmp_send(sock, &data, peer.0)
                } else {
                    let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
                    if !sock.is_open() {
                        // Bind an ephemeral port on first use.
                        let port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        let port = if port == 0 { 49152 } else { port };
                        if sock.bind(implicit_bind_endpoint(peer.0, port, &netns)).is_err() {
                            return EINVAL;
                        }
                    }
                    match sock.send_slice(&data, remote) {
                        Ok(()) => true,
                        Err(_) => false,
                    }
                }
            };
            if sent {
                // TEMP-DIAG (gai dual-query): what the resolver actually sent.
                if crate::tasks::get_current_pid() <= 5 {
                    static STX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                    if STX.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                        crate::dprintln!("[udptx] pid={} len={} id={:02x}{:02x} handle={}",
                            crate::tasks::get_current_pid(), data.len(),
                            data.get(0).copied().unwrap_or(0), data.get(1).copied().unwrap_or(0),
                            handle);
                    }
                }
                return len;
            }
            if nonblock || sock_timeout_expired(deadline) {
                return EAGAIN;
            }
            if deadline == u64::MAX {
                block_current_thread(PendingBlock::PipeWait);
            } else {
                block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
            }
        }
    }
    // Inet fallback: treat as write
    if let Some(inet) = get_inet(fd as i32) {
        // Stream send: copy the readable prefix and return the short
        // count (Linux copies incrementally; only a fault before the
        // first byte is EFAULT).
        let count = match readable_prefix(buf, len as usize) {
            Some(n) => n,
            None => return super::EFAULT,
        };
        let slice = unsafe { core::slice::from_raw_parts(buf as *const u8, count) };
        let nb = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        match inet_write(&inet, slice, nb) {
            Ok(n) => return n as u64,
            Err(e) => return e,
        }
    }
    // AF_NETLINK send. Route messages (protocol 0) are answered with an ACK
    // when the sender sets NLM_F_ACK; bwrap's loopback setup waits for one.
    if let Some(sock) = get_sock(fd as i32) {
        let (is_netlink, proto) = {
            let s = sock.lock();
            (s.is_netlink, s.netlink_proto)
        };
        if is_netlink {
            // Datagram send is atomic: a netlink message is parsed as a
            // whole, so the entire range must be readable (Linux
            // netlink_sendmsg -> copy_from_iter_full -> EFAULT).
            if !crate::memory::space::validate_user_read_range(buf, len as usize) {
                return super::EFAULT;
            }
            let data = unsafe { core::slice::from_raw_parts(buf as *const u8, len as usize) };
            if proto == 0 {
                netlink_route_send(&sock, data);
            }
            return len;
        }
    }
    // ponytail: AF_UNIX connected send (send() == sendto with NULL addr, e.g. wayland).
    if let Some((sock, _)) = get_sock_and_file(fd as i32) {
        let sock_type = sock.lock().sock_type;
        let is_dgram =
            sock_type == SOCK_DGRAM as u16 || sock_type == SOCK_SEQPACKET as u16;
        // Stream: clamp to the readable prefix and return the short
        // count. Datagram/seqpacket: the message is atomic, so the whole
        // range must be readable (Linux unix_dgram_sendmsg copies the
        // full iov -> EFAULT; never a shortened datagram).
        let count = if is_dgram {
            if !crate::memory::space::validate_user_read_range(buf, len as usize) {
                return super::EFAULT;
            }
            len as usize
        } else {
            match readable_prefix(buf, len as usize) {
                Some(n) => n,
                None => return super::EFAULT,
            }
        };
        let slice = unsafe { core::slice::from_raw_parts(buf as *const u8, count) };
        let nb = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        match sock_write(&sock, slice, nb) {
            Ok(n) => return n as u64,
            // Linux send(): EPIPE raises SIGPIPE unless MSG_NOSIGNAL
            // (matching sys_write's handle_sigpipe on the write path).
            Err(e) if e == super::EPIPE && flags as i32 & MSG_NOSIGNAL == 0 => {
                return super::handle_sigpipe();
            }
            Err(e) => return e,
        }
    }
    ENOTSOCK
}

/// 45
pub fn sys_recvfrom(fd: u64, buf: u64, len: u64, flags: u64, src_addr: u64, addr_len_ptr: u64) -> u64 {
    if let Some(udp) = get_udp(fd as i32) {
        let (handle, icmp, deadline, netns) = {
            let u = udp.lock();
            (
                u.handle,
                u.icmp,
                sock_deadline_us(u.rcvtimeo_us),
                Arc::clone(&u.netns),
            )
        };
        let nonblock = udp.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let family = udp.lock().family;
        // Datagram receive: deliver what fits into the writable prefix
        // and discard the rest (the datagram is consumed whole). A
        // too-small or unbacked tail must not turn a valid datagram into
        // EFAULT -- MSG_TRUNC in the call flags asks for the full length.
        let writable = match writable_prefix(buf, len as usize) {
            Some(n) => n,
            None => {
                // TEMP-DIAG (gai dual-query): glibc's second reply goes into a
                // 64 KiB ansp2 heap buffer; an EFAULT here makes it abandon the
                // socket. Print the exact range that failed validation.
                static NE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                    crate::dprintln!(
                        "[udperr] EFAULT buf={:#x} len={} pid={}",
                        buf,
                        len,
                        crate::tasks::get_current_pid()
                    );
                }
                return super::EFAULT;
            }
        };
        loop {
            crate::net::poll_ns(&netns);
            let got = {
                let mut guard = crate::net::sockets_for(&netns);
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => return super::ENOMEM,
                };
                if icmp {
                    // Raw ICMP: the message (header included) and its
                    // source address; the port part of the sockaddr is
                    // not meaningful for ICMP.
                    let sock = set.get_mut::<smoltcp::socket::icmp::Socket>(handle);
                    if sock.can_recv() {
                        match sock.recv() {
                            Ok((payload, src)) => {
                                let copied = payload.len().min(writable);
                                // SAFETY: buf..buf+writable is a writable
                                // user range (writable_prefix), copied <=
                                // writable, and payload is a kernel buffer.
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        payload.as_ptr(),
                                        buf as *mut u8,
                                        copied,
                                    );
                                }
                                if src_addr != 0 && addr_len_ptr != 0 {
                                    let _ = write_inet_sockaddr(
                                        src_addr,
                                        addr_len_ptr,
                                        family,
                                        IpEndpoint::new(src, 0),
                                    );
                                }
                                Some(if flags as i32 & MSG_TRUNC != 0 {
                                    payload.len() as u64
                                } else {
                                    copied as u64
                                })
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    }
                } else {
                    let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
                    if sock.can_recv() {
                        match sock.recv() {
                            Ok((payload, meta)) => {
                                let id0 = payload.get(0).copied().unwrap_or(0);
                                let id1 = payload.get(1).copied().unwrap_or(0);
                                let n = payload.len().min(writable);
                                // Captured before the copy: the payload borrow
                                // must be dead before `sock` is re-inspected
                                // by the diagnostic below.
                                let dgram_len = payload.len();
                                // SAFETY: buf..buf+writable is a writable
                                // user range (writable_prefix), n <=
                                // writable, and payload is a kernel buffer.
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        payload.as_ptr(),
                                        buf as *mut u8,
                                        n,
                                    );
                                }
                                // TEMP-DIAG (gai dual-query): what the resolver
                                // received; `more` = another datagram already
                                // queued. Printed AFTER the copy so the payload
                                // borrow is dead and sock can be re-inspected.
                                if crate::tasks::get_current_pid() <= 5 {
                                    static SRX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                                    if SRX.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                                        crate::dprintln!("[udprx] pid={} len={} req={} id={:02x}{:02x} handle={} port={} more={}",
                                            crate::tasks::get_current_pid(), n, len,
                                            id0, id1,
                                            handle, sock.endpoint().port,
                                            sock.can_recv());
                                    }
                                }
                                // Report the true source endpoint in the
                                // socket's family form (native sockaddr_in6
                                // for v6 sources on v6 sockets, v4-mapped for
                                // v4 sources, sockaddr_in on v4 sockets).
                                if src_addr != 0 && addr_len_ptr != 0 {
                                    let _ = write_inet_sockaddr(
                                        src_addr,
                                        addr_len_ptr,
                                        family,
                                        meta.endpoint,
                                    );
                                }
                                Some(if flags as i32 & MSG_TRUNC != 0 {
                                    dgram_len as u64
                                } else {
                                    n as u64
                                })
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    }
                }
            };
            if let Some(n) = got {
                return n;
            }
            if nonblock || sock_timeout_expired(deadline) {
                return EAGAIN;
            }
            if deadline == u64::MAX {
                block_current_thread(PendingBlock::PipeWait);
            } else {
                block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
            }
        }
    }
    if let Some(inet) = get_inet(fd as i32) {
        // Stream receive: clamp to the writable prefix; a short read just
        // leaves the rest queued (Linux copies incrementally).
        let count = match writable_prefix(buf, len as usize) {
            Some(n) => n,
            None => return super::EFAULT,
        };
        let slice = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, count) };
        let nb = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let peek = flags as i32 & MSG_PEEK != 0;
        match inet_read(&inet, slice, nb, peek) {
            Ok(n) => {
                // Source address in the socket's family form, from the
                // TCP connection's remote endpoint when it exists.
                if src_addr != 0 && addr_len_ptr != 0 {
                    let (handle, family, netns) = {
                        let g = inet.lock();
                        (g.handle, g.family, Arc::clone(&g.netns))
                    };
                    let mut remote = None;
                    if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
                        if let Some(set) = guard.as_mut() {
                            remote = set.get_mut::<TcpSocket>(handle).remote_endpoint();
                        }
                    }
                    let ep = remote.unwrap_or_else(|| IpEndpoint::new(unspec_addr(family), 0));
                    let _ = write_inet_sockaddr(src_addr, addr_len_ptr, family, ep);
                }
                return n as u64;
            }
            Err(e) => return e,
        }
    }
    // ponytail: NETLINK_KOBJECT_UEVENT (protocol 15) recv — socket() keeps
    // no per-socket queue, so all bound AF_NETLINK sockets share UEVENT_QUEUE
    // (protocol is not stored on SockInner; the kernel only speaks uevents on
    // AF_NETLINK, so every netlink socket is a protocol-15 listener).
    // Readers block on PipeWait, woken by uevent broadcast.
    if let Some(sock) = get_sock(fd as i32) {
        let (is_netlink, proto) = {
            let s = sock.lock();
            (s.is_netlink, s.netlink_proto)
        };
        if is_netlink {
            let nonblock = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
            // Datagram receive: copy the writable prefix, discard the
            // rest of the message (netlink datagrams are consumed whole).
            let writable = match writable_prefix(buf, len as usize) {
                Some(n) => n,
                None => return super::EFAULT,
            };
            if writable == 0 {
                crate::dprintln!("[nl-zero-writable] len={} proto={}", len, proto);
            }
            loop {
                // Route replies are addressed to this socket; uevents are
                // broadcast to every bound netlink socket.
                // MSG_PEEK must not consume the datagram (Linux
                // netlink_recvmsg keeps the skb queued); a peek that popped
                // left the following real read with an empty queue.
                let peek = flags as i32 & MSG_PEEK != 0;
                let msg = if proto == 0 {
                    let mut sg = sock.lock();
                    if peek {
                        sg.netlink_rx.front().cloned()
                    } else {
                        sg.netlink_rx.pop_front()
                    }
                } else {
                    crate::drivers::uevent::dequeue()
                };
                if let Some(msg) = msg {
                    // Datagram truncated to fit, like Linux netlink;
                    // MSG_TRUNC in the call flags returns the full length.
                    let n = msg.len().min(writable);
                    unsafe {
                        core::ptr::copy_nonoverlapping(msg.as_ptr(), buf as *mut u8, n);
                    }
                    if src_addr != 0 && addr_len_ptr != 0
                        && crate::memory::space::validate_user_write_range(src_addr, 12)
                        && crate::memory::space::validate_user_write_range(addr_len_ptr, 4)
                    {
                        unsafe {
                            *(src_addr as *mut u16) = AF_NETLINK as u16;
                            *(src_addr.wrapping_add(2) as *mut u16) = 0;
                            *(src_addr.wrapping_add(4) as *mut u32) = 0; // kernel pid 0
                            *(src_addr.wrapping_add(8) as *mut u32) = 0; // no groups
                            *(addr_len_ptr as *mut u32) = 12;
                        }
                    }
                    if n == 0 {
                        crate::dprintln!(
                            "[nl-zero] recv returns 0: msg_len={} writable={} flags={:#x} proto={}",
                            msg.len(), writable, flags, proto
                        );
                    }
                    return if flags as i32 & MSG_TRUNC != 0 {
                        msg.len() as u64
                    } else {
                        n as u64
                    };
                }
                if nonblock {
                    static NE: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if NE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                        crate::dprintln!("[nl-eagain] proto={} len={} fd={} sock={:#x} qlen={}", proto, len, fd, alloc::sync::Arc::as_ptr(&sock) as u64, sock.lock().netlink_rx.len());
                    }
                    return EAGAIN;
                }
                block_current_thread(PendingBlock::PipeWait);
            }
        }
    }
    // ponytail: AF_UNIX connected recv (recv() == recvfrom with NULL addr).
    if let Some((sock, _)) = get_sock_and_file(fd as i32) {
        let sock_type = sock.lock().sock_type;
        let is_dgram =
            sock_type == SOCK_DGRAM as u16 || sock_type == SOCK_SEQPACKET as u16;
        // Stream: clamp to the writable prefix (a short read leaves the
        // rest queued). Datagram: the message must be consumed as one
        // unit, so an unbacked tail bounces through a kernel buffer
        // instead of truncating the slice and wedging the tail in the
        // ring; MSG_TRUNC in the call flags reports the full length.
        let writable = match writable_prefix(buf, len as usize) {
            Some(n) => n,
            None => return super::EFAULT,
        };
        let nb = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let peek = flags as i32 & MSG_PEEK != 0;
        if is_dgram && writable < len as usize {
            let cap = (len as usize).min(RING_BUF_SIZE);
            let mut tmp = alloc::vec![0u8; cap];
            match sock_read_ext(&sock, &mut tmp, nb, peek) {
                Ok((n, msg_len)) => {
                    let copied = n.min(writable);
                    // SAFETY: buf..buf+writable is a writable user range
                    // (writable_prefix), copied <= writable, tmp is a
                    // kernel buffer.
                    unsafe {
                        core::ptr::copy_nonoverlapping(tmp.as_ptr(), buf as *mut u8, copied);
                    }
                    return if flags as i32 & MSG_TRUNC != 0 {
                        msg_len as u64
                    } else {
                        copied as u64
                    };
                }
                Err(e) => return e,
            }
        }
        let slice = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, writable) };
        match sock_read_ext(&sock, slice, nb, peek) {
            Ok((n, msg_len)) => {
                return if flags as i32 & MSG_TRUNC != 0 {
                    msg_len as u64
                } else {
                    n as u64
                };
            }
            Err(e) => return e,
        }
    }
    ENOTSOCK
}

/// Blocking read used by vfs read paths. Returns Ok(0) on EOF.
/// `peek` (MSG_PEEK) copies data without consuming it from the ring buffer.
pub fn sock_read(
    sock: &Arc<SpinLock<SockInner>>,
    buf: &mut [u8],
    nonblock: bool,
    peek: bool,
) -> Result<usize, u64> {
    sock_read_ext(sock, buf, nonblock, peek).map(|(n, _)| n)
}

/// [`sock_read`] plus the length of the message the bytes came from:
/// `(copied, message_len)`. For a datagram `message_len` is the whole
/// datagram length -- the un-copied tail is discarded on a consuming read
/// (Linux semantics), so a caller with a short buffer can report
/// MSG_TRUNC. For a stream it is the front message's queued length
/// (stream callers ignore it; the remainder stays queued).
pub fn sock_read_ext(
    sock: &Arc<SpinLock<SockInner>>,
    buf: &mut [u8],
    nonblock: bool,
    peek: bool,
) -> Result<(usize, usize), u64> {
    // TEMP-DIAG (ffspin): rate-limited read trace for pid 8; REMOVE after diagnosis.
    if crate::tasks::get_current_pid() == 8 {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 80 {
            let r = sock_read_inner(sock, buf, nonblock, peek);
            crate::dprintln!("[ffread] n={} buflen={} nb={} peek={} -> {:?}", n, buf.len(), nonblock, peek, r);
            return r;
        }
        return sock_read_inner(sock, buf, nonblock, peek);
    }
    sock_read_inner(sock, buf, nonblock, peek)
}

fn sock_read_inner(
    sock: &Arc<SpinLock<SockInner>>,
    buf: &mut [u8],
    nonblock: bool,
    peek: bool,
) -> Result<(usize, usize), u64> {
    let _span = crate::prof::span(crate::prof::P::UnixRecv);
    let diag_pid = crate::tasks::get_current_pid();
    // TEMP-DIAG (mojo read-entry): log every sock_read_inner call.
    static UE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if UE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4000 {
        let (stp, end) = {
            let s = sock.lock();
            match &s.kind {
                crate::syscalls::net::SockKind::Connected(st, e) => (Arc::as_ptr(st) as usize, *e),
                _ => (0, 99usize),
            }
        };
        crate::dprintln!(
            "[uxread-entry] pid={} st={:#x} end={} nonblock={} peek={}",
            diag_pid, stp, end, nonblock, peek
        );
    }
    let deadline = sock_deadline_us(sock.lock().rcvtimeo_us);
    loop {
        {
            let s = sock.lock();
            let (stream, my_end) = match &s.kind {
                SockKind::Connected(st, e) => (st.clone(), *e),
                // Linux: recv/read on a stream socket that is not
                // connected is ENOTCONN (unix_stream_read_generic,
                // including the TCP_LISTEN case). ENOTSOCK is only for
                // a fd that is not a socket; this is one.
                SockKind::Unbound | SockKind::Listening { .. } => {
                    return Err(super::ENOTCONN)
                }
            };
            let mut q = stream.bufs[my_end].lock();
            // Zero-length front messages (fd-only SCM_RIGHTS sends) are
            // invisible to the byte stream: a consuming plain read()
            // discards them (fds dropped/closed, Linux semantics for
            // unextracted rights) and reads the next data message;
            // peek looks through them without consuming. Skipping
            // this wedged plain reads behind fd-only messages and
            // reported premature EOF when data sat behind one --
            // Chromium IPC sends fd-only messages routinely, and the
            // content process died on exactly this (channel error at
            // IPC setup). recvmsg already handled it; read() didn't.
            if !peek {
                while q.msgs.front().map_or(false, |m| m.len == 0) {
                    q.msgs.pop_front();
                }
            }
            let front_off = if peek {
                q.msgs.iter().position(|m| m.len > 0)
            } else {
                None
            };
            let data_front = if peek {
                front_off.and_then(|i| q.msgs.get(i))
            } else {
                q.msgs.front()
            };
            if let Some(front) = data_front {
                if front.len > 0 {
                    // For peek spanning zero-len fronts, the bytes of
                    // the first data message start at q.head (zero-len
                    // fronts consumed no ring bytes), same as front.
                    let msg_len = front.len;
                    let n = front.len.min(buf.len());
                    // Datagram reads are message-atomic: the whole front
                    // message is consumed even when the buffer is short,
                    // and the tail is discarded (Linux unix_dgram_recvmsg).
                    // A stream keeps the remainder queued for the next read.
                    let is_dgram = s.sock_type == SOCK_DGRAM as u16
                        || s.sock_type == SOCK_SEQPACKET as u16;
                    // Copy n bytes from head, wrap-aware.
                    let mut read = 0;
                    let mut head = q.head;
                    while read < n {
                        let chunk = (RING_BUF_SIZE - head).min(n - read);
                        buf[read..read + chunk].copy_from_slice(&q.buf[head..head + chunk]);
                        head = (head + chunk) % RING_BUF_SIZE;
                        read += chunk;
                    }
                    let mut mo_r_off = 0u64;
                    let mut mo_r_hash = 0u64;
                    let mut mo_consumed = 0usize;
                    if !peek {
                        let consume = if is_dgram { msg_len } else { n };
                        // `head` advanced by n; skip the discarded
                        // datagram tail too.
                        q.head = (head + (consume - n)) % RING_BUF_SIZE;
                        q.count -= consume;
                        mo_r_off = q.rd_off;
                        q.rd_off += consume as u64;
                        q.rd_hash = fnv1a64(q.rd_hash, &buf[..n]);
                        mo_r_hash = q.rd_hash;
                        mo_consumed = consume;
                        // Advance the front message; pop when fully consumed.
                        if let Some(m) = q.msgs.front_mut() {
                            m.len -= consume;
                            if m.len == 0 {
                                q.msgs.pop_front();
                            }
                        }
                        stream.buffered[my_end]
                            .fetch_sub(consume, core::sync::atomic::Ordering::Release);
                        q.out_gen += 1;
                    }
                    if false && mo_consumed > 0 && !peek && mo_diag_pid() {
                        static MOR: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        if MOR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 60000 {
                            crate::dprintln!(
                                "[mo] R pid={} st={:#x} dir={} off={} n={} h={:#018x} b={:02x?}",
                                diag_pid, Arc::as_ptr(&stream) as usize, my_end, mo_r_off, n,
                                mo_r_hash, &buf[..n.min(20)]
                            );
                        }
                    }
                    let do_log = diag_pid == 3;
                    // TEMP-DIAG (network-service launch): unix stream enqueue/dequeue
                    // on endpoint pids 4 (browser) and TRACE_NET_PID.
                    let np = crate::syscalls::TRACE_NET_PID
                        .load(core::sync::atomic::Ordering::Relaxed);
                    let do_ux = diag_pid == 4 || (np != 0 && diag_pid == np);
                    let n_log = n;
                    drop(q);
                    drop(s);
                    if do_ux {
                        static UR: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        if UR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 20000 {
                            crate::dprintln!(
                                "[uxrd] pid={} st={:#x} end={} n={} msg_len={} peek={} prev={:02x?}",
                                diag_pid,
                                Arc::as_ptr(&stream) as usize,
                                my_end,
                                n,
                                msg_len,
                                peek,
                                &buf[..n.min(24)]
                            );
                        }
                    }
                    // A writer that found the ring full parked on PipeWait.
                    // Draining is what makes room, so this is its wake-up; a
                    // blocking write larger than the ring (sendfile) never
                    // completes without it.
                    if !peek {
                        crate::tasks::wake_pipe_waiters();
                    }
                    if do_log {
                        crate::dprintln!("[dbus-read] n={} preview={:?}", n_log, &buf[..n_log.min(32)]);
                    }
                    return Ok((n, msg_len));
                }
            }
            // EOF once drained: peer gone or peer SHUT_WR, or our own
            // SHUT_RD (queued data above stays readable first).
            if stream.peer_write_closed(my_end)
                || stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire) & 1 != 0
            {
                static UE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if UE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2000 {
                    let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
                    crate::dprintln!(
                        "[uxeof] pid={} tid={} st={:#x} end={} via=read peer_open={} self_shut={} peer_shut={}",
                        diag_pid, tid, Arc::as_ptr(&stream) as usize, my_end,
                        stream.peer_open(my_end) as u8,
                        stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire),
                        stream.shutdown[my_end ^ 1].load(core::sync::atomic::Ordering::Acquire)
                    );
                }
                return Ok((0, 0));
            }
        }
        if nonblock || sock_timeout_expired(deadline) {
            // TEMP-DIAG (mojo lost-wake): traced reader about to EAGAIN/park;
            // show which unix stream+end so we can pair it against the peer's
            // write side and detect an end/fd mismatch. REMOVE after diagnosis.
            let np = crate::syscalls::TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
            let p = crate::tasks::get_current_pid();
            if p == 4 || (np != 0 && p == np) {
                static NS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                let (stp, end, qsz) = {
                    let s = sock.lock();
                    match &s.kind {
                        crate::syscalls::net::SockKind::Connected(st, e) => {
                            let c = st.bufs[*e].lock().count;
                            (Arc::as_ptr(st) as usize, *e, c)
                        }
                        _ => (0, 99usize, 0usize),
                    }
                };
                if NS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 600 {
                    crate::dprintln!(
                        "[uxpark] pid={} st={:#x} end={} myq={} nb={} -> EAGAIN/PARK",
                        p, stp, end, qsz, nonblock
                    );
                }
            }
            return Err(EAGAIN);
        }
        if deadline == u64::MAX {
            block_current_thread(PendingBlock::PipeWait);
        } else {
            block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
        }
    }
}

/// Blocking write used by vfs write paths.
pub fn sock_write(
    sock: &Arc<SpinLock<SockInner>>,
    buf: &[u8],
    nonblock: bool,
) -> Result<usize, u64> {
    // TEMP-DIAG (ffspin): rate-limited write trace; REMOVE after diagnosis.
    let wpid = crate::tasks::get_current_pid();
    if wpid == 8 || wpid == 10 {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 80 {
            let r = sock_write_inner(sock, buf, nonblock);
            crate::dprintln!("[ffwrite] n={} pid={} sock={:#x} len={} -> {:?}", n, wpid, Arc::as_ptr(sock) as *const () as usize, buf.len(), r);
            return r;
        }
        return sock_write_inner(sock, buf, nonblock);
    }
    sock_write_inner(sock, buf, nonblock)
}

/// Peer-closed predicate for stream sends (Linux `unix_stream_sendmsg`
/// EPIPE conditions): our own write side shut down, peer fully closed
/// (last SockInner dropped), or peer read side shut down (SHUT_RD --
/// its readers are gone, so queued bytes would never be consumed;
/// data already in the ring stays readable by the peer).
fn unix_send_peer_closed(stream: &UnixStream, my_end: usize) -> bool {
    let peer = my_end ^ 1;
    stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire) & 2 != 0
        || !stream.peer_open(my_end)
        || stream.shutdown[peer].load(core::sync::atomic::Ordering::Acquire) & 1 != 0
}

/// One chunk transfer into the peer direction's ring buffer -- the
/// inner step of Linux `unix_stream_sendmsg` for SOCK_STREAM: copy
/// `min(buf.len(), free space)` bytes (wrap-aware) and queue them as
/// one RingMsg, so a stream write larger than the ring transfers in
/// ring-sized chunks instead of never fitting at all. SCM_RIGHTS fds
/// (`fds`, when Some) move into this chunk's RingMsg only when n > 0
/// bytes were actually copied -- a would-block or EPIPE attempt
/// consumes none, so a blocking retry still carries them on its
/// first chunk. An fd-only sendmsg (empty buf, non-empty fds) queues
/// a zero-length RingMsg carrying the fds (existing behaviour); an
/// empty buf with no fds queues nothing and returns Ok(0) (a 0-byte
/// write previously queued a no-fd zero-length message that
/// `sock_read_inner` could never consume -- a permanent wedge).
///
/// Returns Ok(n) with n > 0 copied, Ok(0) for the empty cases above,
/// Err(EAGAIN) when the ring is full (nothing copied; the caller
/// parks if blocking), or Err(EPIPE) when the peer is closed for
/// writing. No locks are held on return.
fn unix_stream_send_chunk(
    stream: &Arc<UnixStream>,
    my_end: usize,
    buf: &[u8],
    fds: &mut Option<Vec<Arc<SpinLock<OpenFile>>>>,
) -> Result<usize, u64> {
    let diag_pid = crate::tasks::get_current_pid();
    let diag_np = crate::syscalls::TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
    let diag_ux = diag_pid == 4 || (diag_np != 0 && diag_pid == diag_np);
    if unix_send_peer_closed(stream, my_end) {
        static UEP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if UEP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2000 {
            let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
            crate::dprintln!(
                "[uxepipe] pid={} tid={} st={:#x} end={} peer_open={} self_shut={} peer_shut={}",
                diag_pid, tid, Arc::as_ptr(stream) as usize, my_end,
                stream.peer_open(my_end) as u8,
                stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire),
                stream.shutdown[my_end ^ 1].load(core::sync::atomic::Ordering::Acquire)
            );
        }
        return Err(super::EPIPE);
    }
    let sender_cred = current_ucred();
    let peer = my_end ^ 1;
    let mut q = stream.bufs[peer].lock();
    if buf.is_empty() {
        if let Some(v) = fds {
            if !v.is_empty() {
                q.msgs.push_back(RingMsg {
                    len: 0,
                    fds: core::mem::take(v),
                    cred: sender_cred,
                });
                q.in_gen += 1;
                stream.buffered[peer]
                    .store(q.count, core::sync::atomic::Ordering::Release);
                let fdonly_n = q.msgs.back().map_or(0, |m| m.fds.len());
                drop(q);
                if diag_ux {
                    static UW0: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    if UW0.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 20000 {
                        crate::dprintln!(
                            "[uxwr] pid={} st={:#x} end={} n=0 nfds={} fdonly=1",
                            diag_pid, Arc::as_ptr(stream) as usize, my_end, fdonly_n
                        );
                    }
                }
                crate::tasks::wake_pipe_waiters();
                wake_socket_id(unix_wake_id(stream, peer));
            }
        }
        return Ok(0);
    }
    let space = RING_BUF_SIZE - q.count;
    if space == 0 {
        return Err(EAGAIN);
    }
    let n = buf.len().min(space);
    // Copy into ring at tail, wrap-aware. Zero heap allocation on hot path.
    let mut written = 0;
    let mut tail = q.tail;
    while written < n {
        let chunk = (RING_BUF_SIZE - tail).min(n - written);
        q.buf[tail..tail + chunk].copy_from_slice(&buf[written..written + chunk]);
        tail = (tail + chunk) % RING_BUF_SIZE;
        written += chunk;
    }
    q.tail = tail;
    q.count += n;
    let chunk_fds = match fds {
        Some(v) => core::mem::take(v),
        None => Vec::new(),
    };
    let nfds = chunk_fds.len();
    q.msgs.push_back(RingMsg { len: n, fds: chunk_fds, cred: sender_cred });
    q.in_gen += 1;
    let mo_w_off = q.wr_off;
    q.wr_off += n as u64;
    q.wr_hash = fnv1a64(q.wr_hash, &buf[..n]);
    let mo_w_hash = q.wr_hash;
    stream.buffered[peer]
        .store(q.count, core::sync::atomic::Ordering::Release);
    drop(q);
    // TEMP-DIAG (mojo stream integrity): per-chunk write hash.
    if false && mo_diag_pid() {
        static MOW: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        if MOW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 60000 {
            crate::dprintln!(
                "[mo] W pid={} st={:#x} dir={} off={} n={} nfds={} h={:#018x} b={:02x?}",
                diag_pid, Arc::as_ptr(stream) as usize, peer, mo_w_off, n, nfds,
                mo_w_hash, &buf[..n.min(20)]
            );
        }
    }
    // TEMP-DIAG (network-service launch): unix stream enqueue trace.
    if false && diag_ux {
        static UW: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        if UW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 20000 {
            crate::dprintln!(
                "[uxwr] pid={} st={:#x} end={} n={} nfds={} prev={:02x?}",
                diag_pid,
                Arc::as_ptr(stream) as usize,
                my_end,
                n,
                nfds,
                &buf[..n.min(24)]
            );
        }
    }
    crate::tasks::wake_pipe_waiters();
    wake_socket_id(unix_wake_id(stream, peer));
    Ok(n)
}

fn sock_write_inner(
    sock: &Arc<SpinLock<SockInner>>,
    buf: &[u8],
    nonblock: bool,
) -> Result<usize, u64> {
    let _span = crate::prof::span(crate::prof::P::UnixSend);
    let (stream, my_end) = {
        let s = sock.lock();
        match &s.kind {
            SockKind::Connected(st, e) => (st.clone(), *e),
            // Linux: a send/write on a stream socket with no peer is
            // ENOTCONN (unix_stream_sendmsg), and an unconnected
            // datagram socket has no destination address
            // (unix_dgram_sendmsg -> EDESTADDRREQ). ENOTSOCK means the
            // fd is not a socket at all, which cannot happen here.
            SockKind::Unbound | SockKind::Listening { .. } => {
                let is_dgram = s.sock_type == SOCK_DGRAM as u16
                    || s.sock_type == SOCK_SEQPACKET as u16;
                return Err(if is_dgram { EDESTADDRREQ } else { super::ENOTCONN });
            }
        }
    };
    // Linux stream semantics: transfer as much as fits, park on
    // PipeWait while the ring is full (reader drains wake via
    // wake_pipe_waiters), and only return short when nonblocking
    // with no space or when the peer closes after partial progress.
    // Never park forever on a write larger than the ring, and never
    // report EAGAIN after bytes already copied (the caller would
    // re-send them, duplicating the stream). No fds ride a plain
    // write; the Option stays None.
    let deadline = sock_deadline_us(sock.lock().sndtimeo_us);
    let mut no_fds: Option<Vec<Arc<SpinLock<OpenFile>>>> = None;
    let mut done = 0usize;
    let result = loop {
        match unix_stream_send_chunk(&stream, my_end, &buf[done..], &mut no_fds) {
            Ok(n) => {
                done += n;
                if done == buf.len() || n == 0 {
                    break Ok(done);
                }
            }
            Err(e) if e == super::EPIPE && done > 0 => break Ok(done),
            Err(e) if e == EAGAIN && !nonblock => {
                if done == 0 && sock_timeout_expired(deadline) {
                    break Err(e);
                }
                if deadline == u64::MAX {
                    block_current_thread(PendingBlock::PipeWait);
                } else {
                    block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
                }
            }
            Err(e) => {
                if e == EAGAIN && done > 0 {
                    break Ok(done);
                }
                break Err(e);
            }
        }
    };
    if let Ok(n) = result {
        let do_log = crate::tasks::current_thread()
            .map(|t| crate::tasks::thread_process(&t).lock().pid).unwrap_or(0) == 10;
        if do_log {
            crate::dprintln!("[epiphany-write] len={} preview={:?}", n, &buf[..n.min(32)]);
        }
    }
    result
}

/// Readiness bits for poll/epoll: EPOLLIN | EPOLLOUT.
/// TEMP-DIAG: queued (messages, bytes) per stream direction for epoll-hunt.
/// (MAX, 0, 0, 0) when not a connected stream.
pub fn sock_queue_depths(sock: &Arc<SpinLock<SockInner>>) -> (usize, usize, usize, usize) {
    let s = sock.lock();
    match &s.kind {
        SockKind::Connected(stream, _) => {
            let q0 = stream.bufs[0].lock();
            let q1 = stream.bufs[1].lock();
            (
                q0.msgs.len(),
                q0.count,
                q1.msgs.len(),
                q1.count,
            )
        }
        _ => (usize::MAX, 0, 0, 0),
    }
}

/// Bytes available for `ioctl(FIONREAD)`: for a connected stream socket the
/// queued byte count in this end's receive ring (`bufs[my_end]`, the same
/// queue `sock_read_inner` drains and `sock_readiness` reports); for a
/// listener the pending-accept count; for netlink the size of the next
/// queued message. After SHUT_RD the queued count is still reported:
/// data buffered before the shutdown remains drainable, then EOF.
pub fn sock_fionread(sock: &Arc<SpinLock<SockInner>>) -> i32 {
    let s = sock.lock();
    if s.is_netlink {
        if s.netlink_proto == 0 {
            return s.netlink_rx.front().map(|m| m.len() as i32).unwrap_or(0);
        }
        return 0;
    }
    match &s.kind {
        SockKind::Connected(stream, my_end) => {
            stream.bufs[*my_end].lock().count as i32
        }
        SockKind::Listening { pending, .. } => pending.len() as i32,
        _ => 0,
    }
}


// ---- Per-socket wait queues (Ferrite task/wait.rs shape) ----
//
// Each polled socket owns a wait queue; net::poll activity wakes only
// queues whose socket became ready (targeted, vs the legacy global
// PIPE_WAIT_QUEUE broad wake). Entries are created lazily on first
// park and hold only a Weak ref to the socket: a strong Arc here
// retained InetInner/SockInner past close(), suppressing their Drop
// (no FIN, no unix EOF) for every ever-polled socket. The fd table
// keeps the socket alive while it is open; dead entries are pruned
// in wake_ready_sockets and replaced in socket_wq_for on id recycle.

pub enum PollSockKind {
    Inet(Weak<SpinLock<InetInner>>),
    Udp(Weak<SpinLock<UdpInner>>),
    Unix(Weak<SpinLock<SockInner>>),
}

fn poll_sock_kind_alive(kind: &PollSockKind) -> bool {
    match kind {
        PollSockKind::Inet(w) => w.upgrade().is_some(),
        PollSockKind::Udp(w) => w.upgrade().is_some(),
        PollSockKind::Unix(w) => w.upgrade().is_some(),
    }
}

/// Wake-key for a connected unix stream end the receiver parks on:
/// stream ptr with the end index in low bits (odd ids; listener sock
/// ptrs are even — disjoint by construction).
pub fn unix_wake_id(stream: &Arc<UnixStream>, end: usize) -> u64 {
    (Arc::as_ptr(stream) as u64) | ((end as u64) << 1) | 1
}

pub struct SockWqEntry {
    pub kind: PollSockKind,
    pub q: SpinLock<alloc::collections::VecDeque<crate::tasks::ThreadHandle>>,
    pub gen_ctr: core::sync::atomic::AtomicU64,
}

pub static SOCK_WQS: SpinLock<alloc::collections::BTreeMap<u64, Arc<SockWqEntry>>> =
    SpinLock::named("SOCK_WQS", alloc::collections::BTreeMap::new());

pub fn socket_wq_for(id: u64, kind: PollSockKind) -> Arc<SockWqEntry> {
    let dead = {
        let g = SOCK_WQS.lock();
        match g.get(&id) {
            Some(e) if poll_sock_kind_alive(&e.kind) => return e.clone(),
            Some(e) => Some(e.clone()),
            None => None,
        }
    };
    if let Some(old) = dead {
        // Id recycled from a dead socket: wake stranded waiters of
        // the old entry (its own queue, not a map lookup), then drop
        // it from the map iff still mapped, and insert a fresh entry.
        {
            let _sched_guard = crate::tasks::SCHEDULER.lock();
            wake_sock_entry(&old);
        }
        let mut g = SOCK_WQS.lock();
        match g.get(&id) {
            Some(e) if poll_sock_kind_alive(&e.kind) => return e.clone(),
            Some(e) if Arc::ptr_eq(e, &old) => {
                g.remove(&id);
            }
            _ => {}
        }
    }
    let mut g = SOCK_WQS.lock();
    if let Some(e) = g.get(&id) {
        if poll_sock_kind_alive(&e.kind) {
            return e.clone();
        }
    }
    let e = Arc::new(SockWqEntry {
        kind,
        q: SpinLock::new(alloc::collections::VecDeque::new()),
        gen_ctr: core::sync::atomic::AtomicU64::new(0),
    });
    g.insert(id, e.clone());
    e
}

pub fn socket_wq_lookup(id: u64) -> Option<Arc<SockWqEntry>> {
    SOCK_WQS.lock().get(&id).cloned()
}

pub fn socket_wq_is_empty() -> bool {
    SOCK_WQS.lock().is_empty()
}

pub fn socket_wq_snapshot() -> alloc::vec::Vec<(u64, Arc<SockWqEntry>)> {
    SOCK_WQS.lock().iter().map(|(k, v)| (*k, v.clone())).collect()
}


/// Ready-event bitmask (`EPOLLIN`/`EPOLLOUT`/`EPOLLHUP`/`EPOLLERR`) for
/// socket wait-queue entry `e` (Linux `__poll_t` key semantics).
pub fn sock_entry_events(e: &SockWqEntry) -> u32 {
    match &e.kind {
        // Dead socket (Weak upgrade miss): never ready; the entry is
        // pruned by wake_ready_sockets.
        PollSockKind::Inet(w) => w.upgrade().map_or(0, |inet| inet_readiness(&inet)),
        PollSockKind::Udp(w) => w.upgrade().map_or(0, |udp| {
            let (r, wr) = udp_readiness(&udp);
            let mut m = 0u32;
            if r {
                m |= 0x0001; // EPOLLIN
            }
            if wr {
                m |= 0x0004; // EPOLLOUT
            }
            m
        }),
        PollSockKind::Unix(w) => w.upgrade().map_or(0, |sock| sock_readiness(&sock)),
    }
}

pub fn sock_entry_ready(e: &SockWqEntry) -> bool {
    sock_entry_events(e) != 0
}

/// Wake every waiter parked on socket `id` (targeted wake; waiters
/// re-scan readiness on resume — level-triggered correctness).
/// Remove `cur` from socket `id`'s wait queue (self-remove on
/// park resume; see remove_self_from_wait_queue).
pub fn socket_wq_remove(id: u64, cur: &crate::tasks::ThreadHandle) {
    if let Some(entry) = socket_wq_lookup(id) {
        entry.q.lock().retain(|t| !alloc::sync::Arc::ptr_eq(t, cur));
    }
}

/// Drain + claim-wake `entry` waiters (all events). Caller must hold SCHEDULER.
fn wake_sock_entry(entry: &SockWqEntry) {
    wake_sock_entry_mask(entry, u32::MAX);
}

/// Drain + claim-wake `entry` waiters matching `ready` (Linux `wake_up_poll`
/// `__poll_t` key semantics). Waiters whose `SocketWait.events` does not
/// intersect `ready` stay queued at 0% CPU instead of spinning every tick
/// (e.g. a `POLLIN` waiter on a writable Unix socket). Caller must hold SCHEDULER.
fn wake_sock_entry_mask(entry: &SockWqEntry, ready: u32) {
    let waiters: alloc::vec::Vec<crate::tasks::ThreadHandle> = {
        let mut q = entry.q.lock();
        if q.is_empty() {
            return;
        }
        if ready == u32::MAX {
            core::mem::take(&mut *q).into_iter().collect()
        } else {
            let mut wake = alloc::vec::Vec::new();
            let mut keep = alloc::collections::VecDeque::new();
            while let Some(t) = q.pop_front() {
                let want = match t.try_lock().and_then(|g| g.pending_block.clone()) {
                    Some(crate::tasks::PendingBlock::SocketWait { events, .. }) => events,
                    _ => u32::MAX,
                };
                if (want & ready) != 0 {
                    wake.push(t);
                } else {
                    keep.push_back(t);
                }
            }
            *q = keep;
            wake
        }
    };
    if waiters.is_empty() {
        return;
    }
    crate::tasks::FD_ACTIVITY_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    entry.gen_ctr.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // Claim-gated wake (see wake_pipe_waiters): only waiters still
    // parked (pending_block Some) transition to runnable here. A
    // waiter already claimed by another path and still lingering in
    // the queue until self-removal must not be enqueued again.
    let claimed: alloc::vec::Vec<crate::tasks::ThreadHandle> = waiters
        .into_iter()
        .filter(|t| {
            let mut g = t.lock();
            let claimed = g.pending_block.is_some();
            if claimed {
                g.pending_block = None;
            }
            claimed
        })
        .collect();
    for t in &claimed {
        crate::sched::wake_to_local(t, 4);
    }
}

pub fn wake_socket_id(id: u64) {
    // Serialize with the tick park arms under SCHEDULER (like
    // wake_pipe_waiters): without it a targeted wake can drain the
    // queue between a parking thread's push_back and its readiness
    // recheck pop_back (unwrap panic + lost wakeup).
    let _sched_guard = crate::tasks::SCHEDULER.lock();
    let Some(entry) = socket_wq_lookup(id) else { return };
    // TEMP-DIAG (mojo drain): log targeted socket wakes for traced pids.
    let np = crate::syscalls::TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
    let p = crate::tasks::get_current_pid();
    if p == 4 || (np != 0 && p == np) {
        static UXW: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if UXW.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2000 {
            crate::dprintln!(
                "[uxwake] pid={} id={:#x} stream={} end={} odd={}",
                p, id, id & !1, (id >> 1) & 1, id & 1
            );
        }
    }
    wake_sock_entry(&entry);
}

/// After net activity: wake queues whose socket became ready, and
/// prune entries whose socket died (Weak no longer upgrades).
pub fn wake_ready_sockets() {
    for (id, e) in socket_wq_snapshot() {
        if !poll_sock_kind_alive(&e.kind) {
            // Wake stranded parkers (fd closed under a parked poll;
            // they rescan to POLLNVAL/EOF) and remove the entry iff
            // still mapped to it (id-recycle guard). SCHEDULER is
            // held across wake+remove (park-arm serialisation);
            // SOCK_WQS is taken inside it (established order).
            let _sched_guard = crate::tasks::SCHEDULER.lock();
            wake_sock_entry(&e);
            let mut g = SOCK_WQS.lock();
            if g.get(&id).map_or(false, |cur| Arc::ptr_eq(cur, &e)) {
                g.remove(&id);
            }
            continue;
        }
        let ready = sock_entry_events(&e);
        if ready != 0 {
            let _sched_guard = crate::tasks::SCHEDULER.lock();
            wake_sock_entry_mask(&e, ready);
        }
    }
}

pub fn sock_readiness(sock: &Arc<SpinLock<SockInner>>) -> u32 {
    let s = sock.lock();
    if s.is_netlink {
        // Route replies live in the per-socket queue; uevents are shared.
        let readable = if s.netlink_proto == 0 {
            !s.netlink_rx.is_empty()
        } else {
            crate::drivers::uevent::has_pending()
        };
        let mut rev = 0;
        if readable { rev |= EPOLLIN; }
        rev |= EPOLLOUT;
        return rev;
    }
    match &s.kind {
        SockKind::Connected(stream, my_end) => {
            let q = stream.bufs[*my_end].lock();
            let mut rev = 0;
            let peer_open = stream.peer_open(*my_end);
            let my_shutdown = stream.shutdown[*my_end].load(core::sync::atomic::Ordering::Acquire);
            // Readable if there's data (and not read-shut down) or peer closed (EOF).
            // A queued fd-only message (zero payload bytes) is also readable:
            // readiness keys on the message queue, not just the byte count.
            let has_fd_msg = q.msgs.front().map(|m| !m.fds.is_empty()).unwrap_or(false);
            // Drain semantics: data queued before SHUT_RD stays readable;
            // with the queue empty, own SHUT_RD is itself EOF-readable.
            if q.count > 0 || has_fd_msg {
                rev |= EPOLLIN;
            } else if my_shutdown & 1 != 0 {
                rev |= EPOLLIN | EPOLLRDHUP;
            }
            if !peer_open {
                rev |= EPOLLIN | EPOLLHUP | EPOLLRDHUP;
            } else if stream.shutdown[*my_end ^ 1].load(core::sync::atomic::Ordering::Acquire) & 2 != 0 {
                // Peer SHUT_WR: EOF + RDHUP (HUP is for full close).
                rev |= EPOLLIN | EPOLLRDHUP;
            }
            // Writable if peer open, not write-shut down, and tx buffer has space.
            let peer = *my_end ^ 1;
            if peer_open && my_shutdown & 2 == 0
                && stream.buffered[peer]
                    .load(core::sync::atomic::Ordering::Acquire)
                    < SOCK_BUF_LIMIT
            {
                rev |= EPOLLOUT;
            }
            rev
        }
        SockKind::Listening { pending, .. } => {
            let mut rev = 0;
            if !pending.is_empty() {
                rev |= EPOLLIN;
            }
            rev
        }
        _ => 0,
    }
}

fn parse_msghdr(msg_ptr: u64) -> Result<(u64, u64, u64, u64, u64), u64> {
    const MSGHDR_SZ: u64 = 56;
    // Linux ___sys_{send,recv}msg: copy_from_user of the msghdr and of the
    // iovec array faults with EFAULT; an oversized iovlen is EMSGSIZE
    // (__copy_msghdr and import_iovec both cap at UIO_MAXIOV = 1024).
    if msg_ptr == 0 || !crate::memory::space::validate_user_read_range(msg_ptr, MSGHDR_SZ as usize) {
        return Err(super::EFAULT);
    }
    unsafe {
        let iov = *(msg_ptr.wrapping_add(16) as *const u64);
        let iovlen = *(msg_ptr.wrapping_add(24) as *const u64);
        let control = *(msg_ptr.wrapping_add(32) as *const u64);
        let controllen = *(msg_ptr.wrapping_add(40) as *const u64);
        let name = *(msg_ptr as *const u64);
        let namelen = *(msg_ptr.wrapping_add(8) as *const i32);
        // __copy_msghdr: a negative name length is EINVAL, but only when a
        // name pointer was supplied (with a NULL msg_name the length is
        // ignored). The kernel msghdr also clamps to sockaddr_storage (128)
        // for the protocol; the writers below re-read the caller's value and
        // cap their copy, so no clamp is needed here.
        if name != 0 && namelen < 0 {
            return Err(EINVAL);
        }
        if iovlen > 1024 {
            return Err((-(crate::errno::EMSGSIZE.0 as i64)) as u64);
        }
        if !crate::memory::space::validate_user_read_range(iov, (iovlen * 16) as usize) {
            return Err(super::EFAULT);
        }
        Ok((iov, iovlen, control, controllen, msg_ptr))
    }
}

/// Linux `__copy_msghdr` name handling for **sendmsg**: `msg_namelen` is an
/// INPUT length. With `msg_name == NULL` there is no destination and the
/// length is ignored (Linux clears it); otherwise it must be a
/// non-negative sockaddr length (at most `sizeof(sockaddr_storage)` = 128)
/// and the buffer readable for that many bytes (`move_addr_to_kernel`).
/// Protocols may then parse it (UDP destination, unix-dgram destination);
/// stream protocols ignore it but the generic layer still validates it.
fn parse_msghdr_name(msg_ptr: u64) -> Result<(u64, usize), u64> {
    // SAFETY: every caller runs parse_msghdr first, which validated
    // msg_ptr..msg_ptr+56 as a readable user range.
    unsafe {
        let name = *(msg_ptr as *const u64);
        let namelen = *(msg_ptr.wrapping_add(8) as *const i32);
        if name == 0 {
            return Ok((0, 0));
        }
        if namelen < 0 || namelen as usize > 128 {
            return Err(EINVAL);
        }
        let len = namelen as usize;
        if len > 0 && !crate::memory::space::validate_user_read_range(name, len) {
            return Err(super::EFAULT);
        }
        Ok((name, len))
    }
}

/// The tail of Linux `____sys_recvmsg`'s copy-out, run only after a
/// successful receive (err >= 0): `msg_flags` (offset 48, int) and then
/// `msg_controllen` (offset 40, size_t) = bytes of ancillary data actually
/// stored. The source name/length is copied out first by each family path,
/// and only when `msg_name != NULL` (`move_addr_to_user`); with a NULL name
/// `msg_namelen` is never touched.
///
/// # Safety
/// Callers must have run `msghdr_out_ok`, which validates offsets 40..48
/// and 48..52 as writable user ranges.
unsafe fn recvmsg_write_flags_controllen(msg_ptr: u64, msg_flags: i32, controllen: u64) {
    (msg_ptr.wrapping_add(48) as *mut i32).write(msg_flags);
    (msg_ptr.wrapping_add(40) as *mut u64).write(controllen);
}

/// `move_addr_to_user` for an AF_UNIX source address: copy at most
/// `min(*msg_namelen, true length)` bytes of `sockaddr_un` into `name`,
/// then store the true length. `peer` is the sender's bound address key
/// (`SockInner.peer_addr` encoding) or None when it has no address --
/// Linux's `unix_copy_addr` leaves `msg_namelen` at 0 then.
/// Returns false when the name buffer cannot be written (Linux EFAULT).
///
/// # Safety
/// `name` and `namelen_ptr` are user addresses; `namelen_ptr` was validated
/// writable by `msghdr_out_ok` and every write to `name` is validated here.
unsafe fn recvmsg_write_name_unix(name: u64, namelen_ptr: u64, peer: Option<&[u8]>) -> bool {
    let need: usize = match peer {
        Some(k) if !k.is_empty() => match k[0] {
            0 => 2 + k.len(),     // abstract: family + NUL + name
            _ => 2 + k.len() + 1, // pathname: family + path + NUL
        },
        _ => 0,
    };
    let avail = *(namelen_ptr as *const u32) as usize;
    let copy = avail.min(need);
    if copy > 0 && !crate::memory::space::validate_user_write_range(name, copy) {
        return false;
    }
    if copy >= 2 {
        // Reuse the getsockname/getpeername encoder so the bytes and the
        // stored length agree by construction.
        write_unix_sockaddr(name, avail, peer, namelen_ptr);
    } else {
        *(namelen_ptr as *mut u32) = need as u32;
    }
    true
}

/// 46
pub fn sys_sendmsg(fd: u64, msg_ptr: u64, flags: u64) -> u64 {
    // TEMP-DIAG (ffspin): rate-limited entry trace; REMOVE after diagnosis.
    {
        let spid = crate::tasks::get_current_pid();
        if spid == 8 || spid == 10 {
            use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Relaxed);
            if n < 60 {
                crate::dprintln!("[ffsendmsg] n={} pid={} fd={} flags={:#x}", n, spid, fd, flags);
            }
        }
    }
    let (sock, open_file) = match get_sock_and_file(fd as i32) {
        Some(v) => v,
        None => {
            // Try Inet fallback: use inet_write for dgram? For Tcp, sendmsg via write.
            if let Some(inet) = get_inet(fd as i32) {
                let (iov, iovlen, _control, _controllen, _) = match parse_msghdr(msg_ptr) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                // msg_namelen is an input: validate it (and the name
                // buffer it describes) even though TCP ignores the
                // destination -- Linux does this in __copy_msghdr.
                if let Err(e) = parse_msghdr_name(msg_ptr) {
                    return e;
                }
                // TCP is a stream: gather the readable prefix per iov and
                // send the partial total (Linux copy_from_iter semantics).
                let payload = match gather_iov(iov, iovlen, true) {
                    Ok(p) => p,
                    Err(e) => return e,
                };
                if payload.is_empty() { return 0; }
                let nonblock = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
                match inet_write(&inet, &payload, nonblock) {
                    Ok(n) => return n as u64,
                    Err(e) => return e,
                }
            }
            // UDP sendmsg (glibc res_send sends DNS queries here;
            // ENOTSOCK made every getaddrinfo AF_UNSPEC fail EAI_AGAIN
            // in ~100ms -- dnsprobe2 discriminator; FF DNS death chain).
            if let Some(udp) = get_udp(fd as i32) {
                let (iov, iovlen, _control, _controllen, _) = match parse_msghdr(msg_ptr) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                // msg_namelen is an input: with msg_name != NULL it must be
                // a valid sockaddr length and the buffer readable for it.
                // With msg_name == NULL the length is ignored and the
                // connected peer is used below.
                let (name_ptr, name_len) = match parse_msghdr_name(msg_ptr) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                let name_len = name_len as u64;
                // UDP is a datagram: every iov must be fully readable
                // (atomic message; a partial payload is EFAULT).
                let payload = match gather_iov(iov, iovlen, false) {
                    Ok(p) => p,
                    Err(e) => return e,
                };
                if payload.len() > 65535 {
                    return EINVAL;
                }
                let peer = if name_ptr != 0 && name_len >= 2 {
                    match parse_sockaddr_udp(name_ptr, name_len) {
                        Ok(p) => p,
                        Err(e) => return e,
                    }
                } else {
                    match *udp.lock().peer.lock() {
                        Some(p) => p,
                        None => return super::ENOTCONN,
                    }
                };
                *udp.lock().peer.lock() = Some(peer);
                let (handle, icmp, deadline, netns) = {
                    let u = udp.lock();
                    (
                        u.handle,
                        u.icmp,
                        sock_deadline_us(u.sndtimeo_us),
                        Arc::clone(&u.netns),
                    )
                };
                let nonblock = udp.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
                let remote = IpEndpoint::new(peer.0, peer.1);
                loop {
                    crate::net::poll_ns(&netns);
                    let sent = {
                        let mut guard = crate::net::sockets_for(&netns);
                        let set = match guard.as_mut() {
                            Some(s) => s,
                            None => return super::ENOMEM,
                        };
                        if icmp {
                            let sock2 = set.get_mut::<smoltcp::socket::icmp::Socket>(handle);
                            icmp_send(sock2, &payload, peer.0)
                        } else {
                            let sock2 = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
                            if !sock2.is_open() {
                                let port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                                let port = if port == 0 { 49152 } else { port };
                                if sock2.bind(implicit_bind_endpoint(peer.0, port, &netns)).is_err() {
                                    return EINVAL;
                                }
                            }
                            match sock2.send_slice(&payload, remote) {
                                Ok(()) => true,
                                Err(_) => false,
                            }
                        }
                    };
                    if sent {
                        return payload.len() as u64;
                    }
                    if nonblock || sock_timeout_expired(deadline) {
                        return EAGAIN;
                    }
                    if deadline == u64::MAX {
                        block_current_thread(PendingBlock::PipeWait);
                    } else {
                        block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
                    }
                }
            }
            return ENOTSOCK;
        }
    };
    let (iov, iovlen, control, controllen, _) = match parse_msghdr(msg_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // msg_namelen is an input and is validated generically, even though a
    // connected unix socket ignores the destination (Linux __copy_msghdr).
    if let Err(e) = parse_msghdr_name(msg_ptr) {
        return e;
    }

    let is_dgram = {
        let s = sock.lock();
        s.sock_type == SOCK_DGRAM as u16 || s.sock_type == SOCK_SEQPACKET as u16
    };
    // Stream: partial total; datagram/seqpacket: whole message or EFAULT.
    let payload = match gather_iov(iov, iovlen, !is_dgram) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // Control data: SCM_RIGHTS only. Store OpenFile clones so they survive
    // until the receiver collects them. Collected BEFORE the empty-payload
    // check: an fd-only sendmsg (zero payload bytes) is a real message on
    // Linux and must deliver its fds, not be silently dropped.
    let mut fds: Vec<Arc<SpinLock<OpenFile>>> = Vec::new();
    let sender_table: Vec<Option<Arc<SpinLock<OpenFile>>>> = {
        let t = crate::tasks::current_thread().unwrap();
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        p.files.lock().fd_table.clone()
    };
    let mut c = control;
    let cend = control.wrapping_add(controllen);
    while controllen > 0 && c + 16 <= cend {
        if !crate::memory::space::validate_user_read_range(c, 16) {
            return super::EFAULT;
        }
        let clen = unsafe { *(c as *const u64) };
        let clevel = unsafe { *((c + 8) as *const u32) };
        let ctype = unsafe { *((c + 12) as *const u32) };
        // Linux CMSG_OK: a cmsg shorter than its header or overhanging the
        // caller's control buffer fails the whole sendmsg with EINVAL.
        if clen < 16 || c + clen > cend {
            return EINVAL;
        }
        if clevel == SOL_SOCKET {
            match ctype {
                SCM_RIGHTS => {
                    if clen > 16 {
                        let nfds = ((clen - 16) / 4) as usize;
                        // Linux SCM_MAX_FD caps one message at 253 fds.
                        if nfds > 253 {
                            return EINVAL;
                        }
                        if !crate::memory::space::validate_user_read_range(c + 16, nfds * 4) {
                            return super::EFAULT;
                        }
                        for i in 0..nfds {
                            let sfd = unsafe { *((c + 16 + (i * 4) as u64) as *const i32) };
                            // Linux fails the whole sendmsg with EBADF if any
                            // SCM_RIGHTS fd is invalid, and sends nothing.
                            // Collected fds are only referenced (Arc clones),
                            // never closed, so dropping `fds` is the fput
                            // side of that error path.
                            if sfd < 0 {
                                return EBADF;
                            }
                            match sender_table.get(sfd as usize) {
                                Some(Some(of)) => fds.push(of.clone()),
                                _ => return EBADF,
                            }
                        }
                    }
                }
                SCM_CREDENTIALS => {
                    // struct ucred { pid_t pid; uid_t uid; gid_t gid; }
                    // Linux requires exactly CMSG_LEN(sizeof(struct ucred))
                    // = 16-byte header + 12 bytes of data.
                    if clen != 28 {
                        return EINVAL;
                    }
                    // Accepted and ignored: credentials are only delivered
                    // to receivers with SO_PASSCRED, which this stack does
                    // not implement.
                }
                // Unknown SOL_SOCKET cmsg type: Linux __scm_send fails it.
                _ => return EINVAL,
            }
        }
        c += clen.div_ceil(8) * 8;
    }
    if payload.is_empty() && fds.is_empty() {
        return 0;
    }
    let _ = open_file;

    // Netlink route sockets: dump/ACK routing. bwrap's rtnl helpers use
    // sendmsg; without this they got EPIPE below and fell back to ioctls.
    let (is_nl, nl_proto) = { let g = sock.lock(); (g.is_netlink, g.netlink_proto) };
    if is_nl && nl_proto == 0 {
        netlink_route_send(&sock, &payload);
        return payload.len() as u64;
    }

    // Connected-stream extraction. netlink was handled above. Linux:
    // sending on a socket with no peer is ENOTCONN (unix_stream_sendmsg),
    // or EDESTADDRREQ for an unconnected datagram socket
    // (unix_dgram_sendmsg with no destination address).
    let (stream, my_end) = {
        let s = sock.lock();
        match &s.kind {
            SockKind::Connected(st, e) => (st.clone(), *e),
            SockKind::Unbound | SockKind::Listening { .. } => {
                return if is_dgram { EDESTADDRREQ } else { super::ENOTCONN };
            }
        }
    };
    // Linux SOCK_STREAM sendmsg: chunked partial writes. Blocking
    // sends loop until the whole payload is queued (parking on
    // PipeWait while the ring is full -- reader drains wake us),
    // nonblocking sends return the short count, or EAGAIN when
    // nothing fits. SCM_RIGHTS fds ride the first chunk that
    // actually copies bytes (an fd-only zero-length message queues
    // as one unit, as before). Peer-closed before any byte: EPIPE +
    // SIGPIPE unless MSG_NOSIGNAL (matching sys_write's
    // handle_sigpipe); peer-closed after partial progress: short
    // count, no signal.
    let mut fds_opt = Some(fds);
    let mut done = 0usize;
    loop {
        match unix_stream_send_chunk(&stream, my_end, &payload[done..], &mut fds_opt) {
            Ok(n) => {
                done += n;
                if done == payload.len() || n == 0 {
                    return done as u64;
                }
            }
            Err(e) if e == super::EPIPE => {
                if done > 0 {
                    return done as u64;
                }
                if flags as i32 & MSG_NOSIGNAL == 0 {
                    return super::handle_sigpipe();
                }
                return super::EPIPE;
            }
            Err(e) if e == EAGAIN => {
                let nonblock = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
                if nonblock {
                    if done > 0 {
                        return done as u64;
                    }
                    return EAGAIN;
                }
                block_current_thread(PendingBlock::PipeWait);
            }
            Err(e) => return e,
        }
    }
}

/// 307 sendmmsg(fd, msgvec, vlen, flags)
///
/// Loops `sys_sendmsg` over each `struct mmsghdr` (64 bytes on x86_64:
/// the 56-byte msghdr plus `msg_len` at offset 56). Returns the number
/// of messages sent; stops at the first error, returning the count
/// already sent when at least one message succeeded, otherwise the
/// error itself — Linux `__sys_sendmmsg` semantics. Per-message results
/// are stored back: `msg_len` (offset 56) = bytes sent by that message,
/// `msg_flags` (offset 48) = 0 (our sendmsg never reports MSG_CTRUNC
/// and similar flags).
///
/// Deviations (documented, minimal): the whole msgvec array is validated
/// readable+writable before any send, so a bad pointer is EFAULT with
/// nothing sent, where Linux copies each element as it goes and faults
/// per-element; MSG_WAITFORONE is ignored (treated as 0 — blocking
/// sends already wait per message inside sys_sendmsg, so the only
/// difference is for nonblocking sockets where Linux would wait for
/// the first message to become sendable before attempting the rest).
///
/// # Safety
/// The msgvec range is validated readable and writable below before any
/// element pointer is dereferenced or written.
pub fn sys_sendmmsg(fd: u64, msgvec: u64, vlen: u32, flags: u64) -> u64 {
    const MMSGHDR_SZ: usize = 64;
    if vlen == 0 {
        return 0;
    }
    let total = (vlen as usize).checked_mul(MMSGHDR_SZ);
    let total = match total {
        Some(t) => t,
        None => return EFAULT,
    };
    if msgvec == 0
        || !crate::memory::space::validate_user_read_range(msgvec, total)
        || !crate::memory::space::validate_user_write_range(msgvec, total)
    {
        return EFAULT;
    }
    let mut sent: u64 = 0;
    for i in 0..vlen as u64 {
        let elem = msgvec.wrapping_add(i * MMSGHDR_SZ as u64);
        let r = sys_sendmsg(fd, elem, flags);
        if (r as i64) < 0 {
            return if sent > 0 { sent } else { r };
        }
        unsafe {
            (elem.wrapping_add(48) as *mut i32).write_unaligned(0);
            (elem.wrapping_add(56) as *mut u32).write_unaligned(r.min(u32::MAX as u64) as u32);
        }
        sent += 1;
    }
    sent
}

/// 299 recvmmsg(fd, msgvec, vlen, flags, timeout)
///
/// Loops `sys_recvmsg` over each `struct mmsghdr` (64 bytes on x86_64:
/// the 56-byte msghdr plus `msg_len` at offset 56, exactly the sendmmsg
/// layout). Returns the number of messages received; on the first error
/// returns the count already received when at least one succeeded,
/// otherwise the error itself -- Linux `__sys_recvmmsg` semantics.
/// `timeout` is a *relative* timespec: on EAGAIN the call parks in
/// one-tick sleeps until data arrives or the deadline expires, then
/// returns EAGAIN with nothing received. MSG_WAITFORONE turns on
/// MSG_DONTWAIT after the first message, like Linux.
///
/// Documented deviation: the whole msgvec array is validated before the
/// first receive rather than per element.
pub fn sys_recvmmsg(fd: u64, msgvec: u64, vlen: u32, flags: u64, timeout_ptr: u64) -> u64 {
    const MMSGHDR_SZ: usize = 64;
    const MSG_WAITFORONE: u64 = 0x10000;
    const MSG_TRUNC: i32 = 0x20;
    const UIO_MAXIOV: u32 = 1024;
    if vlen == 0 {
        return 0;
    }
    // Linux caps the count at UIO_MAXIOV (like sendmmsg).
    let vlen = vlen.min(UIO_MAXIOV);
    let total = match (vlen as usize).checked_mul(MMSGHDR_SZ) {
        Some(t) => t,
        None => return EFAULT,
    };
    if msgvec == 0
        || !crate::memory::space::validate_user_read_range(msgvec, total)
        || !crate::memory::space::validate_user_write_range(msgvec, total)
    {
        return EFAULT;
    }
    // Relative timeout on CLOCK_MONOTONIC (the only base recvmmsg uses).
    let deadline = if timeout_ptr != 0 {
        if !crate::memory::space::validate_user_read_range(timeout_ptr, 16) {
            return EFAULT;
        }
        let mut tsb = [0u8; 16];
        if crate::memory::uaccess::copy_from_user(&mut tsb, timeout_ptr).is_err() {
            return EFAULT;
        }
        let sec = i64::from_ne_bytes(tsb[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(tsb[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        let rel_ns = (sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec as u64);
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        now.saturating_add(rel_ns.saturating_add(999_999) / 1_000_000)
    } else {
        u64::MAX
    };
    let mut received: u64 = 0;
    // With a timeout the wait is driven by the loop below (poll + deadline),
    // so the individual receives must not block past it; a blocking socket
    // without a timeout lets sys_recvmsg park normally.
    let mut flags = if deadline != u64::MAX { flags | 0x40 } else { flags };
    while received < vlen as u64 {
        let elem = msgvec.wrapping_add(received * MMSGHDR_SZ as u64);
        let r = sys_recvmsg(fd, elem, flags & !MSG_WAITFORONE);
        if (r as i64) < 0 {
            if received > 0 {
                break;
            }
            if r == EAGAIN && deadline != u64::MAX {
                // A signal interrupts the timeout wait (Linux's schedule
                // timeout is interruptible); report EINTR with nothing
                // received.
                if crate::tasks::signal_ready() != 0 {
                    return crate::syscalls::EINTR;
                }
                let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
                if now >= deadline {
                    return EAGAIN;
                }
                // Discrete wait: park one tick (or until the deadline) and
                // retry; the ring/socket wake path covers blocking sockets.
                block_current_thread(PendingBlock::Sleep {
                    deadline: deadline.min(now.saturating_add(1)),
                });
                continue;
            }
            return r;
        }
        // SAFETY: msgvec's whole array was validated writable above.
        unsafe {
            (elem.wrapping_add(56) as *mut u32).write_unaligned(r.min(u32::MAX as u64) as u32);
        }
        received += 1;
        if flags & MSG_WAITFORONE != 0 {
            flags |= 0x40; // MSG_DONTWAIT
        }
        // A truncated datagram ends the loop (Linux: msg_data_left).
        let msg_flags = unsafe { (elem.wrapping_add(48) as *const i32).read_unaligned() };
        if msg_flags & MSG_TRUNC != 0 {
            break;
        }
    }
    received
}


pub(super) fn sys_recvmsg(fd: u64, msg_ptr: u64, flags: u64) -> u64 {
#[cfg(feature = "dsp_verbose")]
    // TEMP-DIAG (ffspin): entry+return trace; REMOVE after diagnosis.
    if crate::tasks::get_current_pid() == 8 {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 40 {
            crate::dprintln!("[ffrecvmsg] n={} fd={} flags={:#x} ENTER", n, fd, flags);
            let r = sys_recvmsg_inner(fd, msg_ptr, flags);
            crate::dprintln!("[ffrecvmsg] n={} fd={} -> {}", n, fd, r);
            return r;
        }
        return sys_recvmsg_inner(fd, msg_ptr, flags);
    }
    sys_recvmsg_inner(fd, msg_ptr, flags)
}

/// Install an existing open file description at the lowest free fd.
///
/// SCM_RIGHTS passes the *same* `OpenFile` Arc (OFD sharing, like Linux's
/// `fd_install(new_fd, get_file(fp[i]))`): offset, status flags and the
/// evdev stream stay shared between sender and receiver. Only the fd
/// number and FD_CLOEXEC are per-descriptor.
fn alloc_fd_for_shared(of: Arc<SpinLock<OpenFile>>, cloexec: bool) -> Result<i32, u64> {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return Err(EBADF),
    };
    let proc_tmp = thread.lock().process.clone();
    let mut p = proc_tmp.lock();
    {
        let mut files = p.files.lock();
        for i in 0..files.fd_table.len() {
            if files.fd_table[i].is_none() {
                files.fd_table[i] = Some(of.clone());
                files.fd_cloexec[i] = cloexec;
                return Ok(i as i32);
            }
        }
    }
    p.files.lock().fd_table.push(Some(of));
    p.files.lock().fd_cloexec.push(cloexec);
    Ok((p.files.lock().fd_table.len() - 1) as i32)
}

#[allow(unused_assignments)]
fn sys_recvmsg_inner(fd: u64, msg_ptr: u64, flags: u64) -> u64 {
    // Inet path
    if let Some(inet) = get_inet(fd as i32) {
        let (iov, iovlen, control, controllen, _) = match parse_msghdr(msg_ptr) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if !msghdr_out_ok(msg_ptr) {
            return super::EFAULT;
        }
        // Per-iov writable prefix: only read from the socket what can be
        // delivered, so a faulting iov never loses dequeued stream data
        // (Linux copies skb -> user directly; the rest stays queued).
        let mut caps: Vec<usize> = Vec::with_capacity(iovlen as usize);
        let mut total_len: usize = 0;
        let mut faulted = false;
        for i in 0..iovlen as usize {
            let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
            let l = unsafe {
                *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64)
            } as usize;
            let cap = if l == 0 {
                0
            } else if b == 0 {
                faulted = true;
                0
            } else {
                match writable_prefix(b, l) {
                    Some(n) => {
                        if n < l {
                            faulted = true;
                        }
                        n
                    }
                    None => {
                        faulted = true;
                        0
                    }
                }
            };
            total_len = total_len.saturating_add(cap);
            caps.push(cap);
            if faulted {
                break;
            }
        }
        if total_len == 0 {
            return if faulted { super::EFAULT } else { 0 };
        }
        let mut tmp = alloc::vec![0u8; total_len.min(65536)];
        let nonblock = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let peek = flags as i32 & MSG_PEEK != 0;
        // MSG_WAITALL (Ferrite inet.rs shape): keep reading until the
        // full iov total arrives; EOF short-counts, error after
        // progress returns the partial count, timeout (EAGAIN from
        // SO_RCVTIMEO) likewise. Bounded by the 64K temp cap.
        const MSG_WAITALL: u64 = 0x100;
        let want_all = flags & MSG_WAITALL != 0 && !nonblock && !peek;
        let target = tmp.len();
        let mut n = 0usize;
        loop {
            match inet_read(&inet, &mut tmp[n..], nonblock, peek) {
                Ok(0) => break,
                Ok(m) => {
                    n += m;
                    if !want_all || n >= target {
                        break;
                    }
                }
                Err(e) => {
                    if n > 0 {
                        break;
                    }
                    return e;
                }
            }
        }
        // copy out to iovecs (caps[i] is a writable prefix by construction)
        let mut remaining = &tmp[..n];
        let mut written = 0usize;
        for (i, &cap) in caps.iter().enumerate() {
            if remaining.is_empty() { break; }
            let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
            let take = remaining.len().min(cap);
            if take == 0 { continue; }
            // SAFETY: b..b+cap is writable user memory (writable_prefix)
            // and take <= cap; remaining is a kernel buffer.
            unsafe { core::ptr::copy_nonoverlapping(remaining.as_ptr(), b as *mut u8, take); }
            remaining = &remaining[take..];
            written += take;
        }
        // TCP never fills a source name (inet_recvmsg stores addr_len = 0),
        // so msg_namelen is written 0 -- but only when msg_name != NULL:
        // with a NULL name Linux's move_addr_to_user is never called and
        // msg_namelen is left untouched.
        unsafe {
            if *(msg_ptr as *const u64) != 0 {
                (msg_ptr.wrapping_add(8) as *mut u32).write(0);
            }
            recvmsg_write_flags_controllen(msg_ptr, 0, 0);
            let _ = control; let _ = controllen;
        }
        return written as u64;
    }
    // UDP recvmsg (glibc/musl res_send receive here; without this
    // branch connected UDP recvmsg fell to ENOTSOCK below and every
    // getaddrinfo AF_UNSPEC lookup died EAI_AGAIN in ~95ms while raw
    // recv worked -- dnsprobe2 discriminator, FF DNS death chain).
    if let Some(udp) = get_udp(fd as i32) {
        let (iov, iovlen, control, controllen, _) = match parse_msghdr(msg_ptr) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if !msghdr_out_ok(msg_ptr) {
            return super::EFAULT;
        }
        if iovlen == 0 {
            return 0;
        }
        // Per-iov writable prefix. One extra byte of temp space detects a
        // datagram longer than what can be delivered (MSG_TRUNC); the
        // datagram itself is consumed whole either way.
        let mut caps: Vec<usize> = Vec::with_capacity(iovlen as usize);
        let mut cap_total: usize = 0;
        for i in 0..iovlen as usize {
            let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
            let l = unsafe {
                *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64)
            } as usize;
            let cap = if l == 0 {
                0
            } else if b == 0 {
                0
            } else {
                writable_prefix(b, l).unwrap_or(0)
            };
            cap_total = cap_total.saturating_add(cap);
            caps.push(cap);
            if l != 0 && cap < l {
                break; // fault boundary: later iovs would receive out-of-order data
            }
        }
        let mut tmp = alloc::vec![0u8; cap_total.saturating_add(1).min(65536)];
        let nonblock = udp.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        const MSG_WAITALL2: u64 = 0x100;
        let want_all = flags & MSG_WAITALL2 != 0 && !nonblock;
        let target = tmp.len();
        let mut n = 0usize;
        loop {
            match udp_read(&udp, &mut tmp[n..], nonblock) {
                Ok(0) => break,
                Ok(m) => {
                    n += m;
                    if !want_all || n >= target {
                        break;
                    }
                }
                Err(e) => {
                    if n > 0 {
                        break;
                    }
                    return e;
                }
            }
        }
        let deliver = n.min(cap_total);
        let truncated = n > deliver;
        let mut remaining = &tmp[..deliver];
        let mut written = 0usize;
        for (i, &cap) in caps.iter().enumerate() {
            if remaining.is_empty() {
                break;
            }
            let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
            let take = remaining.len().min(cap);
            if take == 0 {
                continue;
            }
            // SAFETY: b..b+cap is writable user memory (writable_prefix)
            // and take <= cap; remaining is a kernel buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(remaining.as_ptr(), b as *mut u8, take);
            }
            remaining = &remaining[take..];
            written += take;
        }
        // Source name: connected peer (udp_read drops RecvMeta; for a
        // connected socket the peer is the only valid sender).
        let (family, peer) = {
            let u = udp.lock();
            (u.family, *u.peer.lock())
        };
        // move_addr_to_user: the name is copied -- and msg_namelen set to the
        // true sockaddr length (16 for AF_INET, 28 for AF_INET6, v4-mapped
        // when a v4 source arrives on a v6 socket) -- only when the caller
        // supplied msg_name; a NULL name leaves msg_namelen untouched.
        // SAFETY: msg_ptr was validated (56 bytes, readable) by
        // parse_msghdr above; the name buffer itself is validated
        // inside write_inet_sockaddr.
        unsafe {
            let name = *(msg_ptr as *const u64);
            let ep = match peer {
                Some((ip, port)) => IpEndpoint::new(ip, port),
                None => IpEndpoint::new(unspec_addr(family), 0),
            };
            if name != 0 && !write_inet_sockaddr(name, msg_ptr.wrapping_add(8), family, ep) {
                return super::EFAULT;
            }
            let _ = (control, controllen);
            recvmsg_write_flags_controllen(
                msg_ptr,
                if truncated { MSG_TRUNC } else { 0 },
                0,
            );
        }
        return written as u64;
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => {
            // Linux: a bad/closed fd is EBADF; a valid non-socket file is
            // ENOTSOCK. (get_sock conflates the two; distinguish here so
            // callers like libseat see the correct errno.)
            let bad = crate::tasks::current_thread()
                .map(|t| {
                    let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                    match p.files.lock().fd_table.get(fd as usize) {
                        Some(slot) => slot.is_none(),
                        None => true,
                    }
                })
                .unwrap_or(true);
            return if bad { EBADF } else { ENOTSOCK };
        }
    };
    let (iov, iovlen, control, controllen, _) = match parse_msghdr(msg_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !msghdr_out_ok(msg_ptr) {
        return super::EFAULT;
    }
    let peek = flags as i32 & MSG_PEEK != 0;

    // AF_NETLINK recvmsg. glibc's resolver receives route dumps with
    // recvmsg(2), not recvfrom(2) (`__check_pf`, reached from getaddrinfo when
    // a name has both A and AAAA answers). Netlink sockets are never
    // `SockKind::Connected`, so before this branch they fell through to the
    // `_ => return ENOTSOCK` arm below. glibc treats ENOTSOCK from a netlink
    // recv as an impossible state and calls `__libc_message(do_abort, ...)`:
    // "Unexpected error 88 on netlink descriptor N (address family 16)",
    // aborting the process with SIGABRT (exit 134). That is what killed curl
    // on www.example.com while info.cern.ch (A-only answer) succeeded.
    {
        let (is_netlink, proto) = {
            let s = sock.lock();
            (s.is_netlink, s.netlink_proto)
        };
        if is_netlink {
            let nonblock = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
            // Per-iov writable prefixes `(prefix, iov_len)`, computed once
            // outside the pop: faulting a user page must not happen with
            // SOCKETS held.
            let mut caps: Vec<(usize, usize)> = Vec::with_capacity(iovlen as usize);
            for i in 0..iovlen as usize {
                let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
                let l = unsafe {
                    *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64)
                } as usize;
                let cap = if l == 0 {
                    0
                } else if b == 0 {
                    return super::EFAULT;
                } else {
                    match writable_prefix(b, l) {
                        Some(n) => n,
                        None => return super::EFAULT,
                    }
                };
                caps.push((cap, l));
            }
            loop {
                // MSG_PEEK must not consume the datagram (Linux
                // netlink_recvmsg keeps the skb queued); a peek that popped
                // left the following real read with an empty queue.
                let peek = flags as i32 & MSG_PEEK != 0;
                let msg = if proto == 0 {
                    let mut sg = sock.lock();
                    if peek {
                        sg.netlink_rx.front().cloned()
                    } else {
                        sg.netlink_rx.pop_front()
                    }
                } else {
                    crate::drivers::uevent::dequeue()
                };
                let msg = match msg {
                    Some(m) => m,
                    None => {
                        if nonblock {
                            return EAGAIN;
                        }
                        block_current_thread(PendingBlock::PipeWait);
                        continue;
                    }
                };

                // Copy the datagram into the caller's iovecs, truncating
                // to what can be delivered like Linux netlink does
                // (MSG_TRUNC reports the rest).
                let mut written = 0usize;
                for (i, &(cap, l)) in caps.iter().enumerate() {
                    if written >= msg.len() {
                        break;
                    }
                    if l == 0 {
                        continue;
                    }
                    if cap == 0 {
                        break; // fault boundary
                    }
                    let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
                    let take = (msg.len() - written).min(cap);
                    // SAFETY: b..b+cap is writable user memory
                    // (writable_prefix) and take <= cap; msg is a kernel
                    // buffer.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            msg.as_ptr().add(written),
                            b as *mut u8,
                            take,
                        );
                    }
                    written += take;
                    if cap < l {
                        break; // partial iov: next byte would fault
                    }
                }

                // move_addr_to_user for struct sockaddr_nl (12 bytes): copy
                // min(caller length, 12) bytes, then store the true length.
                // A NULL msg_name leaves msg_namelen untouched.
                let mut sa = [0u8; 12];
                sa[0..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
                // pid and groups stay 0: the reply comes from the kernel,
                // and glibc filters messages whose source port is nonzero.
                unsafe {
                    let name = *(msg_ptr as *const u64);
                    if name != 0 {
                        let avail = *(msg_ptr.wrapping_add(8) as *const u32) as usize;
                        let copy = avail.min(sa.len());
                        if copy > 0
                            && !crate::memory::space::validate_user_write_range(name, copy)
                        {
                            return super::EFAULT;
                        }
                        core::ptr::copy_nonoverlapping(sa.as_ptr(), name as *mut u8, copy);
                        *(msg_ptr.wrapping_add(8) as *mut u32) = sa.len() as u32;
                    }
                    recvmsg_write_flags_controllen(
                        msg_ptr,
                        if written < msg.len() { MSG_TRUNC } else { 0 },
                        0,
                    );
                }
                #[cfg(feature = "diag")]
                if written == 0 && (flags as i32 & MSG_TRUNC == 0 || msg.is_empty()) {
                    crate::dprintln!(
                        "[nl-msg-zero] fd={} proto={} flags={:#x} msg_len={} iovlen={} caps={:?}",
                        fd, proto, flags, msg.len(), iovlen, caps
                    );
                }
                return if flags as i32 & MSG_TRUNC != 0 {
                    msg.len() as u64
                } else {
                    written as u64
                };
            }
        }
    }

    let (sock_timeout_deadline, peer_addr, passcred) = {
        let s = sock.lock();
        (sock_deadline_us(s.rcvtimeo_us), s.peer_addr.clone(), s.opts.passcred)
    };
    // Per-iov writable prefixes `(prefix, iov_len)`, computed outside the
    // socket locks: a user-page fault must not happen while holding them.
    let mut iov_caps: Vec<(usize, usize)> = Vec::with_capacity(iovlen as usize);
    for i in 0..iovlen as usize {
        let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
        let l = unsafe {
            *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64)
        } as usize;
        let cap = if b == 0 || l == 0 {
            0
        } else {
            writable_prefix(b, l).unwrap_or(0)
        };
        iov_caps.push((cap, l));
    }
    loop {
        let (mut written, mut fds, mut eof) = (0, Vec::new(), false);
        let mut ux_recv_log: Option<(usize, usize, usize)> = None;
        let mut mo_r_info: Option<(u64, usize, u64, [u8; 16], usize)> = None;
        let mut msg_cred: Option<(u32, u32, u32)> = None;
        let mut truncated = false;
        let mut consumed_zero = false;
        let mut took_fds = false;
        let mut retry = false;
        {
            let s = sock.lock();
            let conn = match &s.kind {
                SockKind::Connected(st, e) => Some((st.clone(), *e)),
                // Linux: recv on a stream or seqpacket socket that is not
                // connected is ENOTCONN (unix_stream_read_generic for
                // TCP_LISTEN; unix_seqpacket_recvmsg requires
                // TCP_ESTABLISHED). A datagram socket has no connectivity
                // requirement -- recv just waits for a datagram
                // (EDESTADDRREQ is send-side only) -- so it takes the same
                // park as an empty receive queue instead of an error.
                // ENOTSOCK is only for a non-socket fd, already rejected
                // by get_sock above.
                SockKind::Unbound | SockKind::Listening { .. } => {
                    if s.sock_type != SOCK_DGRAM as u16 {
                        return super::ENOTCONN;
                    }
                    None
                }
            };
            let (stream, my_end) = match conn {
                Some(pair) => pair,
                None => {
                    let nonblock = s.nonblock || (flags as i32 & MSG_DONTWAIT != 0);
                    drop(s);
                    if nonblock {
                        return EAGAIN;
                    }
                    if sock_timeout_deadline != u64::MAX
                        && sock_timeout_expired(sock_timeout_deadline)
                    {
                        return EAGAIN;
                    }
                    if sock_timeout_deadline == u64::MAX {
                        block_current_thread(PendingBlock::PipeWait);
                    } else {
                        block_current_thread(PendingBlock::PipeWaitDeadline {
                            deadline: sock_timeout_deadline,
                        });
                    }
                    continue;
                }
            };
            let mut q = stream.bufs[my_end].lock();
            if let Some(front) = q.msgs.front() {
                msg_cred = Some(front.cred);
                if front.len > 0 {
                    // Have data: copy from head into caller iovecs, wrap-aware.
                    // Ancillary fds are NOT cloned here: they are taken
                    // (once) only by a consuming read below, so MSG_PEEK
                    // never installs fds and partial reads never redeliver.
                    fds = Vec::new();
                    let to_read = front.len;
                    let mut head = q.head;
                    written = 0;
                    let mut faulted = false;
                    let mut mo_hash = q.rd_hash;
                    let mut mo_head = [0u8; 16];
                    let mut mo_head_len = 0usize;
                    for (i, &(cap, l)) in iov_caps.iter().enumerate() {
                        if written >= to_read {
                            break;
                        }
                        if l == 0 {
                            continue;
                        }
                        if cap == 0 {
                            faulted = true;
                            break;
                        }
                        let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
                        let remaining = to_read - written;
                        let n = remaining.min(cap);
                        // Copy n bytes from head, wrap-aware.
                        let mut copied = 0;
                        let mut h = head;
                        while copied < n {
                            let chunk = (RING_BUF_SIZE - h).min(n - copied);
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    q.buf[h..h + chunk].as_ptr(),
                                    (b as *mut u8).add(copied),
                                    chunk,
                                );
                            }
                            mo_hash = fnv1a64(mo_hash, &q.buf[h..h + chunk]);
                            if mo_head_len < 16 {
                                let t = (16 - mo_head_len).min(chunk);
                                mo_head[mo_head_len..mo_head_len + t]
                                    .copy_from_slice(&q.buf[h..h + t]);
                                mo_head_len += t;
                            }
                            h = (h + chunk) % RING_BUF_SIZE;
                            copied += chunk;
                        }
                        head = h;
                        written += n;
                        if n == remaining {
                            break; // message fully copied
                        }
                        if cap < l {
                            // Partial iov: the next byte would fault.
                            faulted = true;
                            break;
                        }
                    }
                    if faulted && written == 0 {
                        // Nothing could be copied: EFAULT, do not consume.
                        return super::EFAULT;
                    }
                    // Datagram semantics (Linux): a short user buffer
                    // discards the rest of the datagram and reports
                    // MSG_TRUNC; a stream leaves the remainder queued for
                    // the next read.
                    let is_dgram = s.sock_type == SOCK_DGRAM as u16
                        || s.sock_type == SOCK_SEQPACKET as u16;
                    if is_dgram && written < to_read {
                        truncated = true;
                    }
                    if !peek {
                        let consume = if is_dgram { to_read } else { written };
                        if consume > written {
                            // `head` already advanced by `written`; skip the
                            // discarded datagram tail too.
                            q.head = (head + (consume - written)) % RING_BUF_SIZE;
                        } else {
                            q.head = head;
                        }
                        q.count -= consume;
                        if consume > 0 && !peek {
                            ux_recv_log = Some((Arc::as_ptr(&stream) as usize, my_end, consume));
                        }
                        if consume > 0 && !peek {
                            let off = q.rd_off;
                            q.rd_off += consume as u64;
                            q.rd_hash = mo_hash;
                            if !is_dgram {
                                mo_r_info = Some((off, consume, q.rd_hash, mo_head, mo_head_len));
                            }
                        }
                        // Advance front message(s); pop when fully consumed.
                        let mut remaining = consume;
                        while remaining > 0 {
                            if let Some(m) = q.msgs.front_mut() {
                                // First consuming read of this message takes
                                // its fds (exactly once); later partial reads
                                // see an empty list.
                                if fds.is_empty() && !m.fds.is_empty() {
                                    fds = core::mem::take(&mut m.fds);
                                    took_fds = true;
                                }
                                let take = remaining.min(m.len);
                                m.len -= take;
                                remaining -= take;
                                if m.len == 0 {
                                    q.msgs.pop_front();
                                }
                            } else {
                                break;
                            }
                        }
                        stream.buffered[my_end].fetch_sub(
                            consume,
                            core::sync::atomic::Ordering::Release,
                        );
                    }
                    eof = false;
                } else {
                    // Zero-length front message (fd-only sendmsg, or a
                    // queued 0-byte write): a consuming read takes its fds
                    // and pops it — previously this wedged the queue
                    // forever and dropped the fds. A no-fd empty message
                    // is discarded and the loop re-evaluates (retry).
                    if !peek {
                        if let Some(f) = q.msgs.front() {
                            msg_cred = Some(f.cred);
                        }
                        let taken = q.msgs.front_mut().map(|m| core::mem::take(&mut m.fds));
                        q.msgs.pop_front();
                        match taken {
                            Some(tf) if !tf.is_empty() => {
                                fds = tf;
                                took_fds = true;
                                consumed_zero = true;
                            }
                            _ => {
                                retry = true;
                            }
                        }
                    } else {
                        fds = Vec::new();
                    }
                    written = 0;
                    eof = false;
                }
            } else if stream.peer_write_closed(my_end)
                || stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire) & 1 != 0
            {
                // EOF once drained (queued data is handled above):
                // peer gone / peer SHUT_WR / own SHUT_RD.
                static UE2: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if UE2.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2000 {
                    let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
                    crate::dprintln!(
                        "[uxeof] pid={} tid={} st={:#x} end={} via=recvmsg peer_open={} self_shut={} peer_shut={}",
                        crate::tasks::get_current_pid(), tid, Arc::as_ptr(&stream) as usize, my_end,
                        stream.peer_open(my_end) as u8,
                        stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire),
                        stream.shutdown[my_end ^ 1].load(core::sync::atomic::Ordering::Acquire)
                    );
                }
                fds = Vec::new();
                written = 0;
                eof = true;
            } else {
                fds = Vec::new();
                written = 0;
                eof = false;
            }
        }

        if let Some((off, n, h, head, head_len)) = mo_r_info {
            if false && mo_diag_pid() {
                static MOR2: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if MOR2.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 60000 {
                    crate::dprintln!(
                        "[mo] R pid={} st={:#x} dir={} off={} n={} nfds={} h={:#018x} b={:02x?}",
                        crate::tasks::get_current_pid(),
                        ux_recv_log.map(|x| x.0).unwrap_or(0),
                        ux_recv_log.map(|x| x.1).unwrap_or(99),
                        off, n, fds.len(), h, &head[..head_len]
                    );
                }
            }
        }
        if let Some((st_addr, end, consume)) = ux_recv_log {
            let np = crate::syscalls::TRACE_NET_PID.load(core::sync::atomic::Ordering::Relaxed);
            let p = crate::tasks::get_current_pid();
            if false && (p == 4 || (np != 0 && p == np)) {
                static UXM: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if UXM.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 20000 {
                    crate::dprintln!(
                        "[uxrd-msg] pid={} st={:#x} end={} n={} written={}",
                        p, st_addr, end, consume, written
                    );
                }
            }
        }
        if !peek && written > 0 {
            crate::tasks::wake_pipe_waiters();
        }

        // SCM_RIGHTS attach. Fit-before-install (Linux): compute how many
        // fds the control buffer can hold, install only those, and report
        // MSG_CTRUNC when the rest must be dropped (excess fds are closed
        // by dropping their clones — never installed-then-hidden).
        let mut ctrl_used = 0u64;
        let mut msg_flags: i32 = if truncated { MSG_TRUNC } else { 0 };
        // Ancillary data is a best-effort copy-out: deliver as many fds as
        // fit in the writable prefix of the control buffer and report
        // MSG_CTRUNC for the rest (Linux put_cmsg semantics; returning
        // EFAULT here would discard an already-consumed message).
        let attach_space: usize = if control != 0 && controllen > 0 {
            writable_prefix(control, controllen as usize).unwrap_or(0)
        } else {
            0
        };
        // Linux `scm_recv`: SCM_CREDENTIALS (when SO_PASSCRED is set on the
        // receiving socket) comes before SCM_RIGHTS. cmsg_len = CMSG_LEN(12),
        // CMSG_SPACE = 32.
        let mut ctrl_off: usize = 0;
        if passcred {
            if let Some((pid, uid, gid)) = msg_cred {
                if attach_space >= 32 {
                    unsafe {
                        (control as *mut u64).write(28);
                        ((control.wrapping_add(8)) as *mut u32).write(SOL_SOCKET);
                        ((control.wrapping_add(12)) as *mut u32).write(SCM_CREDENTIALS);
                        ((control.wrapping_add(16)) as *mut i32).write(pid as i32);
                        ((control.wrapping_add(20)) as *mut u32).write(uid);
                        ((control.wrapping_add(24)) as *mut u32).write(gid);
                    }
                    ctrl_off = 32;
                    ctrl_used = 32;
                } else {
                    msg_flags |= MSG_CTRUNC;
                }
            }
        }
        let left_space = attach_space.saturating_sub(ctrl_off);
        let attach_fits: usize = if left_space >= 16 { (left_space - 16) / 4 } else { 0 };
        let attach_take: usize = fds.len().min(attach_fits);
        if attach_take < fds.len() {
            msg_flags |= MSG_CTRUNC;
        }
        if attach_take > 0 {
            // Linux SCM_RIGHTS: install the very same open file
            // description (shared offset/flags/evdev stream), refcounted
            // by the fd table; the last close releases it once.
            // FD_CLOEXEC is per-fd and is set only with MSG_CMSG_CLOEXEC
            // (cleared otherwise, like Linux's scm_detach_fds).
            let cloexec = flags as i32 & MSG_CMSG_CLOEXEC != 0;
            let mut new_fds: Vec<i32> = Vec::new();
            for of in fds.iter().take(attach_take) {
                match alloc_fd_for_shared(Arc::clone(of), cloexec) {
                    Ok(nfd) => {
                        // No input_register here: the evdev reader is keyed
                        // by the OpenFile pointer and was registered when
                        // the description was first opened; sharing the
                        // description shares that stream, and the last
                        // close unregisters it.
                        #[cfg(feature = "trace_syscalls")]
                        crate::dprintln!("sys_recvmsg: SCM_RIGHTS shared fd={}", nfd);
                        new_fds.push(nfd);
                    }
                    // Out of fds: Linux stops installing and reports
                    // MSG_CTRUNC for the rest.
                    Err(_) => {
                        msg_flags |= MSG_CTRUNC;
                        break;
                    }
                }
            }
            let cmsg_len = 16 + new_fds.len() * 4;
            let clen = cmsg_len.div_ceil(8) * 8;
            if !new_fds.is_empty() {
                let base = control.wrapping_add(ctrl_off as u64);
                unsafe {
                    (base as *mut u64).write(cmsg_len as u64);
                    ((base.wrapping_add(8)) as *mut u32).write(SOL_SOCKET);
                    ((base.wrapping_add(12)) as *mut u32).write(SCM_RIGHTS);
                    for (i, f) in new_fds.iter().enumerate() {
                        ((base.wrapping_add(16 + (i * 4) as u64)) as *mut i32)
                            .write(*f);
                    }
                }
                let rights_used = if clen <= left_space { clen } else { cmsg_len };
                ctrl_used = (ctrl_off + rights_used) as u64;
            }
        }
        // Linux ____sys_recvmsg copy-out happens only after a successful
        // receive, in this order: source name (only when msg_name != NULL),
        // msg_flags, msg_controllen. A parked or EAGAIN return writes
        // nothing; the retry path (an empty fd-less message discarded
        // inside this loop) is not a return to the caller either. A
        // truncated datagram was consumed, so it is a success even when
        // zero bytes fit into the caller's iovecs.
        if eof || written > 0 || consumed_zero || took_fds || truncated {
            // EOF processed no skb, so Linux's unix_copy_addr runs for every
            // success except EOF: there the name length stays 0.
            let name_src = if eof { None } else { peer_addr.as_deref() };
            unsafe {
                let name = *(msg_ptr as *const u64);
                if name != 0
                    && !recvmsg_write_name_unix(name, msg_ptr.wrapping_add(8), name_src)
                {
                    return super::EFAULT;
                }
                recvmsg_write_flags_controllen(msg_ptr, msg_flags, ctrl_used);
            }
        }
        #[cfg(feature = "dsp_verbose")]
        // TEMP-DIAG (ffspin): return-path detail; REMOVE after diagnosis.
        if crate::tasks::get_current_pid() == 8 {
            use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Relaxed);
            if n < 40 {
                crate::dprintln!("[ffrecvret] n={} fd={} written={} eof={} consumed_zero={} took_fds={} fds_len={} peek={}", n, fd, written, eof, consumed_zero, took_fds, fds.len(), peek);
            }
        }
        if eof {
            return 0;
        }
        if written > 0 || consumed_zero || took_fds || truncated {
            return written as u64;
        }
        if retry {
            continue;
        }
        let nonblock = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        if nonblock {
            return EAGAIN;
        }
        // SO_RCVTIMEO deadline for the park (Ferrite shape): expiry
        // with no data returns EAGAIN at the top-of-loop recheck via
        // the tick sweep wake; track the deadline across iterations.
        let deadline = sock_timeout_deadline;
        if deadline != u64::MAX && sock_timeout_expired(deadline) {
            return EAGAIN;
        }
        if deadline == u64::MAX {
            block_current_thread(PendingBlock::PipeWait);
        } else {
            block_current_thread(PendingBlock::PipeWaitDeadline { deadline });
        }
    }
}

/// 53 — real bidirectional socketpair (replaces the pipe mock).
pub fn sys_socketpair(dom: u64, typ: u64, _proto: u64, sv: u64) -> u64 {
    let base_type = typ & !(SOCK_NONBLOCK | SOCK_CLOEXEC);
    if dom != AF_UNIX || (base_type != SOCK_STREAM && base_type != SOCK_SEQPACKET && base_type != SOCK_DGRAM) {
        return EPROTONOSUPPORT;
    }
    if sv == 0 || !crate::memory::space::validate_user_write_range(sv, 8usize) {
        return EINVAL;
    }
    let stream = Arc::new(UnixStream::new());
    let current_cred = crate::tasks::current_thread()
        .map(|t| {
            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
            (p.pid as u32, p.uid, p.gid)
        })
        .unwrap_or((0, 0, 0));
    let mk = |end: usize| {
        Arc::new(SpinLock::new(SockInner {
            kind: SockKind::Connected(stream.clone(), end),
            nonblock: typ & SOCK_NONBLOCK != 0,
            sock_type: (typ & 0xF) as u16,
            is_netlink: false,
            netlink_proto: 0,
            nl_pid: 0,
            nl_groups: 0,
            netns: None,
            netlink_rx: VecDeque::new(),
            peer_cred: Some(current_cred),
            own_cred: Some(current_cred),
            local_addr: None,
            peer_addr: None,
            edge_gen: 0,
            rcvtimeo_us: 0,
            sndtimeo_us: 0,
            opts: SockOpts::new(),
        }))
    };
    let r = super::epoll::alloc_fd_for_vnode(VNode::UnixSocket(mk(0)), 0);
    let w = super::epoll::alloc_fd_for_vnode(VNode::UnixSocket(mk(1)), 0);
    match (r, w) {
        (Ok((_, a)), Ok((_, b))) => unsafe {
            (sv as *mut i32).write(a as i32);
            ((sv + 4) as *mut i32).write(b as i32);
            if crate::tasks::get_current_pid() == 4 {
                crate::dprintln!("[sp4] fds={} {} typ={:#x}", a, b, typ);
            }
            // TEMP-DIAG (FF forkserver fd lifecycle): pid6 socketpairs.
            if crate::tasks::get_current_pid() == 6 {
                static NSP: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                if NSP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
                    crate::dprintln!("[ffsp] fds={} {} type={:#x}", a, b, typ);
                }
            }
            0
        },
        (Err(e), _) | (_, Err(e)) => e,
    }
}

/// 87
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UCred {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Generic per-socket option storage shared by the three socket inners.
///
/// Only options with real state (or a Linux-defined default worth
/// reporting) live here. `sys_setsockopt`/`sys_getsockopt` are the
/// authoritative table of what is accepted; anything not listed there is
/// ENOPROTOOPT, matching Linux.
#[derive(Clone, Copy)]
pub struct SockOpts {
    /// SO_KEEPALIVE flag (round-trips; no keepalive timer is implemented).
    pub keepalive: bool,
    /// TCP_KEEPIDLE / TCP_KEEPINTVL / TCP_KEEPCNT: stored per socket and
    /// reported back (Linux defaults until set). No timer consumes them.
    pub keepidle: i32,
    pub keepintvl: i32,
    pub keepcnt: i32,
    /// SO_BROADCAST (clients set it before sendto to a broadcast address).
    pub broadcast: bool,
    /// SO_REUSEADDR/SO_REUSEPORT for non-INET sockets (INET keeps the
    /// flag on `InetInner::reuse_addr`, which `listen` consults).
    pub reuse: bool,
    /// SO_PASSCRED (stored only: SCM_CREDENTIALS delivery is not
    /// implemented, so a receiver never sees the cmsg).
    pub passcred: bool,
    /// IP_TOS / IPV6_TCLASS.
    pub tos: i32,
    /// IP_TTL (Linux IPDEFTTL default 64).
    pub ttl: i32,
    /// SO_LINGER: l_onoff + l_linger seconds.
    pub linger_on: bool,
    pub linger_secs: i32,
    /// SO_SNDBUF / SO_RCVBUF as reported back (Linux stores double the
    /// user value; 212992 = 208 KiB is the Linux default).
    pub sndbuf: usize,
    pub rcvbuf: usize,
}

impl SockOpts {
    pub const fn new() -> Self {
        Self {
            keepalive: false,
            keepidle: 7200,
            keepintvl: 75,
            keepcnt: 9,
            broadcast: false,
            reuse: false,
            passcred: false,
            tos: 0,
            ttl: 64,
            linger_on: false,
            linger_secs: 0,
            sndbuf: 212992,
            rcvbuf: 212992,
        }
    }
}

/// Run `f` on the option block of the socket behind `fd`. `None` means the
/// fd does not name one of this file's sockets (closed fd or non-socket
/// file); callers distinguish EBADF from ENOTSOCK with `sockopt_fd_err`.
fn with_sock_opts<R>(fd: i32, f: impl FnOnce(&mut SockOpts) -> R) -> Option<R> {
    if let Some(inet) = get_inet(fd) {
        let mut g = inet.lock();
        return Some(f(&mut g.opts));
    }
    if let Some(udp) = get_udp(fd) {
        let mut g = udp.lock();
        return Some(f(&mut g.opts));
    }
    if let Some(sock) = get_sock(fd) {
        let mut g = sock.lock();
        return Some(f(&mut g.opts));
    }
    None
}

/// Errno for a fd `with_sock_opts` could not resolve: EBADF when the
/// descriptor is closed, ENOTSOCK when it is open but is not a socket
/// (Linux's sockfd_lookup distinction).
fn sockopt_fd_err(fd: i32) -> u64 {
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return EBADF,
    };
    let proc_tmp = thread.lock().process.clone();
    let p = proc_tmp.lock();
    match p.files.lock().fd_table.get(fd.max(0) as usize) {
        Some(Some(_)) => ENOTSOCK,
        _ => EBADF,
    }
}

/// Read an int-valued option payload (Linux requires `sizeof(int)` bytes).
fn read_opt_int(optval: u64, optlen: u64) -> Result<i32, u64> {
    if optval == 0 || optlen < 4 {
        return Err(EINVAL);
    }
    if !crate::memory::space::validate_user_read_range(optval, 4) {
        return Err(EFAULT);
    }
    Ok(unsafe { *(optval as *const i32) })
}

/// Write an int-valued option result. Linux truncates to the caller's
/// buffer and reports what it wrote; a short buffer keeps its length.
fn write_opt_int(optval: u64, optlen: u64, current_len: usize, val: i32) -> u64 {
    if current_len >= 4 {
        if !crate::memory::space::validate_user_write_range(optval, 4) {
            return EFAULT;
        }
        unsafe {
            *(optval as *mut i32) = val;
            *(optlen as *mut u32) = 4;
        }
    }
    0
}

/// (SO_DOMAIN, SO_PROTOCOL) for the socket behind `fd`.
fn sock_domain_proto(fd: i32) -> (i32, i32) {
    if let Some(inet) = get_inet(fd) {
        let g = inet.lock();
        return (g.family as i32, 6); // IPPROTO_TCP
    }
    if let Some(udp) = get_udp(fd) {
        let g = udp.lock();
        let proto = if g.icmp {
            if g.family == AF_INET6 as u16 { 58 } else { 1 }
        } else {
            17 // IPPROTO_UDP
        };
        return (g.family as i32, proto);
    }
    if let Some(sock) = get_sock(fd) {
        let g = sock.lock();
        return (
            if g.is_netlink { AF_NETLINK as i32 } else { AF_UNIX as i32 },
            0,
        );
    }
    (0, 0)
}

/// 55: `getsockopt(fd, level, optname, optval, optlen)`
pub fn sys_getsockopt(fd: u64, level: u64, optname: u64, optval: u64, optlen: u64) -> u64 {
    if !crate::memory::space::validate_user_write_range(optlen, 4) {
        return super::EFAULT;
    }
    let current_len = unsafe { *(optlen as *const u32) } as usize;
    // Linux resolves the fd before the option: EBADF for a closed
    // descriptor, ENOTSOCK for an open non-socket file.
    let fd_i = fd as i32;
    if fd_i < 0 {
        return EBADF;
    }
    if with_sock_opts(fd_i, |_| ()).is_none() {
        return sockopt_fd_err(fd_i);
    }

    const SOL_SOCKET_U64: u64 = 1;
    const SO_DEBUG: u64 = 1;
    const SO_REUSEADDR: u64 = 2;
    const SO_TYPE: u64 = 3;
    const SO_ERROR: u64 = 4;
    const SO_DONTROUTE: u64 = 5;
    const SO_BROADCAST: u64 = 6;
    const SO_SNDBUF: u64 = 7;
    const SO_RCVBUF: u64 = 8;
    const SO_KEEPALIVE: u64 = 9;
    const SO_OOBINLINE: u64 = 10;
    const SO_NO_CHECK: u64 = 11;
    const SO_PRIORITY: u64 = 12;
    const SO_LINGER: u64 = 13;
    const SO_REUSEPORT: u64 = 15;
    const SO_PASSCRED: u64 = 16;
    const SO_PEERCRED: u64 = 17;
    const SO_RCVLOWAT: u64 = 18;
    const SO_SNDLOWAT: u64 = 19;
    const SO_ACCEPTCONN: u64 = 30;
    const SO_MARK: u64 = 36;
    const SO_PROTOCOL: u64 = 38;
    const SO_DOMAIN: u64 = 39;

    if level == SOL_SOCKET_U64 {
        if optname == SO_SNDBUF || optname == SO_RCVBUF {
            // Linux reports the doubled kernel accounting value; the
            // default is 212992. Chromium's IPC layer CHECKs
            // buf_len > 0 on SO_SNDBUF at channel setup.
            let v = with_sock_opts(fd_i, |o| {
                if optname == SO_SNDBUF { o.sndbuf } else { o.rcvbuf }
            })
            .unwrap_or(212992);
            return write_opt_int(optval, optlen, current_len, v as i32);
        }
        if optname == SO_PEERCRED {
            if current_len < core::mem::size_of::<UCred>() {
                return super::EINVAL;
            }
            if !crate::memory::space::validate_user_write_range(optval, core::mem::size_of::<UCred>()) {
                return super::EFAULT;
            }
            let (peer_pid, peer_uid, peer_gid) = if let Some(sock) = get_sock(fd as i32) {
                // Bind first: scrutinee guard would hold the socket
                // lock across current_thread()/process.lock() below.
                let peer_cred = sock.lock().peer_cred;
                if let Some(cred) = peer_cred {
                    cred
                } else {
                    let thread = match crate::tasks::current_thread() {
                        Some(t) => t,
                        None => return super::EBADF,
                    };
                    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                    (p.pid as u32, p.uid, p.gid)
                }
            } else {
                let thread = match crate::tasks::current_thread() {
                    Some(t) => t,
                    None => return super::EBADF,
                };
                let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                (p.pid as u32, p.uid, p.gid)
            };
            let cred = UCred {
                pid: peer_pid,
                uid: peer_uid,
                gid: peer_gid,
            };
            unsafe {
                core::ptr::write(optval as *mut UCred, cred);
                *(optlen as *mut u32) = core::mem::size_of::<UCred>() as u32;
            }
            return 0;
        } else if optname == SO_ERROR {
            if current_len >= 4 {
                if !crate::memory::space::validate_user_write_range(optval, 4) {
                    return super::EFAULT;
                }
                let mut err = 0i32;
                if let Some(inet) = get_inet(fd as i32) {
                    let (handle, netns) = {
                        let g = inet.lock();
                        (g.handle, Arc::clone(&g.netns))
                    };
                    if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
                        if let Some(set) = guard.as_mut() {
                            let sock = set.get_mut::<TcpSocket>(handle);
                            if sock.state() == smoltcp::socket::tcp::State::Closed {
                                err = 111; // ECONNREFUSED
                            }
                        }
                    }
                }
                unsafe {
                    *(optval as *mut i32) = err;
                    *(optlen as *mut u32) = 4;
                }
            }
            return 0;
        } else if optname == 20 || optname == 21 {
            // SO_RCVTIMEO / SO_SNDTIMEO: report the stored timeval.
            if current_len < 16 {
                return super::EINVAL;
            }
            if !crate::memory::space::validate_user_write_range(optval, 16) {
                return super::EFAULT;
            }
            let us = if let Some(inet) = get_inet(fd as i32) {
                let g = inet.lock();
                if optname == 20 { g.rcvtimeo_us } else { g.sndtimeo_us }
            } else if let Some(sock) = get_sock(fd as i32) {
                let g = sock.lock();
                if optname == 20 { g.rcvtimeo_us } else { g.sndtimeo_us }
            } else if let Some(udp) = get_udp(fd as i32) {
                let g = udp.lock();
                if optname == 20 { g.rcvtimeo_us } else { g.sndtimeo_us }
            } else {
                return super::ENOTSOCK;
            };
            let (sec, usec) = timeo_to_user(us);
            unsafe {
                *(optval as *mut i64) = sec;
                *(optval.wrapping_add(8) as *mut i64) = usec;
                *(optlen as *mut u32) = 16;
            }
            return 0;
        } else if optname == SO_TYPE {
            if current_len >= 4 {
                if !crate::memory::space::validate_user_write_range(optval, 4) {
                    return super::EFAULT;
                }
                let stype: i32 = {
                    // The type the fd was actually created with. An ICMP
                    // ping socket made by socket(SOCK_DGRAM, IPPROTO_ICMP)
                    // must report SOCK_DGRAM; only a SOCK_RAW one reports
                    // SOCK_RAW. (Previously every ICMP fd claimed RAW.)
                    if let Some(udp) = get_udp(fd as i32) {
                        udp.lock().sock_type as i32
                    } else if let Some(sock) = get_sock(fd as i32) {
                        sock.lock().sock_type as i32
                    } else {
                        1 // SOCK_STREAM (inet/TCP)
                    }
                };
                unsafe {
                    *(optval as *mut i32) = stype;
                    *(optlen as *mut u32) = 4;
                }
            }
            return 0;
        } else if optname == SO_KEEPALIVE {
            let v = with_sock_opts(fd_i, |o| o.keepalive).unwrap_or(false);
            return write_opt_int(optval, optlen, current_len, v as i32);
        } else if optname == SO_BROADCAST {
            let v = with_sock_opts(fd_i, |o| o.broadcast).unwrap_or(false);
            return write_opt_int(optval, optlen, current_len, v as i32);
        } else if optname == SO_LINGER {
            if current_len < 8 {
                return super::EINVAL;
            }
            if !crate::memory::space::validate_user_write_range(optval, 8) {
                return super::EFAULT;
            }
            let (on, secs) =
                with_sock_opts(fd_i, |o| (o.linger_on, o.linger_secs)).unwrap_or((false, 0));
            unsafe {
                *(optval as *mut i32) = on as i32;
                *(optval.wrapping_add(4) as *mut i32) = secs;
                *(optlen as *mut u32) = 8;
            }
            return 0;
        } else if optname == SO_REUSEADDR || optname == SO_REUSEPORT {
            // INET keeps the flag on InetInner (listen consults it);
            // other socket kinds round-trip it through SockOpts.
            let v = match get_inet(fd_i) {
                Some(inet) => inet.lock().reuse_addr,
                None => with_sock_opts(fd_i, |o| o.reuse).unwrap_or(false),
            };
            return write_opt_int(optval, optlen, current_len, v as i32);
        } else if optname == SO_DOMAIN || optname == SO_PROTOCOL {
            let (dom, proto) = sock_domain_proto(fd_i);
            return write_opt_int(
                optval,
                optlen,
                current_len,
                if optname == SO_DOMAIN { dom } else { proto },
            );
        } else if optname == SO_PASSCRED {
            let v = with_sock_opts(fd_i, |o| o.passcred).unwrap_or(false);
            return write_opt_int(optval, optlen, current_len, v as i32);
        } else if optname == SO_ACCEPTCONN {
            let v = match get_inet(fd_i) {
                Some(inet) => inet.lock().is_listener as i32,
                None => 0,
            };
            return write_opt_int(optval, optlen, current_len, v);
        } else if optname == SO_DEBUG
            || optname == SO_DONTROUTE
            || optname == SO_OOBINLINE
            || optname == SO_PRIORITY
            || optname == SO_NO_CHECK
            || optname == SO_MARK
        {
            // Known SOL_SOCKET options with no state in this stack: report
            // the Linux default rather than pretending to store a value.
            return write_opt_int(optval, optlen, current_len, 0);
        } else if optname == SO_RCVLOWAT || optname == SO_SNDLOWAT {
            // Linux default low-water marks.
            return write_opt_int(optval, optlen, current_len, 1);
        }
        // Unknown SOL_SOCKET option: Linux returns ENOPROTOOPT, never a
        // zero-filled success.
        return ENOPROTOOPT;
    }

    // ponytail: no IP source-routing options are ever set — report zero
    // length (sshd fatals on nonzero, killing every inbound connection).
    const IPPROTO_IP_U64: u64 = 0;
    const IP_OPTIONS: u64 = 4;
    const IP_TOS: u64 = 1;
    const IP_TTL: u64 = 2;
    if level == IPPROTO_IP_U64 {
        if optname == IP_OPTIONS {
            unsafe {
                *(optlen as *mut u32) = 0;
            }
            return 0;
        }
        if optname == IP_TOS || optname == IP_TTL {
            let v = with_sock_opts(fd_i, |o| if optname == IP_TOS { o.tos } else { o.ttl })
                .unwrap_or(0);
            return write_opt_int(optval, optlen, current_len, v);
        }
        return ENOPROTOOPT;
    }

    // TCP_NODELAY: report the socket's real Nagle state instead of a
    // generic zero fill (which always claimed Nagle on). On SOCKETS
    // contention report the Linux default: 0 = Nagle on.
    const IPPROTO_TCP_U64: u64 = 6;
    const TCP_NODELAY_U64: u64 = 1;
    const TCP_KEEPIDLE_U64: u64 = 4;
    const TCP_KEEPINTVL_U64: u64 = 5;
    const TCP_KEEPCNT_U64: u64 = 6;
    if level == IPPROTO_TCP_U64 {
        if optname == TCP_KEEPIDLE_U64 || optname == TCP_KEEPINTVL_U64 || optname == TCP_KEEPCNT_U64 {
            let v = with_sock_opts(fd_i, |o| match optname {
                TCP_KEEPIDLE_U64 => o.keepidle,
                TCP_KEEPINTVL_U64 => o.keepintvl,
                _ => o.keepcnt,
            })
            .unwrap_or(match optname {
                TCP_KEEPIDLE_U64 => 7200,
                TCP_KEEPINTVL_U64 => 75,
                _ => 9,
            });
            return write_opt_int(optval, optlen, current_len, v);
        }
        if optname != TCP_NODELAY_U64 {
            return ENOPROTOOPT;
        }
        if current_len >= 4 && optval != 0 {
            if !crate::memory::space::validate_user_write_range(optval, 4) {
                return super::EFAULT;
            }
            if let Some(inet) = get_inet(fd_i) {
                let (handle, netns) = {
                    let g = inet.lock();
                    (g.handle, Arc::clone(&g.netns))
                };
                if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
                    if let Some(set) = guard.as_mut() {
                        let sock = set.get_mut::<TcpSocket>(handle);
                        // SAFETY: optval (4 bytes) and optlen (4 bytes,
                        // checked at entry) were validated as writable
                        // user ranges above.
                        unsafe {
                            *(optval as *mut i32) = (!sock.nagle_enabled()) as i32;
                            *(optlen as *mut u32) = 4;
                        }
                        return 0;
                    }
                }
            }
        }
        return write_opt_int(optval, optlen, current_len, 0);
    }

    const IPPROTO_IPV6_U64: u64 = 41;
    const IPV6_TCLASS: u64 = 67;
    if level == IPPROTO_IPV6_U64 {
        if optname == IPV6_TCLASS {
            let v = with_sock_opts(fd_i, |o| o.tos).unwrap_or(0);
            return write_opt_int(optval, optlen, current_len, v);
        }
        return ENOPROTOOPT;
    }

    // Unknown level: Linux returns ENOPROTOOPT.
    ENOPROTOOPT
}

/// 54: `setsockopt(fd, level, optname, optval, optlen)`
pub fn sys_setsockopt(fd: u64, level: u64, optname: u64, optval: u64, optlen: u64) -> u64 {
    const IPPROTO_TCP: u64 = 6;
    const TCP_NODELAY: u64 = 1;
    const SOL_SOCKET_U64: u64 = 1;
    const SO_REUSEADDR: u64 = 2;
    const SO_REUSEPORT: u64 = 15;
    const SO_RCVTIMEO: u64 = 20;
    const SO_SNDTIMEO_OLD: u64 = 21;
    const SO_DEBUG: u64 = 1;
    const SO_DONTROUTE: u64 = 5;
    const SO_BROADCAST: u64 = 6;
    const SO_SNDBUF: u64 = 7;
    const SO_RCVBUF: u64 = 8;
    const SO_KEEPALIVE: u64 = 9;
    const SO_OOBINLINE: u64 = 10;
    const SO_NO_CHECK: u64 = 11;
    const SO_PRIORITY: u64 = 12;
    const SO_LINGER: u64 = 13;
    const SO_PASSCRED: u64 = 16;
    const SO_ATTACH_FILTER: u64 = 26;
    const SO_DETACH_FILTER: u64 = 27;
    const SO_MARK: u64 = 36;

    // Linux resolves the fd first: EBADF for a closed descriptor,
    // ENOTSOCK for an open non-socket file.
    let fd_i = fd as i32;
    if fd_i < 0 {
        return EBADF;
    }
    if with_sock_opts(fd_i, |_| ()).is_none() {
        return sockopt_fd_err(fd_i);
    }

    // SO_RCVTIMEO/SO_SNDTIMEO (timeval): record per-socket deadlines.
    // Linux: negative components or optlen < sizeof(timeval) -> EINVAL.
    if level == SOL_SOCKET_U64 && (optname == SO_RCVTIMEO || optname == SO_SNDTIMEO_OLD) {
        if optlen < 16 || optval == 0 {
            return super::EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(optval, 16) {
            return super::EFAULT;
        }
        let (sec, usec) = unsafe {
            (
                *(optval as *const i64),
                *(optval.wrapping_add(8) as *const i64),
            )
        };
        if sec < 0 || usec < 0 || usec >= 1_000_000 {
            return super::EINVAL;
        }
        let us = (sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add(usec as u64);
        if let Some(inet) = get_inet(fd as i32) {
            let mut g = inet.lock();
            if optname == SO_RCVTIMEO { g.rcvtimeo_us = us; } else { g.sndtimeo_us = us; }
            return 0;
        }
        if let Some(sock) = get_sock(fd as i32) {
            let mut g = sock.lock();
            if optname == SO_RCVTIMEO { g.rcvtimeo_us = us; } else { g.sndtimeo_us = us; }
            return 0;
        }
        if let Some(udp) = get_udp(fd as i32) {
            let mut g = udp.lock();
            if optname == SO_RCVTIMEO { g.rcvtimeo_us = us; } else { g.sndtimeo_us = us; }
            return 0;
        }
        return super::ENOTSOCK;
    }

    // Multicast group membership (N1): IPv4 joins the iface's IGMP table
    // (proto-igmp); smoltcp 0.11 implements no IPv6 membership, so a valid
    // IPv6 join is rejected with EOPNOTSUPP instead of succeeding falsely.
    // Constants from <netinet/in.h> / <linux/in.h>.
    const IPPROTO_IP: u64 = 0;
    const IPPROTO_IPV6: u64 = 41;
    const IP_ADD_MEMBERSHIP: u64 = 35;
    const IP_DROP_MEMBERSHIP: u64 = 36;
    const IPV6_JOIN_GROUP: u64 = 20;
    const IPV6_LEAVE_GROUP: u64 = 21;
    const IP_TOS: u64 = 1;
    const IP_TTL: u64 = 2;
    const IP_RECVERR: u64 = 11;
    const IPV6_RECVERR: u64 = 25;
    const ENOBUFS: u64 = (-105i64) as u64;
    if level == IPPROTO_IP && optname == IP_RECVERR {
        // glibc res_send sets IP_RECVERR on DNS UDP sockets and aborts
        // immediately on ENOPROTOOPT (breaking getaddrinfo/curl). Accept
        // the option; smoltcp does not surface an ICMP error queue so
        // MSG_ERRQUEUE simply stays empty (EAGAIN).
        let _val = match read_opt_int(optval, optlen) {
            Ok(v) => v,
            Err(e) => return e,
        };
        return 0;
    }
    if level == IPPROTO_IP && (optname == IP_TOS || optname == IP_TTL) {
        let val = match read_opt_int(optval, optlen) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let _ = with_sock_opts(fd_i, |o| {
            if optname == IP_TOS { o.tos = val } else { o.ttl = val }
        });
        return 0;
    }
    if level == IPPROTO_IP && (optname == IP_ADD_MEMBERSHIP || optname == IP_DROP_MEMBERSHIP) {
        // struct ip_mreq { struct in_addr imr_multiaddr, imr_interface; }
        if optval == 0 || optlen < 8 {
            return super::EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(optval, 8) {
            return super::EFAULT;
        }
        // SAFETY: optval..+8 was validated as a readable user range.
        let raw = unsafe { core::slice::from_raw_parts(optval as *const u8, 8) };
        let group = Ipv4Address::from([raw[0], raw[1], raw[2], raw[3]]);
        // imr_interface (raw[4..8]) is ignored: there is one NIC.
        if !group.is_multicast() {
            return super::EINVAL;
        }
        // The membership belongs to the socket's own network namespace.
        // Clone the Arc and drop the socket guard before taking the
        // interface lock: poll() holds the interface lock and then locks
        // socket inners (wake_ready_sockets), so the reverse order here
        // would be an AB-BA deadlock (AGENTS.md §1).
        let netns = if let Some(udp) = get_udp(fd as i32) {
            let n = Arc::clone(&udp.lock().netns);
            n
        } else if let Some(inet) = get_inet(fd as i32) {
            let n = Arc::clone(&inet.lock().netns);
            n
        } else {
            match crate::net::current_netns() {
                Some(n) => n,
                None => return super::ESRCH,
            }
        };
        let r = if optname == IP_ADD_MEMBERSHIP {
            crate::net::join_multicast_v4(group, &netns)
        } else {
            crate::net::leave_multicast_v4(group, &netns)
        };
        return match r {
            Ok(_) => 0,
            Err(smoltcp::iface::MulticastError::GroupTableFull) => ENOBUFS,
            Err(smoltcp::iface::MulticastError::Unaddressable) => EAGAIN,
        };
    }
    if level == IPPROTO_IPV6 && (optname == IPV6_JOIN_GROUP || optname == IPV6_LEAVE_GROUP) {
        // struct ipv6_mreq { struct in6_addr ipv6mr_multiaddr; unsigned int ipv6mr_interface; }
        if optval == 0 || optlen < 20 {
            return super::EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(optval, 20) {
            return super::EFAULT;
        }
        // Valid request, unsupported by the stack (smoltcp: IPv6
        // multicast is not implemented) - never report success.
        return EOPNOTSUPP;
    }
    if level == IPPROTO_IPV6 {
        if optname == IPV6_RECVERR {
            let _val = match read_opt_int(optval, optlen) {
                Ok(v) => v,
                Err(e) => return e,
            };
            return 0;
        }
        if optname == 67 {
            // IPV6_TCLASS mirrors IP_TOS.
            let val = match read_opt_int(optval, optlen) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let _ = with_sock_opts(fd_i, |o| o.tos = val);
            return 0;
        }
        return ENOPROTOOPT;
    }

    // Netlink multicast group membership (SOL_NETLINK = 270):
    // NETLINK_ADD_MEMBERSHIP(1) / NETLINK_DROP_MEMBERSHIP(2) take the
    // group number as the value and share the subscriber state with
    // bind's nl_groups mask (N2).
    if level == 270 {
        if optname != 1 && optname != 2 {
            return ENOPROTOOPT;
        }
        let val = match read_opt_int(optval, optlen) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let Some(sock) = get_sock(fd_i) else {
            return ENOPROTOOPT;
        };
        if !sock.lock().is_netlink {
            return ENOPROTOOPT;
        }
        let group = val as u32;
        if group == 0 || group > 32 {
            return super::EINVAL;
        }
        let bit = 1u32 << (group - 1);
        {
            let mut s = sock.lock();
            if optname == 1 {
                s.nl_groups |= bit;
            } else {
                s.nl_groups &= !bit;
            }
        }
        if optname == 1 {
            netlink_subscribe(&sock);
        }
        return 0;
    }

    if level == IPPROTO_TCP {
        const TCP_KEEPIDLE_S: u64 = 4;
        const TCP_KEEPINTVL_S: u64 = 5;
        const TCP_KEEPCNT_S: u64 = 6;
        if optname == TCP_KEEPIDLE_S || optname == TCP_KEEPINTVL_S || optname == TCP_KEEPCNT_S {
            let val = match read_opt_int(optval, optlen) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if val <= 0 {
                return super::EINVAL;
            }
            let _ = with_sock_opts(fd_i, |o| match optname {
                TCP_KEEPIDLE_S => o.keepidle = val,
                TCP_KEEPINTVL_S => o.keepintvl = val,
                _ => o.keepcnt = val,
            });
            return 0;
        }
        if optname != TCP_NODELAY {
            return ENOPROTOOPT;
        }
        let val = match read_opt_int(optval, optlen) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let Some(inet) = get_inet(fd_i) else {
            // Not a TCP socket: Linux has no TCP_NODELAY here.
            return ENOPROTOOPT;
        };
        let (handle, netns) = {
            let g = inet.lock();
            (g.handle, Arc::clone(&g.netns))
        };
        if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
            if let Some(set) = guard.as_mut() {
                let sock = set.get_mut::<TcpSocket>(handle);
                sock.set_nagle_enabled(val == 0);
            }
        }
        return 0;
    }

    if level == SOL_SOCKET_U64 {
        match optname {
            SO_REUSEADDR | SO_REUSEPORT => {
                // Record the reuse flag so sys_listen can allow rebinding a
                // port that a previous (possibly lingering) socket holds.
                let val = match read_opt_int(optval, optlen) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                if let Some(inet) = get_inet(fd_i) {
                    inet.lock().reuse_addr = val != 0;
                } else {
                    let _ = with_sock_opts(fd_i, |o| o.reuse = val != 0);
                }
                return 0;
            }
            SO_KEEPALIVE | SO_BROADCAST => {
                let val = match read_opt_int(optval, optlen) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                let _ = with_sock_opts(fd_i, |o| {
                    if optname == SO_KEEPALIVE {
                        o.keepalive = val != 0;
                    } else {
                        o.broadcast = val != 0;
                    }
                });
                return 0;
            }
            SO_SNDBUF | SO_RCVBUF => {
                let val = match read_opt_int(optval, optlen) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                // Linux clamps the request to the max buffer size and
                // stores double the value; a negative int is treated as a
                // huge u32 and clamped, exactly like min_t(u32, val, ...).
                let stored = (((val as u32) as usize).min(212992))
                    .saturating_mul(2)
                    .max(4608);
                let _ = with_sock_opts(fd_i, |o| {
                    if optname == SO_SNDBUF {
                        o.sndbuf = stored;
                    } else {
                        o.rcvbuf = stored;
                    }
                });
                return 0;
            }
            SO_LINGER => {
                if optval == 0 || optlen < 8 {
                    return super::EINVAL;
                }
                if !crate::memory::space::validate_user_read_range(optval, 8) {
                    return super::EFAULT;
                }
                let (on, secs) = unsafe {
                    (
                        *(optval as *const i32),
                        *(optval.wrapping_add(4) as *const i32),
                    )
                };
                if secs < 0 {
                    return super::EINVAL;
                }
                let _ = with_sock_opts(fd_i, |o| {
                    o.linger_on = on != 0;
                    o.linger_secs = secs;
                });
                return 0;
            }
            SO_DEBUG | SO_DONTROUTE | SO_OOBINLINE | SO_PRIORITY | SO_NO_CHECK | SO_MARK => {
                // Accepted by Linux; this stack keeps no state for them.
                return match read_opt_int(optval, optlen) {
                    Ok(_) => 0,
                    Err(e) => e,
                };
            }
            SO_PASSCRED => {
                let val = match read_opt_int(optval, optlen) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                let _ = with_sock_opts(fd_i, |o| o.passcred = val != 0);
                return 0;
            }
            SO_ATTACH_FILTER | SO_DETACH_FILTER => {
                // Classic BPF filter: Linux accepts it here. This stack has
                // no per-socket filter hook, so attaching is a harmless
                // no-op (the socket merely sees more traffic); a missing
                // argument is still an error.
                if optval == 0 {
                    return super::EFAULT;
                }
                return 0;
            }
            _ => return ENOPROTOOPT,
        }
    }

    // Unknown level: Linux returns ENOPROTOOPT.
    ENOPROTOOPT
}

/// 48: `shutdown(fd, how)` — how: 0 = SHUT_RD, 1 = SHUT_WR, 2 = SHUT_RDWR.
pub fn sys_shutdown(fd: u64, how: u64) -> u64 {
    if let Some(inet) = get_inet(fd as i32) {
        if how > 2 {
            return super::EINVAL;
        }
        let (handle, netns) = {
            let g = inet.lock();
            (g.handle, Arc::clone(&g.netns))
        };
        // Half-close flags first (InetInner lock dropped before the
        // SOCKETS lock is taken, matching inet_read/inet_write).
        let mut first_rd = false;
        {
            let mut g = inet.lock();
            if how != 1 {
                first_rd = !g.shut_rd;
                g.shut_rd = true;
            }
            if how != 0 {
                g.shut_wr = true;
            }
        }
        let mut rd_drain = 0u32;
        if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
            if let Some(set) = guard.as_mut() {
                let sock = set.get_mut::<TcpSocket>(handle);
                // Snapshot of pre-shutdown buffered bytes readers may
                // still drain before EOF (see InetInner::rd_drain).
                rd_drain = sock.recv_queue() as u32;
                if how != 0 {
                    // SHUT_WR: smoltcp close() sends FIN once tx drains.
                    sock.close();
                }
            }
        }
        if first_rd {
            inet.lock().rd_drain = rd_drain;
        }
        crate::net::poll_ns(&netns);
        // Targeted poll parkers + broad PipeWait readers (inet_read
        // parks there) must observe EOF/EPIPE now, not next tick.
        wake_socket_id(Arc::as_ptr(&inet) as u64);
        crate::tasks::wake_pipe_waiters();
        return 0;
    }
    if let Some(udp) = get_udp(fd as i32) {
        if how > 2 {
            return super::EINVAL;
        }
        {
            let mut u = udp.lock();
            if how != 1 {
                u.shut_rd = true;
            }
            if how != 0 {
                u.shut_wr = true;
            }
        }
        wake_socket_id(Arc::as_ptr(&udp) as u64);
        crate::tasks::wake_pipe_waiters();
        return 0;
    }
    if let Some((sock, _)) = get_sock_and_file(fd as i32) {
        let ends = {
            let mut s = sock.lock();
            match &mut s.kind {
                SockKind::Connected(stream, my_end) => {
                    let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
                    crate::dprintln!(
                        "[uxshut] pid={} tid={} fd={} how={} st={:#x} end={}",
                        crate::tasks::get_current_pid(), tid, fd, how,
                        Arc::as_ptr(stream) as usize, *my_end
                    );
                    match how {
                        0 => {
                            stream.shutdown[*my_end].fetch_or(1, core::sync::atomic::Ordering::Release);
                        }
                        1 => {
                            stream.shutdown[*my_end].fetch_or(2, core::sync::atomic::Ordering::Release);
                        }
                        2 => {
                            stream.shutdown[*my_end].fetch_or(3, core::sync::atomic::Ordering::Release);
                        }
                        _ => return super::EINVAL,
                    }
                    Some((stream.clone(), *my_end))
                }
                _ => return super::ENOTCONN,
            }
        };
        if let Some((stream, my_end)) = ends {
            // Both ends: our pollers see EOF-ready (SHUT_RD) and the
            // peer sees EOF (SHUT_WR); peer writers get EPIPE on
            // their next write (peer-SHUT_RD check).
            wake_socket_id(unix_wake_id(&stream, my_end));
            wake_socket_id(unix_wake_id(&stream, my_end ^ 1));
        }
        crate::tasks::wake_pipe_waiters();
        return 0;
    }
    super::ENOTSOCK
}

/// 51: `getsockname(fd, addr, addrlen)`
pub fn sys_getsockname(fd: u64, addr: u64, addrlen: u64) -> u64 {
    if addrlen == 0 || !crate::memory::space::validate_user_write_range(addrlen, 4) {
        return super::EFAULT;
    }
    if let Some(inet) = get_inet(fd as i32) {
        let max_len = unsafe { *(addrlen as *const u32) } as usize;
        if addr != 0 && max_len >= 2 {
            let (handle, family, netns) = {
                let g = inet.lock();
                (g.handle, g.family, Arc::clone(&g.netns))
            };
            let mut ep_opt = None;
            if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
                if let Some(set) = guard.as_mut() {
                    let sock = set.get_mut::<TcpSocket>(handle);
                    ep_opt = sock.local_endpoint();
                }
            }
            let bound_port = inet.lock().bound_port.unwrap_or(0);
            // A port-only listener has no local endpoint: report the
            // unspecified address of the socket's family.
            let ep = match ep_opt {
                Some(ep) => ep,
                None => IpEndpoint::new(unspec_addr(family), bound_port),
            };
            let port = if ep.port != 0 { ep.port } else { bound_port };
            let _ = write_inet_sockaddr(addr, addrlen, family, IpEndpoint::new(ep.addr, port));
        }
        return 0;
    }
    // UDP: report the socket's real bound endpoint, in its family form.
    if let Some(udp) = get_udp(fd as i32) {
        let (family, handle, icmp, netns, peer) = {
            let u = udp.lock();
            (u.family, u.handle, u.icmp, Arc::clone(&u.netns), *u.peer.lock())
        };
        let max_len = unsafe { *(addrlen as *const u32) } as usize;
        if addr != 0 && max_len >= 2 {
            let mut lep = IpListenEndpoint { addr: None, port: 0 };
            if icmp {
                // Raw ICMP has no endpoint table: the bound ident is
                // the receive filter, not a local port. Report the
                // unspecified address of the family.
            } else if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
                if let Some(set) = guard.as_mut() {
                    lep = set.get::<smoltcp::socket::udp::Socket>(handle).endpoint();
                }
            }
            // A connected UDP socket may have no smoltcp local address yet
            // (UDP connect() only records `peer`, and implicit_bind_endpoint
            // leaves non-loopback IPv4 unspecified). Resolve the route source
            // from `peer` so getsockname() on AF_INET6 v4-mapped sockets
            // returns ::ffff:a.b.c.d instead of :: (glibc getaddrinfo.c
            // asserts IN6_IS_ADDR_V4MAPPED).
            let local_addr = lep.addr.unwrap_or_else(|| match peer {
                Some((IpAddress::Ipv4(ip), _)) if ip.is_loopback() => {
                    IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1))
                }
                Some((IpAddress::Ipv4(_), _)) if netns.is_root => {
                    IpAddress::Ipv4(Ipv4Address::new(10, 0, 2, 15))
                }
                Some((IpAddress::Ipv6(ip), _)) => ipv6_source_for(ip, &netns)
                    .map(IpAddress::Ipv6)
                    .unwrap_or_else(|| unspec_addr(family)),
                _ => unspec_addr(family),
            });
            let ep = IpEndpoint::new(local_addr, lep.port);
            let _ = write_inet_sockaddr(addr, addrlen, family, ep);
        }
        return 0;
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => return super::ENOTSOCK,
    };
    let max_len = unsafe { *(addrlen as *const u32) } as usize;
    if addr != 0 && max_len >= 2 {
        if !crate::memory::space::validate_user_write_range(addr, 2.min(max_len)) {
            return super::EFAULT;
        }
        let s = sock.lock();
        if s.is_netlink {
            if max_len >= 12 && crate::memory::space::validate_user_write_range(addr, 12) {
                // Report what bind actually recorded (N2): the port id
                // (autobound to the namespace-local pid when the request
                // was 0) and the subscribed multicast mask. A socket that
                // never bound reports 0/0, like Linux - previously this
                // claimed the caller pid and group 1 with no state behind
                // it.
                let (pid, groups) = (s.nl_pid, s.nl_groups);
                unsafe {
                    *(addr as *mut u16) = AF_NETLINK as u16;
                    *(addr.wrapping_add(2) as *mut u16) = 0;
                    *(addr.wrapping_add(4) as *mut u32) = pid;
                    *(addr.wrapping_add(8) as *mut u32) = groups;
                    *(addrlen as *mut u32) = 12;
                }
                return 0;
            }
        }
        match &s.kind {
            SockKind::Listening { .. } | SockKind::Connected(_, _) => {
                let local_addr = s.local_addr.clone();
                drop(s);
                if max_len > 2 {
                    unsafe {
                        write_unix_sockaddr(addr, max_len, local_addr.as_deref(), addrlen);
                    }
                } else {
                    // Only enough room for the family.
                    unsafe {
                        *(addr as *mut u16) = AF_UNIX as u16;
                        *(addrlen as *mut u32) = 2;
                    }
                }
            }
            // Unbound: no local address yet.
            SockKind::Unbound => {
                drop(s);
                if max_len > 2 {
                    unsafe {
                        *(addr as *mut u16) = AF_UNIX as u16;
                        *(addr.wrapping_add(2) as *mut u8) = 0;
                    }
                }
                unsafe {
                    *(addrlen as *mut u32) = 2;
                }
            }
        }
    }
    0
}

/// 52: `getpeername(fd, addr, addrlen)`
pub fn sys_getpeername(fd: u64, addr: u64, addrlen: u64) -> u64 {
    if addrlen == 0 || !crate::memory::space::validate_user_write_range(addrlen, 4) {
        return super::EFAULT;
    }
    if let Some(inet) = get_inet(fd as i32) {
        let max_len = unsafe { *(addrlen as *const u32) } as usize;
        if addr != 0 && max_len >= 2 {
            let (handle, family, netns) = {
                let g = inet.lock();
                (g.handle, g.family, Arc::clone(&g.netns))
            };
            let mut ep_opt = None;
            if let Some(mut guard) = crate::net::try_sockets_for(&netns) {
                if let Some(set) = guard.as_mut() {
                    let sock = set.get_mut::<TcpSocket>(handle);
                    ep_opt = sock.remote_endpoint();
                }
            }
            if let Some(remote) = ep_opt {
                let _ = write_inet_sockaddr(addr, addrlen, family, remote);
                return 0;
            } else {
                return super::ENOTCONN;
            }
        }
        return 0;
    }
    if let Some(udp) = get_udp(fd as i32) {
        let (family, peer) = {
            let u = udp.lock();
            (u.family, *u.peer.lock())
        };
        let max_len = unsafe { *(addrlen as *const u32) } as usize;
        if addr != 0 && max_len >= 2 {
            let ep = match peer {
                Some((ip, port)) => IpEndpoint::new(ip, port),
                None => IpEndpoint::new(unspec_addr(family), 0),
            };
            let _ = write_inet_sockaddr(addr, addrlen, family, ep);
        }
        return 0;
    }
    let sock = match get_sock(fd as i32) {
        Some(s) => s,
        None => return super::ENOTSOCK,
    };
    let max_len = unsafe { *(addrlen as *const u32) } as usize;
    if addr != 0 && max_len >= 2 {
        if !crate::memory::space::validate_user_write_range(addr, 2) {
            return super::EFAULT;
        }
        let s = sock.lock();
        let peer_addr = s.peer_addr.clone();
        drop(s);
        if max_len > 2 {
            unsafe {
                write_unix_sockaddr(addr, max_len, peer_addr.as_deref(), addrlen);
            }
        } else {
            unsafe {
                *(addr as *mut u16) = AF_UNIX as u16;
                *(addrlen as *mut u32) = 2;
            }
        }
    }
    0
}
