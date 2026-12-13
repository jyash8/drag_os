//! Minimal AF_UNIX SOCK_STREAM + AF_INET via smoltcp.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use crate::arch::sync::spinlock::SpinLock;
use crate::fs::vfs::{OpenFile, VNode};
use crate::tasks::{block_current_thread, PendingBlock};

use super::{
    EAFNOSUPPORT, EAGAIN, EALREADY, EBADF, EADDRINUSE, ECONNREFUSED, EDESTADDRREQ, EFAULT,
    EINPROGRESS, EINVAL, ENOENT, ENOTSOCK, EOPNOTSUPP, EPROTONOSUPPORT,
};
use super::epoll::{EPOLLRDHUP, EPOLLHUP, EPOLLIN, EPOLLOUT, EPOLLERR};

const MSG_NOSIGNAL: i32 = 0x4000;

const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;
const AF_INET6: u64 = 10;
const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_SEQPACKET: u64 = 5;
const SOCK_NONBLOCK: u64 = 0o4000;
const SOCK_CLOEXEC: u64 = 0o2000000;

pub const SOL_SOCKET: u32 = 1;
pub const SCM_RIGHTS: u32 = 1;
const MSG_DONTWAIT: i32 = 0x40;
const MSG_PEEK: i32 = 0x2;

/// Fixed ring-buffer capacity per direction (64 KiB).
const RING_BUF_SIZE: usize = 65536;

/// Byte cap per direction; wayland messages are small.
const SOCK_BUF_LIMIT: usize = RING_BUF_SIZE;

/// One message boundary in the ring buffer, plus optional SCM_RIGHTS fds.
pub struct RingMsg {
    pub len: usize,
    pub fds: Vec<Arc<SpinLock<OpenFile>>>,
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
                }),
                SpinLock::new(SockBuf {
                    buf: Box::new([0u8; RING_BUF_SIZE]),
                    head: 0,
                    tail: 0,
                    count: 0,
                    msgs: VecDeque::new(),
                    in_gen: 0,
                    out_gen: 0,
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
    pub is_netlink: bool,
    /// Netlink protocol (0 = NETLINK_ROUTE, 15 = NETLINK_KOBJECT_UEVENT).
    pub netlink_proto: u16,
    /// Replies queued for this netlink socket (route ACKs). Kept per socket
    /// because unlike uevents these are addressed to one sender.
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
}

impl Drop for SockInner {
    fn drop(&mut self) {
        match &mut self.kind {
            SockKind::Connected(stream, my_end) => {
                stream.opened[*my_end]
                    .fetch_sub(1, core::sync::atomic::Ordering::Release);
                // Drain our ring buffer so buffered counts stay honest.
                let mut q = stream.bufs[*my_end].lock();
                q.msgs.clear();
                q.head = 0;
                q.tail = 0;
                q.count = 0;
                stream.buffered[*my_end].store(0, core::sync::atomic::Ordering::Release);
            }
            SockKind::Listening { addr, .. } => {
                if let Some(mut l) = LISTENERS.try_lock() {
                    l.remove(addr);
                }
            }
            _ => {}
        }
        crate::tasks::wake_pipe_waiters();
    }
}

static LISTENERS: SpinLock<BTreeMap<Vec<u8>, Arc<SpinLock<SockInner>>>> =
    SpinLock::new(BTreeMap::new());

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
    let l = LISTENERS.lock();
    if let Some(sock) = l.get(key).cloned() {
        return Some(sock);
    }
    if !key.is_empty() && key[0] != 0 {
        let trimmed: Vec<u8> = key.iter().skip_while(|b| **b == b'/').copied().collect();
        if !trimmed.is_empty() {
            if let Some(sock) = l.get(&trimmed).cloned() {
                return Some(sock);
            }
            if trimmed[0] != b'/' {
                let with_slash: Vec<u8> = alloc::vec![b'/'].into_iter().chain(trimmed).collect();
                if let Some(sock) = l.get(&with_slash).cloned() {
                    return Some(sock);
                }
            }
        }
    }
    None
}

fn get_sock(fd: i32) -> Option<Arc<SpinLock<SockInner>>> {
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let open_file = (*p.fd_table.get(fd.max(0) as usize)?).clone()?;
    match &open_file.lock().vnode {
        VNode::UnixSocket(s) => Some(s.clone()),
        _ => None,
    }
}

fn get_sock_and_file(fd: i32) -> Option<(Arc<SpinLock<SockInner>>, Arc<SpinLock<OpenFile>>)> {
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let open_file = (*p.fd_table.get(fd.max(0) as usize)?).clone()?;
    let sock = match &open_file.lock().vnode {
        VNode::UnixSocket(s) => s.clone(),
        _ => return None,
    };
    Some((sock, open_file))
}

// ----- Inet -----

use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer};
use smoltcp::wire::{IpAddress, IpEndpoint, Ipv4Address};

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
    pub netns: Arc<crate::fs::ns::NetNamespace>,
}

impl Drop for InetInner {
    fn drop(&mut self) {
        // Gracefully close the TCP socket so a FIN is sent to the peer before
        // we drop the socket from the smoltcp set. Without this, the peer
        // never sees the connection close and blocks forever waiting for data
        // (e.g. dropbear's session shell exits but the client hangs on read).
        //
        // sock.close() only queues the FIN in smoltcp; it is transmitted on
        // the next poll(). We close, release the lock, poll to send the FIN,
        // then remove the socket from the set.
        if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
            if let Some(set) = guard.as_mut() {
                let sock = set.get_mut::<TcpSocket>(self.handle);
                sock.close();
                for spare in &self.spares {
                    set.get_mut::<TcpSocket>(*spare).close();
                }
            }
        }
        crate::net::poll();
        if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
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
    pub peer: SpinLock<Option<(Ipv4Address, u16)>>,
    /// shutdown() half-close flags (see InetInner::shut_rd).
    pub shut_rd: bool,
    pub shut_wr: bool,
    pub netns: Arc<crate::fs::ns::NetNamespace>,
}

