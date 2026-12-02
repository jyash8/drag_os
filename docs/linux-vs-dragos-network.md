# DragOS vs Linux — Network Stack Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.

## CRITICAL

### NET-C1. SO_REUSEADDR is a no-op
`sys_setsockopt(SO_REUSEADDR)` returns success unconditionally (`net.rs` 2370–2372) without enabling port reuse on the smoltcp TCP socket (smoltcp has no `set_reuse_addr`; it rejects duplicate binds). Applications expecting to bind multiple sockets to one port or rebind after close fail. **Affects:** dropbear/SSH restart, web servers.

## HIGH

### NET-H1. No netlink multicast group subscription
No `NETLINK_ADD_MEMBERSHIP`/`DROP_MEMBERSHIP` support; `netlink_proto` only distinguishes route (0) from uevent (15). Multicast subscribers (udev/seatd hotplug, route-change notifications) receive nothing. The kernel broadcasts uevents via a shared global `UEVENT_QUEUE` workaround — a race/buffer-overflow risk for hotplug.

## MEDIUM

### NET-M1. TCP shutdown(SHUT_WR) closes the whole socket
For Inet sockets (`net.rs` 2380–2397), SHUT_WR and SHUT_RDWR both call `sock.close()` (smoltcp has no partial shutdown), dropping pending receive data. A program that writes a response then calls `shutdown(SHUT_WR)` before reading loses incoming data. Unix sockets handle shutdown correctly (sets a bit → EOF).

### NET-M2. bind() is lazy until listen()
`sys_bind` (`net.rs` 707–723) only records `bound_port`; the real bind happens in `sys_listen` (`net.rs` 800). Port collision checks occur at listen time. Rebinding after close may fail because `InetInner::drop` doesn't release the port from `bound_port`. Concurrent listeners on one port (SO_REUSEADDR/SO_REUSEPORT) unsupported.

### NET-M3. SCM_RIGHTS passes clones, not OFD shares
Linux SCM_RIGHTS passes the *same* open file description (both fds share offset/flags). DragOS passes a clone of the `OpenFile` (`net.rs` 1768, 2069), so `lseek`/`fcntl(F_SETFL)` are not shared. Fine for Wayland/seatd (which only need the fd to exist); surprising for coordinated I/O.

### NET-M4. MSG_CTRUNC not reported
If the control buffer is too small for SCM_RIGHTS fds, Linux returns `MSG_CTRUNC` in msg_flags and still delivers data. DragOS silently truncates the cmsg. Low risk for Wayland (cmsgs small enough for 4K buffers).

### NET-M5. close_range(CLOSE_RANGE_CLOEXEC) unsupported
`sys_close_range` rejects any flag other than 0 or `CLOSE_RANGE_UNSHARE` (`fsio.rs` 1606–1608). bubblewrap's `--share-net` path uses `CLOSE_RANGE_CLOEXEC`.

## LOW

### NET-L1. Netlink dump returns only NLMSG_DONE
Route/interface enumeration (`ip route`, dhcpcd) returns empty data (just the NLMSG_DONE terminator). This is sufficient for `getaddrinfo` (glibc `__check_pf` needs only the terminator). Correct behavior: `nl_pid = 0` in kernel replies (verified in `sys_getsockname`/recvfrom path).

### NET-L2. getsockname for netlink returns groups=1
Linux returns groups=0 for an unbound netlink socket; DragOS writes 1 (`net.rs` 2483). Cosmetic.

## Verified-correct

- **Peer credentials (SO_PEERCRED)**: captured at `sys_connect`, installed by `sys_accept4`, returned by `getsockopt(SO_PEERCRED)` — matches Linux for dbus-daemon EXTERNAL auth. `sys_socketpair` sets `peer_cred = Some(current_cred())` on both ends.
- **socketpair(AF_UNIX, SOCK_STREAM)**: bidirectional pair with shared UnixStream — matches Linux.
- **fd dup/close-on-exec semantics**: `sys_dup` finds lowest free slot; `dup2` closes existing at newfd; `dup3` rejects oldfd==newfd; `close`/`close_range` clean up vnode-specific state (pipe wakes, pty release, input unregister, mount open-count).
- **Close-on-exec flags** set correctly in `sys_accept4`, `sys_socketpair`, `sys_dup3`.
