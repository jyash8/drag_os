# DragOS vs Linux — Network Stack Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.
> **Reconciled:** 2026-12-21 against `artifacts/linux-gaps/AUDIT.md` and the live tree.
> Current paths live under `crates/kernel/src/syscalls/net.rs` and `fsio.rs`.

## Summary

- **0 OPEN** entries remain from the original NET-C1 / NET-H1 / NET-M1–M5 / NET-L1–L2 list.
- Additional post-audit coverage: `recvmmsg` (299) and `sendmmsg` (307) are now dispatched
  at `crates/kernel/src/syscalls/mod.rs:1630-1631`.

## Fixed (originally CRITICAL / HIGH / MEDIUM / LOW)

### NET-C1. `SO_REUSEADDR` is a no-op — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:6641-6649`, field `:407-416`, reserve `:468`.
  Sets `InetInner.reuse_addr`; `bind`/`listen` consult it.
- *was: `sys_setsockopt(SO_REUSEADDR)` returned success without storing the flag.*

### NET-H1. No netlink multicast group subscription — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:6578-6612`.
  `NETLINK_ADD_MEMBERSHIP`/`DROP_MEMBERSHIP` update the socket's `nl_groups`.
- *was: relied on a global `UEVENT_QUEUE` broadcast workaround only.*

### NET-M1. TCP `shutdown(SHUT_WR)` closes the whole socket — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:6745-6785`.
  Half-close flags + `rd_drain` keep buffered RX readable after FIN.
- *was: `SHUT_WR` and `SHUT_RDWR` both called `sock.close()`.*

### NET-M2. `bind()` is lazy until `listen()` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:406-410,468-521,1774-1802`.
  `bind` reserves immediately; `reserved_port` is released in `InetInner::drop`.
- *was: `sys_bind` only recorded `bound_port` and never released it on close.*

### NET-M3. `SCM_RIGHTS` passes clones, not OFD shares — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:5192` (send), `:5810` (recv install).
  Passes and installs the same `OpenFile` `Arc`.
- *was: cloned the `OpenFile` instead of sharing the description.*

### NET-M4. `MSG_CTRUNC` not reported — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:5791-5831`.
  Sets `MSG_CTRUNC` in `msg_flags` and closes excess fds.
- *was: silently truncated cmsgs.*

### NET-M5. `close_range(CLOSE_RANGE_CLOEXEC)` unsupported — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/fsio.rs:4154-4178`.
  Marks open fds close-on-exec.
- *was: rejected `CLOSE_RANGE_CLOEXEC`.*

### NET-L1. Netlink dump returns only `NLMSG_DONE` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:2949-3052,3063-3204`.
  `RTM_GETLINK`/`GETADDR`/`GETROUTE` emit real messages before `NLMSG_DONE`.
- *was: returned only the terminator message.*

### NET-L2. `getsockname` for netlink returns `groups=1` — **FIXED**
- **Evidence:** `crates/kernel/src/syscalls/net.rs:6914-6920`.
  Reports the socket's real `nl_pid`/`nl_groups` (`0`/`0` when unbound).
- *was: hard-coded `groups = 1`.*

## Verified-correct

- **Peer credentials (`SO_PEERCRED`)**: captured at `sys_connect`, installed by `sys_accept4`, returned by `getsockopt(SO_PEERCRED)`; `sys_socketpair` sets `peer_cred = Some(current_cred())` on both ends.
- **`socketpair(AF_UNIX, SOCK_STREAM)`**: bidirectional pair with shared `UnixStream`.
- **fd dup/close-on-exec semantics**: `sys_dup`/`dup2`/`dup3`/`close`/`close_range` clean up vnode-specific state.
- **Close-on-exec flags** set correctly in `sys_accept4`, `sys_socketpair`, `sys_dup3`.
- **Multi-message datagrams**: `recvmmsg` (299) and `sendmmsg` (307) dispatched (`crates/kernel/src/syscalls/mod.rs:1630-1631`).