impl Drop for UdpInner {
    fn drop(&mut self) {
        if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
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
    let open_file = (*p.fd_table.get(fd.max(0) as usize)?).clone()?;
    match &open_file.lock().vnode {
        VNode::UdpSocket(s) => Some(s.clone()),
        _ => None,
    }
}

/// Size of the next queued datagram for `ioctl(FIONREAD)` on a UDP socket.
pub fn udp_fionread(udp: &Arc<SpinLock<UdpInner>>) -> i32 {
    let handle = match udp.try_lock() {
        Some(g) => g.handle,
        None => return 0,
    };
    let Some(mut guard) = crate::net::SOCKETS.try_lock() else { return 0; };
    let Some(set) = guard.as_mut() else { return 0; };
    match set.get_mut::<smoltcp::socket::udp::Socket>(handle).peek() {
        Ok((data, _)) => data.len() as i32,
        Err(_) => 0,
    }
}

pub fn udp_readiness(udp: &Arc<SpinLock<UdpInner>>) -> (bool, bool) {
    let (handle, shut_rd, shut_wr) = {
        let u = udp.lock();
        (u.handle, u.shut_rd, u.shut_wr)
    };
    let readable = crate::net::SOCKETS
        .try_lock()
        .and_then(|mut guard| {
            guard.as_mut().map(|set| {
                set.get::<smoltcp::socket::udp::Socket>(handle)
                    .can_recv()
            })
        })
        .unwrap_or(false);
    // SHUT_RD: EOF-readable; queued datagrams still deliver first.
    (readable || shut_rd, !shut_wr)
}

static NEXT_EPHEMERAL: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(49152);

fn get_inet(fd: i32) -> Option<Arc<SpinLock<InetInner>>> {
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let open_file = (*p.fd_table.get(fd.max(0) as usize)?).clone()?;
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
        let ipv4 = Ipv4Address::from_bytes(&ip_host.to_be_bytes());
        Some((ipv4, port))
    }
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

pub fn inet_read(inet: &Arc<SpinLock<InetInner>>, buf: &mut [u8], nonblock_flag: bool) -> Result<usize, u64> {
    let _span = crate::prof::span(crate::prof::P::Recv);
    let handle = inet.lock().handle;
    let nonblock = inet.lock().nonblock || nonblock_flag;
    let deadline = sock_deadline_us(inet.lock().rcvtimeo_us);
    loop {
        crate::net::poll();
        let (shut_rd, rd_drain) = {
            let g = inet.lock();
            (g.shut_rd, g.rd_drain)
        };
        // Hold SOCKETS lock only briefly per iteration.
        let mut drained_empty = false;
        let result = {
            let mut guard = crate::net::SOCKETS.lock();
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(EINVAL),
            };
            let sock = set.get_mut::<TcpSocket>(handle);
            if sock.can_recv() {
                if shut_rd && rd_drain == 0 {
                    // SHUT_RD drain budget spent: EOF. Bytes arriving
                    // after the shutdown stay in the smoltcp buffer.
                    Some(Ok(0))
                } else {
                    let lim = if shut_rd {
                        (rd_drain as usize).min(buf.len())
                    } else {
                        buf.len()
                    };
                    match sock.recv_slice(&mut buf[..lim]) {
                        Ok(n) => {
                            if n > 0 && !sock.can_recv() {
                                drained_empty = true;
                            }
                            Some(Ok(n))
                        }
                        Err(smoltcp::socket::tcp::RecvError::Finished) => Some(Ok(0)),
                        Err(smoltcp::socket::tcp::RecvError::InvalidState) => {
                            // Not recv-capable yet (connecting) or
                            // already closed: Linux blocks/EAGAINs
                            // while connecting and EOFs after close;
                            // EINVAL here made FF's socket thread
                            // treat every early read as fatal.
                            match sock.state() {
                                smoltcp::socket::tcp::State::Closed
                                | smoltcp::socket::tcp::State::TimeWait => Some(Ok(0)),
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
            if shut_rd {
                if let Ok(n) = r {
                    if n > 0 {
                        let mut g = inet.lock();
                        g.rd_drain = g.rd_drain.saturating_sub(n as u32);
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
    loop {
        if inet.lock().shut_wr {
            return Err(super::EPIPE);
        }
        crate::net::poll();
        let mut filled = false;
        let result = {
            let mut guard = crate::net::SOCKETS.lock();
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
    let (handle, nonblock, shut_rd) = {
        let u = udp.lock();
        (u.handle, u.nonblock || nonblock_flag, u.shut_rd)
    };
    loop {
        crate::net::poll();
        let got = {
            let mut guard = crate::net::SOCKETS.lock();
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(super::ENOMEM),
            };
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
        };
        if let Some(r) = got {
            return r;
        }
        if nonblock {
            return Err(EAGAIN);
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}

pub fn udp_write(udp: &Arc<SpinLock<UdpInner>>, buf: &[u8], nonblock_flag: bool) -> Result<usize, u64> {
    if buf.len() > 65535 {
        return Err(EINVAL);
    }
    if udp.lock().shut_wr {
        return Err(super::EPIPE);
    }
    let (handle, nonblock, peer) = {
        let u = udp.lock();
        (u.handle, u.nonblock || nonblock_flag, *u.peer.lock())
    };
    let peer = match peer {
        Some(p) => p,
        None => return Err(EDESTADDRREQ),
    };
    let remote = IpEndpoint::new(IpAddress::Ipv4(peer.0), peer.1);
    loop {
        crate::net::poll();
        let sent = {
            let mut guard = crate::net::SOCKETS.lock();
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return Err(super::ENOMEM),
            };
            let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
            if !sock.is_open() {
                let port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let port = if port == 0 { 49152 } else { port };
                if sock.bind(port).is_err() {
                    return Err(EINVAL);
                }
            }
            match sock.send_slice(buf, remote) {
                Ok(()) => true,
                Err(_) => false,
            }
        };
        if sent {
            return Ok(buf.len());
        }
        if nonblock {
            return Err(EAGAIN);
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}


/// Bytes available for `ioctl(FIONREAD)` on a TCP socket: the smoltcp
/// receive-queue length. Listeners report 0 (no readable byte stream).
pub fn inet_fionread(inet: &Arc<SpinLock<InetInner>>) -> i32 {
    let (handle, is_listener, shut_rd, rd_drain) = match inet.try_lock() {
        Some(g) => (g.handle, g.is_listener, g.shut_rd, g.rd_drain),
        None => return 0,
    };
    if is_listener {
        return 0;
    }
    let Some(mut guard) = crate::net::SOCKETS.try_lock() else { return 0; };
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
    let (mut pool, pool_len, is_listener, shut_rd, shut_wr, rd_drain) = {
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
                (pool, n, g.is_listener, g.shut_rd, g.shut_wr, g.rd_drain)
            }
            None => return 0,
        }
    };
    let Some(mut guard) = crate::net::SOCKETS.try_lock() else { return 0; };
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

/// 41
pub fn sys_socket(domain: u64, sock_type: u64, _protocol: u64) -> u64 {
    // Allow Unix/Netlink as before, plus Inet.
    if domain == AF_UNIX || domain == AF_NETLINK {
        let inner = SockInner {
            kind: SockKind::Unbound,
            nonblock: sock_type & SOCK_NONBLOCK != 0,
            is_netlink: domain == AF_NETLINK,
            netlink_proto: if domain == AF_NETLINK { _protocol as u16 } else { 0 },
            netlink_rx: VecDeque::new(),
            peer_cred: None,
            own_cred: None,
            local_addr: None,
            peer_addr: None,
            edge_gen: 0,
            rcvtimeo_us: 0,
            sndtimeo_us: 0,
        };
        match super::epoll::alloc_fd_for_vnode(
            VNode::UnixSocket(Arc::new(SpinLock::new(inner))),
            if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
        ) {
            Ok((_, fd)) => return fd as u64,
            Err(e) => return e,
        }
    }
    if domain == AF_INET6 {
        return EAFNOSUPPORT;
    }
    if domain == AF_INET {
        let stype = sock_type & 0xF;
        if stype == SOCK_DGRAM {
            use smoltcp::socket::udp::Socket as UdpSocket;
            use smoltcp::storage::{PacketBuffer, PacketMetadata};
            let rx = PacketBuffer::new(
                alloc::vec![PacketMetadata::EMPTY; 8],
                alloc::vec![0u8; 16384],
            );
            let tx = PacketBuffer::new(
                alloc::vec![PacketMetadata::EMPTY; 8],
                alloc::vec![0u8; 16384],
            );
            let udp = UdpSocket::new(rx, tx);
            let thread = match crate::tasks::current_thread() {
                Some(t) => t,
                None => return super::ESRCH,
            };
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            let netns = Arc::clone(&p.namespaces.netns);
            drop(p);
            // Sockets live in the global set: `net::poll()`, `sys_connect`,
            // `sys_sendto`, `sys_recvfrom` etc. all operate on it. The
            // per-netns `sockets` set is not initialized by anything yet
            // (see NetNamespace::new_root), so using it here made every
            // AF_INET socket() return ENOMEM.
            let handle = {
                let mut guard = crate::net::SOCKETS.lock();
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => return super::ENOMEM,
                };
                set.add(udp)
            };
            let inner = UdpInner {
                handle,
                nonblock: sock_type & SOCK_NONBLOCK != 0,
                peer: SpinLock::new(None),
                shut_rd: false,
                shut_wr: false,
                netns,
            };
            match super::epoll::alloc_fd_for_vnode(
                VNode::UdpSocket(Arc::new(SpinLock::new(inner))),
                if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
            ) {
                Ok((_, fd)) => return fd as u64,
                Err(e) => return e,
            }
        }
        // ponytail: 16K rx/tx per socket, enough for HTTP headers
        let rx = SocketBuffer::new(alloc::vec![0u8; 16384]);
        let tx = SocketBuffer::new(alloc::vec![0u8; 16384]);
        let mut tcp = TcpSocket::new(rx, tx);
        tcp.set_nagle_enabled(false);
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return super::ESRCH,
        };
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        let netns = Arc::clone(&p.namespaces.netns);
        drop(p);
        // Add to the global socket set (see sys_socket: net::poll and the
        // other socket syscalls operate on the global set).
        let handle = {
            let mut guard = crate::net::SOCKETS.lock();
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return super::ENOMEM,
            };
            set.add(tcp)
        };
        let inner = InetInner {
            handle,
            spares: Vec::new(),
            nonblock: sock_type & SOCK_NONBLOCK != 0,
            bound_port: None,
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
            netns,
        };
        match super::epoll::alloc_fd_for_vnode(
            VNode::InetSocket(Arc::new(SpinLock::new(inner))),
            if sock_type & SOCK_CLOEXEC != 0 { SOCK_CLOEXEC } else { 0 },
        ) {
            Ok((_, fd)) => return fd as u64,
            Err(e) => {
                // clean up handle on failure
                if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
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
        if let Some((_ip, port)) = parse_sockaddr_in(addr, len) {
            inet.lock().bound_port = Some(port);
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
        if let Some((_ip, port)) = parse_sockaddr_in(addr, len) {
            let handle = udp.lock().handle;
            let mut guard = crate::net::SOCKETS.lock();
            let set = match guard.as_mut() {
                Some(s) => s,
                None => return super::ENOMEM,
            };
            let sock = set.get_mut::<smoltcp::socket::udp::Socket>(handle);
            return match sock.bind(port) {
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
    let old = {
        let mut l = LISTENERS.lock();
        if l.contains_key(&key) {
            // Abstract-name (and filesystem-path) bind already exists:
            // Linux returns EADDRINUSE instead of silently overwriting.
            return EADDRINUSE;
        }
        l.insert(key, sock.clone())
    };
    drop(old);
    0
}

/// 50
pub fn sys_listen(fd: u64, backlog: i32) -> u64 {
    if let Some(inet) = get_inet(fd as i32) {
        // Lock order: SOCKETS before InetInner. Copy what is needed out of the
        // inner first, then drop it, then take SOCKETS (the old code held the
        // two in the opposite order from accept4, which is a cross-core
        // deadlock).
        let (is_listener, port_opt, reuse_addr, handle) = {
            let inner = inet.lock();
            (inner.is_listener, inner.bound_port, inner.reuse_addr, inner.handle)
        };
        // nginx calls listen(2) twice on the same fd; the second call must
        // succeed and just update the backlog.
        if is_listener {
            inet.lock().backlog = backlog.clamp(1, 128) as usize;
            return 0;
        }
        let port = match port_opt {
            Some(p) => p,
            None => {
                let p = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let p = if p == 0 { 49152 } else { p };
                inet.lock().bound_port = Some(p);
                p
            }
        };

        // One socket per queued connection is what lets smoltcp keep
        // accepting while earlier connections wait for accept4. 16 spares is
        // ~512 KiB of rx/tx buffers at the current 16 KiB per direction.
        let pool_size = (backlog.clamp(1, 128) as usize).clamp(1, 16);
        let mut spares: Vec<SocketHandle> = Vec::new();
        {
            let mut sockets_guard = match crate::net::SOCKETS.lock() {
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
            for _ in 1..pool_size {
                let rx = SocketBuffer::new(alloc::vec![0u8; 16384]);
                let tx = SocketBuffer::new(alloc::vec![0u8; 16384]);
                let mut spare = TcpSocket::new(rx, tx);
                spare.set_nagle_enabled(false);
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
pub fn sys_connect(fd: u64, addr: u64, len: u64) -> u64 {
    // TEMP-DIAG (ffspin): rate-limited connect trace; REMOVE after diagnosis.
    {
        let cpid = crate::tasks::get_current_pid();
        if cpid == 8 || cpid == 10 {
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
        let (ipv4, port) = match parse_sockaddr_in(addr, len) {
            Some(v) => v,
            None => return EINVAL,
        };
        *udp.lock().peer.lock() = Some((ipv4, port));
        return 0;
    }

    // Try Inet first
    if let Some(inet) = get_inet(fd as i32) {
        if addr != 0 && len >= 2 && crate::memory::space::validate_user_read_range(addr, 2) {
            let family = unsafe { *(addr as *const u16) };
            if family == AF_INET6 as u16 {
                return EAFNOSUPPORT;
            }
        }
        let (ipv4, port) = match parse_sockaddr_in(addr, len) {
            Some(v) => v,
            None => return EINVAL,
        };
        let (handle, nonblock) = {
            let inner = inet.lock();
            (inner.handle, inner.nonblock)
        };
        let local_port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let local_port = if local_port == 0 { 49152 } else { local_port };
        let remote = IpEndpoint::new(IpAddress::Ipv4(ipv4), port);

        // Initiate connection if not already connecting/connected
        let mut initiated = false;
        {
            let mut net_guard = crate::net::NET.lock();
            let iface = match net_guard.as_mut() {
                Some(i) => i,
                None => return ECONNREFUSED,
            };
            let mut sockets_guard = crate::net::SOCKETS.lock();
            let sockets = match sockets_guard.as_mut() {
                Some(s) => s,
                None => return ECONNREFUSED,
            };
            let sock = sockets.get_mut::<TcpSocket>(handle);
            match sock.state() {
                smoltcp::socket::tcp::State::Closed => {
                    match sock.connect(iface.context(), remote, local_port) {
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
            crate::net::poll();
        }

        if nonblock {
            return EINPROGRESS;
        }

        // Blocking wait until Established or Closed
        loop {
            crate::net::poll();
            let state = {
                let mut sockets_guard = crate::net::SOCKETS.lock();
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
    let listener = match LISTENERS.lock().get(&key).cloned() {
        Some(l) => l,
        None => {
            // key[0] == 0 marks the abstract namespace: a connect to a
            // never-bound abstract name is ECONNREFUSED. For a filesystem
            // path key, the path does not exist -> ENOENT.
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
        if fd < p.fd_cloexec.len() {
            p.fd_cloexec[fd] = val;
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
        loop {
            crate::net::poll();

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
            {
                let mut sockets_guard = match crate::net::SOCKETS.lock() {
                    guard if guard.is_some() => guard,
                    _ => return super::ENOMEM,
                };
                let sockets = sockets_guard.as_mut().unwrap();

                // The pool is what makes this work: a socket that has finished
                // its handshake has a 4-tuple and no longer accepts other SYNs,
                // so smoltcp queues new connections on the next listening cue.
                for &handle in pool.iter().take(pool_len) {
                    let sock = sockets.get_mut::<TcpSocket>(handle);
                    let is_connected = sock.state() == smoltcp::socket::tcp::State::Established
                        || (sock.is_active()
                            && sock.state() != smoltcp::socket::tcp::State::Listen
                            && sock.state() != smoltcp::socket::tcp::State::SynReceived);
                    if !is_connected {
                        continue;
                    }
                    let remote = sock.remote_endpoint();

                    // Refill the freed slot with a fresh listener so the pool
                    // never shrinks below the size sys_listen created.
                    let rx = SocketBuffer::new(alloc::vec![0u8; 16384]);
                    let tx = SocketBuffer::new(alloc::vec![0u8; 16384]);
                    let mut new_listener = TcpSocket::new(rx, tx);
                    new_listener.set_nagle_enabled(false);
                    let _ = new_listener.listen(port);
                    let new_handle = sockets.add(new_listener);

                    // Publish the swap while SOCKETS is still held, so a
                    // concurrent accept cannot pick the same established
                    // socket twice. Lock order is SOCKETS -> InetInner.
                    {
                        let mut inner = inet.lock();
                        inner.ready_cache &= !EPOLLIN;
                        if inner.handle == handle {
                            inner.handle = new_handle;
                        } else if let Some(slot) =
                            inner.spares.iter_mut().find(|h| **h == handle)
                        {
                            *slot = new_handle;
                        }
                    }
                    accept_res = Some((handle, remote, new_handle));
                    break;
                }
            }

            if let Some((client_handle, remote_opt, _replacement)) = accept_res {
                // If caller requested peer address, write sockaddr_in
                if addr != 0 && addr_len_ptr != 0 {
                    if crate::memory::space::validate_user_write_range(addr, 16)
                        && crate::memory::space::validate_user_write_range(addr_len_ptr, 4)
                    {
                        let remote_ep = remote_opt.unwrap_or(IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::UNSPECIFIED), 0));
                        let ip_octets: [u8; 4] = match remote_ep.addr {
                            IpAddress::Ipv4(ip) => ip.0,
                        };
                        unsafe {
                            let need = 16u32;
                            let avail = *(addr_len_ptr as *const u32);
                            let w = need.min(avail) as usize;
                            if w >= 2 {
                                *(addr as *mut u16) = AF_INET as u16;
                            }
                            if w >= 4 {
                                *(addr.wrapping_add(2) as *mut u16) = remote_ep.port.to_be();
                            }
                            if w >= 8 {
                                core::ptr::copy_nonoverlapping(ip_octets.as_ptr(), addr.wrapping_add(4) as *mut u8, 4);
                                if w > 8 {
                                    core::ptr::write_bytes(addr.wrapping_add(8) as *mut u8, 0, w - 8);
                                }
                            }
                            *(addr_len_ptr as *mut u32) = need;
                        }
                    }
                }

                let client_inner = InetInner {
                    handle: client_handle,
                    spares: Vec::new(),
                    nonblock: flags & SOCK_NONBLOCK != 0,
                    bound_port: Some(port),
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
                    netns: match crate::tasks::current_thread() {
                        Some(t) => Arc::clone(&crate::tasks::thread_process(&t).lock().namespaces.netns),
                        None => return super::ESRCH,
                    },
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
                        is_netlink: false,
                        netlink_proto: 0,
                        netlink_rx: VecDeque::new(),
                        peer_cred: Some(peer_cred),
                        own_cred: listener_own_cred,
                        local_addr: Some(listener_addr),
                        peer_addr: client_addr,
                        edge_gen: 0,
                        rcvtimeo_us: 0,
                        sndtimeo_us: 0,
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
) -> alloc::vec::Vec<u8> {
    let mut attrs: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut name_nul = name.as_bytes().to_vec();
    name_nul.push(0);
    nl_attr(&mut attrs, 3, &name_nul); // IFLA_IFNAME
    nl_attr(&mut attrs, 2, &mtu.to_ne_bytes()); // IFLA_MTU
    nl_attr(&mut attrs, 16, &[6u8]); // IFLA_OPERSTATE = IF_OPER_UP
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

/// Build an RTM_NEWADDR message for one IPv4 address (ifaddrmsg + attrs).
fn build_newaddr(
    seq: u32,
    pid: u32,
    prefixlen: u8,
    scope: u8,
    index: i32,
    addr: [u8; 4],
) -> alloc::vec::Vec<u8> {
    let mut attrs: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    nl_attr(&mut attrs, 1, &addr); // IFA_ADDRESS
    nl_attr(&mut attrs, 2, &addr); // IFA_LOCAL
    let total = 24 + attrs.len();
    let mut m = alloc::vec![0u8; total];
    m[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
    m[4..6].copy_from_slice(&20u16.to_ne_bytes()); // RTM_NEWADDR
    m[6..8].copy_from_slice(&2u16.to_ne_bytes()); // NLM_F_MULTI
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    m[12..16].copy_from_slice(&pid.to_ne_bytes());
    // ifaddrmsg @16: family=AF_INET, prefixlen, flags=0, scope, index.
    m[16] = 2;
    m[17] = prefixlen;
    m[19] = scope;
    m[20..24].copy_from_slice(&index.to_ne_bytes());
    m[24..].copy_from_slice(&attrs);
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
    let netns = { let h = crate::tasks::current_thread()?; let proc = h.lock().process.clone(); proc.lock().namespaces.netns.clone() };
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
            let name = read_name()?;
            match resolve(&name) {
                Some(_) => {
                    let flags = unsafe { *(argp.wrapping_add(16) as *const u16) } as u32;
                    if name == "lo" {
                        netns.lo_flags.store(flags, core::sync::atomic::Ordering::Relaxed);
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
    if sock.lock().netlink_proto != 0 || data.len() < 16 {
        return;
    }
    let msg_len = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let msg_type = u16::from_ne_bytes([data[4], data[5]]);
    let msg_flags = u16::from_ne_bytes([data[6], data[7]]);
    let msg_seq = u32::from_ne_bytes([data[8], data[9], data[10], data[11]]);
    if msg_flags & 0x300 != 0 {
        // NLM_F_DUMP (NLM_F_ROOT|NLM_F_MATCH): enumerate this netns's
        // interfaces/addresses, then NLMSG_DONE. The terminator is
        // load-bearing: glibc's __check_pf (getaddrinfo) loops until
        // DONE, and bwrap's loopback setup looks up `lo` via this dump
        // first (ioctl only as fallback). Loopback always exists; eth0
        // (the root ns's virtio-net, 10.0.2.15/24) only in root.
        // IFLA_ADDRESS omitted for eth0 (no MAC accessor yet).
        let reply_pid = netlink_reply_pid();
        let (is_root_ns, lo_flags) = crate::tasks::current_thread()
            .map(|t| {
                let n = crate::tasks::thread_process(&t).lock().namespaces.netns.clone();
                let f = n.lo_flags.load(core::sync::atomic::Ordering::Relaxed);
                (n.is_root, f | if f & 0x1 != 0 { 0x40 } else { 0 })
            })
            .unwrap_or((true, 0x49));
        let mut replies: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
        if msg_type == 18 {
            // RTM_GETLINK: lo flags from netns state (+RUNNING when UP),
            // ARPHRD_LOOPBACK.
            replies.push(build_newlink(msg_seq, reply_pid, 1, lo_flags, 772, "lo", 65536));
            if is_root_ns {
                replies.push(build_newlink(msg_seq, reply_pid, 2, 0x1043, 1, "eth0", 1500));
            }
        } else if msg_type == 22 {
            // RTM_GETADDR: lo 127.0.0.1/8 host-scope; eth0 /24.
            replies.push(build_newaddr(msg_seq, reply_pid, 8, 254, 1, [127, 0, 0, 1]));
            if is_root_ns {
                replies.push(build_newaddr(msg_seq, reply_pid, 24, 0, 2, [10, 0, 2, 15]));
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

pub fn sys_sendto(fd: u64, buf: u64, len: u64, flags: u64, dest_addr: u64, addr_len: u64) -> u64 {
    // Real UDP via smoltcp.
    if let Some(udp) = get_udp(fd as i32) {
        if len > 65535 {
            return EINVAL;
        }
        if !crate::memory::space::validate_user_read_range(buf, len as usize) {
            return super::EFAULT;
        }
        let data: Vec<u8> = unsafe { core::slice::from_raw_parts(buf as *const u8, len as usize).to_vec() };
        let peer = if dest_addr != 0 {
            match parse_sockaddr_in(dest_addr, addr_len) {
                Some(p) => p,
                None => return EINVAL,
            }
        } else {
            match *udp.lock().peer.lock() {
                Some(p) => p,
                None => return EINVAL,
            }
        };
        *udp.lock().peer.lock() = Some(peer);
        let nonblock = udp.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let remote = IpEndpoint::new(IpAddress::Ipv4(peer.0), peer.1);
        loop {
            crate::net::poll();
            let sent = {
                let mut guard = crate::net::SOCKETS.lock();
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => return super::ENOMEM,
                };
                let sock = set.get_mut::<smoltcp::socket::udp::Socket>(udp.lock().handle);
                if !sock.is_open() {
                    // Bind an ephemeral port on first use.
                    let port = NEXT_EPHEMERAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    let port = if port == 0 { 49152 } else { port };
                    if sock.bind(port).is_err() {
                        return EINVAL;
                    }
                }
                match sock.send_slice(&data, remote) {
                    Ok(()) => true,
                    Err(_) => false,
                }
            };
            if sent {
                return len;
            }
            if nonblock {
                return EAGAIN;
            }
            block_current_thread(PendingBlock::PipeWait);
        }
    }
    // Inet fallback: treat as write
    if let Some(inet) = get_inet(fd as i32) {
        if !crate::memory::space::validate_user_read_range(buf, len as usize) {
            return super::EFAULT;
        }
        let slice = unsafe { core::slice::from_raw_parts(buf as *const u8, len as usize) };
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
        if !crate::memory::space::validate_user_read_range(buf, len as usize) {
            return super::EFAULT;
        }
        let slice = unsafe { core::slice::from_raw_parts(buf as *const u8, len as usize) };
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
        let nonblock = udp.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        if !crate::memory::space::validate_user_write_range(buf, len as usize) {
            return super::EFAULT;
        }
        loop {
            crate::net::poll();
            let got = {
                let mut guard = crate::net::SOCKETS.lock();
                let set = match guard.as_mut() {
                    Some(s) => s,
                    None => return super::ENOMEM,
                };
                let sock = set.get_mut::<smoltcp::socket::udp::Socket>(udp.lock().handle);
                if sock.can_recv() {
                    match sock.recv() {
                        Ok((payload, meta)) => {
                            let n = (payload.len() as u64).min(len);
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    payload.as_ptr(),
                                    buf as *mut u8,
                                    n as usize,
                                );
                            }
                            // Report the true source endpoint.
                            if src_addr != 0 && addr_len_ptr != 0
                                && crate::memory::space::validate_user_write_range(src_addr, 16)
                                && crate::memory::space::validate_user_write_range(addr_len_ptr, 4)
                            {
                                // Irrefutable: `RecvMeta.endpoint` is an
                                // `IpEndpoint`, and `Ipv4` is its only address
                                // variant, so this used to be an `if let` the
                                // compiler could prove always matches.
                                let IpEndpoint {
                                    addr: IpAddress::Ipv4(ip),
                                    port,
                                } = meta.endpoint;
                                let ip_bytes = ip.as_bytes();
                                unsafe {
                                    *(src_addr as *mut u16) = AF_INET as u16;
                                    *(src_addr.wrapping_add(2) as *mut u16) = port.to_be();
                                    core::ptr::copy_nonoverlapping(
                                        ip_bytes.as_ptr(),
                                        src_addr.wrapping_add(4) as *mut u8,
                                        4,
                                    );
                                    core::ptr::write_bytes(
                                        src_addr.wrapping_add(8) as *mut u8,
                                        0,
                                        8,
                                    );
                                    *(addr_len_ptr as *mut u32) = 16;
                                }
                            }
                            Some(n)
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                }
            };
            if let Some(n) = got {
                return n;
            }
            if nonblock {
                return EAGAIN;
            }
            block_current_thread(PendingBlock::PipeWait);
        }
    }
    if let Some(inet) = get_inet(fd as i32) {
        if !crate::memory::space::validate_user_write_range(buf, len as usize) {
            return super::EFAULT;
        }
        let slice = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, len as usize) };
        let nb = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        match inet_read(&inet, slice, nb) {
            Ok(n) => {
                if src_addr != 0 && addr_len_ptr != 0
                    && crate::memory::space::validate_user_write_range(src_addr, 16)
                    && crate::memory::space::validate_user_write_range(addr_len_ptr, 4)
                {
                    unsafe {
                        *(src_addr as *mut u16) = AF_INET as u16;
                        *(addr_len_ptr as *mut u32) = 16;
                    }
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
            if !crate::memory::space::validate_user_write_range(buf, len as usize) {
                return super::EFAULT;
            }
            loop {
                // Route replies are addressed to this socket; uevents are
                // broadcast to every bound netlink socket.
                let msg = if proto == 0 {
                    sock.lock().netlink_rx.pop_front()
                } else {
                    crate::drivers::uevent::dequeue()
                };
                if let Some(msg) = msg {
                    // ponytail: datagram truncated to fit, like Linux netlink
                    // (no MSG_TRUNC — the P1T4 listener sizes its buffer).
                    let n = (msg.len() as u64).min(len);
                    unsafe {
                        core::ptr::copy_nonoverlapping(msg.as_ptr(), buf as *mut u8, n as usize);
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
                    return n;
                }
                if nonblock {
                    return EAGAIN;
                }
                block_current_thread(PendingBlock::PipeWait);
            }
        }
    }
    // ponytail: AF_UNIX connected recv (recv() == recvfrom with NULL addr).
    if let Some((sock, _)) = get_sock_and_file(fd as i32) {
        if !crate::memory::space::validate_user_write_range(buf, len as usize) {
            return super::EFAULT;
        }
        let slice = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, len as usize) };
        let nb = sock.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        let peek = flags as i32 & MSG_PEEK != 0;
        match sock_read(&sock, slice, nb, peek) {
            Ok(n) => return n as u64,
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
) -> Result<usize, u64> {
    let _span = crate::prof::span(crate::prof::P::UnixRecv);
    let deadline = sock_deadline_us(sock.lock().rcvtimeo_us);
    loop {
        {
            let s = sock.lock();
            let (stream, my_end) = match &s.kind {
                SockKind::Connected(st, e) => (st.clone(), *e),
                _ => return Err(ENOTSOCK),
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
                    let n = front.len.min(buf.len());
                    // Copy n bytes from head, wrap-aware.
                    let mut read = 0;
                    let mut head = q.head;
                    while read < n {
                        let chunk = (RING_BUF_SIZE - head).min(n - read);
                        buf[read..read + chunk].copy_from_slice(&q.buf[head..head + chunk]);
                        head = (head + chunk) % RING_BUF_SIZE;
                        read += chunk;
                    }
                    if !peek {
                        q.head = head;
                        q.count -= n;
                        // Advance the front message; pop when fully consumed.
                        if let Some(mut m) = q.msgs.front_mut() {
                            m.len -= n;
                            if m.len == 0 {
                                q.msgs.pop_front();
                            }
                        }
                        stream.buffered[my_end]
                            .fetch_sub(n, core::sync::atomic::Ordering::Release);
                        q.out_gen += 1;
                    }
                    let do_log = crate::tasks::current_thread()
                        .map(|t| crate::tasks::thread_process(&t).lock().pid).unwrap_or(0) == 3;
                    let n_log = n;
                    drop(q);
                    drop(s);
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
                    return Ok(n);
                }
            }
            // EOF once drained: peer gone or peer SHUT_WR, or our own
            // SHUT_RD (queued data above stays readable first).
            if stream.peer_write_closed(my_end)
                || stream.shutdown[my_end].load(core::sync::atomic::Ordering::Acquire) & 1 != 0
            {
                return Ok(0);
            }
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
    if unix_send_peer_closed(stream, my_end) {
        return Err(super::EPIPE);
    }
    let peer = my_end ^ 1;
    let mut q = stream.bufs[peer].lock();
    if buf.is_empty() {
        if let Some(v) = fds {
            if !v.is_empty() {
                q.msgs.push_back(RingMsg {
                    len: 0,
                    fds: core::mem::take(v),
                });
                q.in_gen += 1;
                stream.buffered[peer]
                    .store(q.count, core::sync::atomic::Ordering::Release);
                drop(q);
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
    q.msgs.push_back(RingMsg { len: n, fds: chunk_fds });
    q.in_gen += 1;
    stream.buffered[peer]
        .store(q.count, core::sync::atomic::Ordering::Release);
    drop(q);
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
            _ => return Err(ENOTSOCK),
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


pub fn sock_entry_ready(e: &SockWqEntry) -> bool {
    match &e.kind {
        // Dead socket (Weak upgrade miss): never ready; the entry is
        // pruned by wake_ready_sockets.
        PollSockKind::Inet(w) => w.upgrade().map_or(false, |inet| inet_readiness(&inet) != 0),
        PollSockKind::Udp(w) => w.upgrade().map_or(false, |udp| {
            let (r, wr) = udp_readiness(&udp);
            r || wr
        }),
        PollSockKind::Unix(w) => w.upgrade().map_or(false, |sock| sock_readiness(&sock) != 0),
    }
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

/// Drain + claim-wake `entry` waiters. Caller must hold SCHEDULER.
fn wake_sock_entry(entry: &SockWqEntry) {
    crate::tasks::FD_ACTIVITY_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    entry.gen_ctr.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let waiters: alloc::vec::Vec<crate::tasks::ThreadHandle> = {
        let mut q = entry.q.lock();
        core::mem::take(&mut *q).into_iter().collect()
    };
    if waiters.is_empty() {
        return;
    }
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
        if sock_entry_ready(&e) {
            wake_socket_id(id);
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
    if msg_ptr == 0 || !crate::memory::space::validate_user_read_range(msg_ptr, MSGHDR_SZ as usize) {
        return Err(EINVAL);
    }
    unsafe {
        let iov = *(msg_ptr.wrapping_add(16) as *const u64);
        let iovlen = *(msg_ptr.wrapping_add(24) as *const u64);
        let control = *(msg_ptr.wrapping_add(32) as *const u64);
        let controllen = *(msg_ptr.wrapping_add(40) as *const u64);
        if iovlen > 1024 || (iovlen > 0 && iov == 0) {
            return Err(EINVAL);
        }
        if !crate::memory::space::validate_user_read_range(iov, (iovlen * 16) as usize) {
            return Err(EINVAL);
        }
        Ok((iov, iovlen, control, controllen, msg_ptr))
    }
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
                let mut payload = Vec::new();
                unsafe {
                    for i in 0..iovlen as usize {
                        let b = *(iov.wrapping_add(i as u64 * 16) as *const u64);
                        let l = *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64);
                        if l == 0 { continue; }
                        if b == 0 || !crate::memory::space::validate_user_read_range(b, l as usize) {
                            return EINVAL;
                        }
                        payload.extend_from_slice(core::slice::from_raw_parts(b as *const u8, l as usize));
                    }
                }
                if payload.is_empty() { return 0; }
                let nonblock = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
                match inet_write(&inet, &payload, nonblock) {
                    Ok(n) => return n as u64,
                    Err(e) => return e,
                }
            }
            return ENOTSOCK;
        }
    };
    let (iov, iovlen, control, controllen, _) = match parse_msghdr(msg_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };

    let mut payload = Vec::new();
    unsafe {
        for i in 0..iovlen as usize {
            let b = *(iov.wrapping_add(i as u64 * 16) as *const u64);
            let l = *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64);
            if l == 0 {
                continue;
            }
            if b == 0 || !crate::memory::space::validate_user_read_range(b, l as usize) {
                return EINVAL;
            }
            payload.extend_from_slice(core::slice::from_raw_parts(b as *const u8, l as usize));
        }
    }
    // Control data: SCM_RIGHTS only. Store OpenFile clones so they survive
    // until the receiver collects them. Collected BEFORE the empty-payload
    // check: an fd-only sendmsg (zero payload bytes) is a real message on
    // Linux and must deliver its fds, not be silently dropped.
    let mut fds: Vec<Arc<SpinLock<OpenFile>>> = Vec::new();
    let sender_table: Vec<Option<Arc<SpinLock<OpenFile>>>> = {
        let t = crate::tasks::current_thread().unwrap();
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        p.fd_table.clone()
    };
    let mut c = control;
    let cend = control.wrapping_add(controllen);
    while controllen > 0 && c + 16 <= cend {
        if !crate::memory::space::validate_user_read_range(c, 16) {
            break;
        }
        let clen = unsafe { *(c as *const u64) };
        let clevel = unsafe { *((c + 8) as *const u32) };
        let ctype = unsafe { *((c + 12) as *const u32) };
        if clen < 16 || c + clen > cend {
            break;
        }
        if clevel == SOL_SOCKET && ctype == SCM_RIGHTS && clen > 16 {
            let nfds = ((clen - 16) / 4) as usize;
            if crate::memory::space::validate_user_read_range(c + 16, nfds * 4) {
                unsafe {
                    for i in 0..nfds {
                        let sfd = *((c + 16 + (i * 4) as u64) as *const i32);
                        // Linux fails the whole sendmsg with EBADF if any
                        // SCM_RIGHTS fd is invalid, and sends nothing.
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

    // Connected-stream extraction. The pre-existing non-Connected arm
    // returned EPIPE (preserved); netlink was handled above.
    let (stream, my_end) = {
        let s = sock.lock();
        match &s.kind {
            SockKind::Connected(st, e) => (st.clone(), *e),
            _ => return super::EPIPE,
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

/// 47
pub fn sys_recvmsg(fd: u64, msg_ptr: u64, flags: u64) -> u64 {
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

fn sys_recvmsg_inner(fd: u64, msg_ptr: u64, flags: u64) -> u64 {
    // Inet path
    if let Some(inet) = get_inet(fd as i32) {
        let (iov, iovlen, control, controllen, _) = match parse_msghdr(msg_ptr) {
            Ok(v) => v,
            Err(e) => return e,
        };
        // For Tcp, recv into iovecs via inet_read
        // We need to collect total to read: try to read into temp then copy to iovecs.
        // Use a temporary buffer sized to sum of iov lens (cap 64K)
        let mut total_len: usize = 0;
        unsafe {
            for i in 0..iovlen as usize {
                let l = *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64) as usize;
                total_len = total_len.saturating_add(l);
            }
        }
        if total_len == 0 { return 0; }
        let mut tmp = alloc::vec![0u8; total_len.min(65536)];
        let nonblock = inet.lock().nonblock || (flags as i32 & MSG_DONTWAIT != 0);
        // MSG_WAITALL (Ferrite inet.rs shape): keep reading until the
        // full iov total arrives; EOF short-counts, error after
        // progress returns the partial count, timeout (EAGAIN from
        // SO_RCVTIMEO) likewise. Bounded by the 64K temp cap.
        const MSG_WAITALL: u64 = 0x100;
        let want_all = flags & MSG_WAITALL != 0 && !nonblock;
        let target = tmp.len();
        let mut n = 0usize;
        loop {
            match inet_read(&inet, &mut tmp[n..], nonblock) {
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
        // copy out to iovecs
        let mut remaining = &tmp[..n];
        let mut written = 0usize;
        for i in 0..iovlen as usize {
            if remaining.is_empty() { break; }
            let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
            let l = unsafe { *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64) } as usize;
            if b == 0 || l == 0 { continue; }
            if !crate::memory::space::validate_user_write_range(b, l) { return EINVAL; }
            let take = remaining.len().min(l);
            unsafe { core::ptr::copy_nonoverlapping(remaining.as_ptr(), b as *mut u8, take); }
            remaining = &remaining[take..];
            written += take;
        }
        unsafe {
            (msg_ptr.wrapping_add(8) as *mut u64).write(0);
            (msg_ptr.wrapping_add(40) as *mut u64).write(0);
            (msg_ptr.wrapping_add(48) as *mut i64).write(0);
            let _ = control; let _ = controllen;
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
                    match p.fd_table.get(fd as usize) {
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
            loop {
                let msg = if proto == 0 {
                    sock.lock().netlink_rx.pop_front()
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

                // Copy the datagram into the caller's iovecs, truncating to
                // their total length like Linux netlink does.
                let mut written = 0usize;
                for i in 0..iovlen as usize {
                    if written >= msg.len() {
                        break;
                    }
                    let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
                    let l = unsafe {
                        *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64)
                    } as usize;
                    if b == 0 || l == 0 {
                        continue;
                    }
                    if !crate::memory::space::validate_user_write_range(b, l) {
                        return EINVAL;
                    }
                    let take = (msg.len() - written).min(l);
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            msg.as_ptr().add(written),
                            b as *mut u8,
                            take,
                        );
                    }
                    written += take;
                }

                unsafe {
                    let name = *(msg_ptr as *const u64);
                    let namelen = *(msg_ptr.wrapping_add(8) as *const u32);
                    if name != 0
                        && namelen >= 12
                        && crate::memory::space::validate_user_write_range(name, 12)
                    {
                        // struct sockaddr_nl { family, pad, pid, groups }.
                        // The reply comes from the kernel, so pid == 0; glibc
                        // filters out messages whose source port is nonzero.
                        *(name as *mut u16) = AF_NETLINK as u16;
                        *(name.wrapping_add(2) as *mut u16) = 0;
                        *(name.wrapping_add(4) as *mut u32) = 0;
                        *(name.wrapping_add(8) as *mut u32) = 0;
                        *(msg_ptr.wrapping_add(8) as *mut u32) = 12;
                    } else {
                        *(msg_ptr.wrapping_add(8) as *mut u32) = 0;
                    }
                    *(msg_ptr.wrapping_add(40) as *mut u64) = 0; // msg_controllen
                    *(msg_ptr.wrapping_add(48) as *mut i32) = 0; // msg_flags
                }
                return written as u64;
            }
        }
    }

    let sock_timeout_deadline = sock_deadline_us(sock.lock().rcvtimeo_us);
    loop {
        let (mut written, mut fds, mut eof) = (0, Vec::new(), false);
        let mut consumed_zero = false;
        let mut took_fds = false;
        let mut retry = false;
        {
            let s = sock.lock();
            let (stream, my_end) = match &s.kind {
                SockKind::Connected(st, e) => (st.clone(), *e),
                _ => return ENOTSOCK,
            };
            let mut q = stream.bufs[my_end].lock();
            if let Some(front) = q.msgs.front() {
                if front.len > 0 {
                    // Have data: copy from head into caller iovecs, wrap-aware.
                    // Ancillary fds are NOT cloned here: they are taken
                    // (once) only by a consuming read below, so MSG_PEEK
                    // never installs fds and partial reads never redeliver.
                    fds = Vec::new();
                    let mut to_read = front.len;
                    let mut head = q.head;
                    written = 0;
                    for i in 0..iovlen as usize {
                        if written >= to_read {
                            break;
                        }
                        let b = unsafe { *(iov.wrapping_add(i as u64 * 16) as *const u64) };
                        let l = unsafe {
                            *(iov.wrapping_add(i as u64 * 16).wrapping_add(8) as *const u64)
                        } as usize;
                        if b == 0 || l == 0 {
                            continue;
                        }
                        if !crate::memory::space::validate_user_write_range(b, l) {
                            return EINVAL;
                        }
                        let remaining = to_read - written;
                        let n = remaining.min(l);
                        // Copy n bytes from head, wrap-aware.
                        let mut copied = 0;
                        let mut h = head;
                        while copied < n {
                            let chunk = (RING_BUF_SIZE - h).min(n - copied);
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    q.buf[h..h + chunk].as_ptr(),
                                    b as *mut u8,
                                    chunk,
                                );
                            }
                            h = (h + chunk) % RING_BUF_SIZE;
                            copied += chunk;
                        }
                        head = h;
                        written += n;
                    }
                    if !peek {
                        q.head = head;
                        q.count -= written;
                        // Advance front message(s); pop when fully consumed.
                        let mut remaining = written;
                        while remaining > 0 {
                            if let Some(mut m) = q.msgs.front_mut() {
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
                            written,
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
                fds = Vec::new();
                written = 0;
                eof = true;
            } else {
                fds = Vec::new();
                written = 0;
                eof = false;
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
        let mut msg_flags: i32 = 0;
        if control != 0 && controllen > 0
            && !crate::memory::space::validate_user_write_range(control, controllen as usize)
        {
            return super::EFAULT;
        }
        let attach_space: usize = if control != 0 { controllen as usize } else { 0 };
        let attach_fits: usize = if attach_space >= 16 { (attach_space - 16) / 4 } else { 0 };
        let attach_take: usize = fds.len().min(attach_fits);
        if attach_take < fds.len() {
            msg_flags |= 0x8; // MSG_CTRUNC
        }
        if attach_take > 0 {
            let mut new_fds: Vec<i32> = Vec::new();
            for of in fds.iter().take(attach_take) {
                let (vnode, path, oflags) = {
                    let file = of.lock();
                    (file.clone_vnode(), file.path.clone(), file.flags)
                };
                if let Ok((_pid, nfd)) = super::epoll::alloc_fd_for_vnode(vnode, 0) {
                    if let Some(t) = crate::tasks::current_thread() {
                        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                        if let Some(Some(slot)) = p.fd_table.get(nfd) {
                            // ponytail: Linux shares the whole open file
                            // description over SCM_RIGHTS — flags (notably
                            // O_NONBLOCK) and path must follow the clone,
                            // or the receiver spuriously blocks forever.
                            let mut s = slot.lock();
                            s.flags = oflags;
                            if !path.is_empty() {
                                s.path = path.clone();
                            }
                        }
                    }
                    // ponytail: SCM clones the description (not shared
                    // like Linux); the clone still needs its own evdev
                    // stream, minor riding in the cloned VNode.
                    //
                    // Collect the key+minor under process.lock(), then
                    // drop it before registering. `input_register` reads
                    // current_thread().process.lock() for its diagnostic
                    // pid, and SpinLock is non-reentrant: holding
                    // process.lock() across that call panicked the whole
                    // kernel the first time a seatd-style compositor
                    // received an input fd over SCM_RIGHTS.
                    let input_stream = {
                        let t = crate::tasks::current_thread();
                        t.and_then(|t| {
                            let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
                            let slot = p.fd_table.get(nfd)?.as_ref()?;
                            let minor = match slot.lock().vnode {
                                crate::fs::vfs::VNode::InputEventDevice { minor }
                                | crate::fs::vfs::VNode::InputMiceDevice { minor } => minor,
                                _ => return None,
                            };
                            Some((alloc::sync::Arc::as_ptr(slot) as usize, minor))
                        })
                    };
                    if let Some((key, minor)) = input_stream {
                        crate::drivers::keyboard::input_register(key, minor);
                    }
                    crate::dprintln!("sys_recvmsg: SCM_RIGHTS installed fd={} path='{}'", nfd, path);
                    new_fds.push(nfd as i32);
                }
            }
            let cmsg_len = 16 + new_fds.len() * 4;
            let clen = cmsg_len.div_ceil(8) * 8;
            if !new_fds.is_empty() {
                unsafe {
                    (control as *mut u64).write(cmsg_len as u64);
                    ((control.wrapping_add(8)) as *mut u32).write(SOL_SOCKET);
                    ((control.wrapping_add(12)) as *mut u32).write(SCM_RIGHTS);
                    for (i, f) in new_fds.iter().enumerate() {
                        ((control.wrapping_add(16 + (i * 4) as u64)) as *mut i32)
                            .write(*f);
                    }
                }
                ctrl_used = clen as u64;
            }
        }
        unsafe {
            (msg_ptr.wrapping_add(8) as *mut u64).write(0);
            (msg_ptr.wrapping_add(40) as *mut u64).write(ctrl_used);
            (msg_ptr.wrapping_add(48) as *mut i64).write(msg_flags as i64);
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
        if written > 0 || consumed_zero || took_fds {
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
            is_netlink: false,
            netlink_proto: 0,
            netlink_rx: VecDeque::new(),
            peer_cred: Some(current_cred),
            own_cred: Some(current_cred),
            local_addr: None,
            peer_addr: None,
            edge_gen: 0,
            rcvtimeo_us: 0,
            sndtimeo_us: 0,
        }))
    };
    let r = super::epoll::alloc_fd_for_vnode(VNode::UnixSocket(mk(0)), 0);
    let w = super::epoll::alloc_fd_for_vnode(VNode::UnixSocket(mk(1)), 0);
    match (r, w) {
        (Ok((_, a)), Ok((_, b))) => unsafe {
            (sv as *mut i32).write(a as i32);
            ((sv + 4) as *mut i32).write(b as i32);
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

/// 55: `getsockopt(fd, level, optname, optval, optlen)`
pub fn sys_getsockopt(fd: u64, level: u64, optname: u64, optval: u64, optlen: u64) -> u64 {
    if !crate::memory::space::validate_user_write_range(optlen, 4) {
        return super::EFAULT;
    }
    let current_len = unsafe { *(optlen as *const u32) } as usize;

    const SOL_SOCKET_U64: u64 = 1;
    const SO_TYPE: u64 = 3;
    const SO_ERROR: u64 = 4;
    const SO_SNDBUF: u64 = 7;
    const SO_RCVBUF: u64 = 8;
    const SO_PEERCRED: u64 = 17;

    if level == SOL_SOCKET_U64 {
        if optname == SO_SNDBUF || optname == SO_RCVBUF {
            // Linux reports the doubled kernel accounting value; the
            // default is 212992. Chromium's IPC layer CHECKs
            // buf_len > 0 on SO_SNDBUF at channel setup — the generic
            // zero fallback below abort()ed Firefox there.
            if current_len >= 4 {
                if !crate::memory::space::validate_user_write_range(optval, 4) {
                    return super::EFAULT;
                }
                unsafe {
                    *(optval as *mut i32) = 212992;
                    *(optlen as *mut u32) = 4;
                }
            }
            return 0;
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
                    let handle = inet.lock().handle;
                    if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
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
                let stype = if get_udp(fd as i32).is_some() {
                    2 // SOCK_DGRAM
                } else {
                    1 // SOCK_STREAM
                };
                unsafe {
                    *(optval as *mut i32) = stype;
                    *(optlen as *mut u32) = 4;
                }
            }
            return 0;
        }
    }

    // ponytail: no IP source-routing options are ever set — report zero
    // length (sshd fatals on nonzero, killing every inbound connection).
    const IPPROTO_IP_U64: u64 = 0;
    const IP_OPTIONS: u64 = 4;
    if level == IPPROTO_IP_U64 && optname == IP_OPTIONS {
        unsafe {
            *(optlen as *mut u32) = 0;
        }
        return 0;
    }

    if current_len >= 4 && optval != 0 {
        if crate::memory::space::validate_user_write_range(optval, 4) {
            unsafe {
                *(optval as *mut i32) = 0;
                *(optlen as *mut u32) = 4;
            }
        }
    }
    0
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
        return super::ENOTSOCK;
    }

    if optval != 0 && optlen >= 4 {
        if !crate::memory::space::validate_user_read_range(optval, 4) {
            return super::EFAULT;
        }
        let val = unsafe { *(optval as *const i32) };
        if level == IPPROTO_TCP && optname == TCP_NODELAY {
            if let Some(inet) = get_inet(fd as i32) {
                let handle = inet.lock().handle;
                if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
                    if let Some(set) = guard.as_mut() {
                        let sock = set.get_mut::<TcpSocket>(handle);
                        sock.set_nagle_enabled(val == 0);
                    }
                }
            }
            return 0;
        }
        if level == SOL_SOCKET_U64 && (optname == SO_REUSEADDR || optname == SO_REUSEPORT) {
            // Record the reuse flag so sys_listen can allow rebinding a port
            // that a previous (possibly lingering) socket holds. Previously a
            // no-op: the value was silently dropped, so a server restart could
            // spuriously hit EADDRINUSE.
            if let Some(inet) = get_inet(fd as i32) {
                inet.lock().reuse_addr = val != 0;
            }
            return 0;
        }
    }
    0
}

/// 48: `shutdown(fd, how)` — how: 0 = SHUT_RD, 1 = SHUT_WR, 2 = SHUT_RDWR.
pub fn sys_shutdown(fd: u64, how: u64) -> u64 {
    if let Some(inet) = get_inet(fd as i32) {
        if how > 2 {
            return super::EINVAL;
        }
        let handle = inet.lock().handle;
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
        if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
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
        crate::net::poll();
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
        if addr != 0 && max_len >= 16 && crate::memory::space::validate_user_write_range(addr, 16) {
            let handle = inet.lock().handle;
            let mut ep_opt = None;
            if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
                if let Some(set) = guard.as_mut() {
                    let sock = set.get_mut::<TcpSocket>(handle);
                    ep_opt = sock.local_endpoint();
                }
            }
            let bound_port = inet.lock().bound_port.unwrap_or(0);
            let port = ep_opt.map(|ep| ep.port).unwrap_or(bound_port);
            unsafe {
                *(addr as *mut u16) = AF_INET as u16;
                *(addr.wrapping_add(2) as *mut u16) = port.to_be();
                *(addr.wrapping_add(4) as *mut u32) = 0; // 0.0.0.0
                core::ptr::write_bytes(addr.wrapping_add(8) as *mut u8, 0, 8);
                *(addrlen as *mut u32) = 16;
            }
        }
        return 0;
    }
    // udp AF_INET
    if let Some(_udp) = get_udp(fd as i32) {
        let max_len = unsafe { *(addrlen as *const u32) } as usize;
        if addr != 0 && max_len >= 16 && crate::memory::space::validate_user_write_range(addr, 16) {
            unsafe {
                *(addr as *mut u16) = AF_INET as u16;
                *(addr.wrapping_add(2) as *mut u16) = 0;
                *(addr.wrapping_add(4) as *mut u32) = 0;
                core::ptr::write_bytes(addr.wrapping_add(8) as *mut u8, 0, 8);
                *(addrlen as *mut u32) = 16;
            }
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
                let pid = crate::tasks::current_thread()
                    .map(|t| crate::tasks::thread_process(&t).lock().pid as u32)
                    .unwrap_or(0);
                unsafe {
                    *(addr as *mut u16) = AF_NETLINK as u16;
                    *(addr.wrapping_add(2) as *mut u16) = 0;
                    *(addr.wrapping_add(4) as *mut u32) = pid;
                    *(addr.wrapping_add(8) as *mut u32) = 1;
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
        if addr != 0 && max_len >= 16 && crate::memory::space::validate_user_write_range(addr, 16) {
            let handle = inet.lock().handle;
            let mut ep_opt = None;
            if let Some(mut guard) = crate::net::SOCKETS.try_lock() {
                if let Some(set) = guard.as_mut() {
                    let sock = set.get_mut::<TcpSocket>(handle);
                    ep_opt = sock.remote_endpoint();
                }
            }
            if let Some(remote) = ep_opt {
                let ip_octets: [u8; 4] = match remote.addr {
                    IpAddress::Ipv4(ip) => ip.0,
                };
                unsafe {
                    *(addr as *mut u16) = AF_INET as u16;
                    *(addr.wrapping_add(2) as *mut u16) = remote.port.to_be();
                    core::ptr::copy_nonoverlapping(ip_octets.as_ptr(), addr.wrapping_add(4) as *mut u8, 4);
                    core::ptr::write_bytes(addr.wrapping_add(8) as *mut u8, 0, 8);
                    *(addrlen as *mut u32) = 16;
                }
                return 0;
            } else {
                return super::ENOTCONN;
            }
        }
        return 0;
    }
    if get_udp(fd as i32).is_some() {
        let max_len = unsafe { *(addrlen as *const u32) } as usize;
        if addr != 0 && max_len >= 16 && crate::memory::space::validate_user_write_range(addr, 16) {
            unsafe {
                *(addr as *mut u16) = AF_INET as u16;
                *(addr.wrapping_add(2) as *mut u16) = 0;
                *(addr.wrapping_add(4) as *mut u32) = 0;
                core::ptr::write_bytes(addr.wrapping_add(8) as *mut u8, 0, 8);
                *(addrlen as *mut u32) = 16;
            }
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
