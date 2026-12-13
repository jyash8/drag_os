use super::*;
use super::super::epoll::{EPOLLOUT, EPOLLIN, EPOLLHUP, EPOLLERR};

pub(crate) fn sys_poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> u64 {
    if nfds == 0 {
        return 0;
    }
    let bytes = match nfds.checked_mul(core::mem::size_of::<PollFd>()) {
        Some(bytes) => bytes,
        None => return EINVAL,
    };
    if !validate_user_write_range(fds as u64, bytes) {
        return EFAULT;
    }
    let fds: &mut [PollFd] = unsafe { core::slice::from_raw_parts_mut(fds, nfds) };
    poll_core(fds, timeout)
}

/// Slice-based poll core shared by poll/ppoll/select/pselect: `fds` may be
/// user memory (validated by the caller) or a kernel Vec. Never blocks with
/// locks held; parks on Keyboard/PipeWait/Input like the old inline loop.
fn poll_core(fds: &mut [PollFd], timeout: i32) -> u64 {
    let _span = crate::prof::span(crate::prof::P::Poll);
    const POLLIN: i16 = 0x001;
    const POLLOUT: i16 = 0x004;
    const POLLERR: i16 = 0x008;
    const POLLHUP: i16 = 0x010;
    const POLLNVAL: i16 = 0x040;

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return ESRCH,
    };

    let deadline = if timeout > 0 {
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        now.saturating_add(timeout as u64)
    } else {
        u64::MAX
    };

    loop {
        // Softirq-on-probe (Ferrite inet poll discipline): harvest
        // RX / drive TCP before scanning, so readiness discovered by
        // this probe is never missed waiting for the next tick.
        crate::net::poll();
        let mut ready = 0usize;
        let mut watch_stdin = false;
        let mut watch_pipe = false;
        let mut watch_input = false;
        let mut watch_io_ring: Option<u64> = None;
        // ponytail: first input fd's (reader, dev) for the park below; last
        // wins if several event fds are polled (same as Linux: one waiter per
        // fd, we park once — levels stay correct, we re-poll on wakeup).
        let mut watch_input_reader: Option<(usize, usize)> = None;
        // ALL unready sockets watched (deduped by id): a single
        // Option overwrote earlier watches, parking only on the LAST
        // socket — activity on any other watched socket never woke
        // the thread (Firefox PR_Poll stall, audit-ffstall Rank 1).
        let mut socket_watches: alloc::vec::Vec<(u64, crate::arch::x86_64::syscalls::net::PollSockKind)> = alloc::vec::Vec::new();
        let mut push_watch = |watches: &mut alloc::vec::Vec<(u64, crate::arch::x86_64::syscalls::net::PollSockKind)>, w: (u64, crate::arch::x86_64::syscalls::net::PollSockKind)| {
            if !watches.iter().any(|(id, _)| *id == w.0) {
                watches.push(w);
            }
        };
        for entry in fds.iter_mut() {
            let mut revents = 0i16;
            let efd = entry.fd;
            if efd < 0 {
                entry.revents = 0;
                continue;
            }
            let efd = efd as usize;

            let pid = crate::tasks::thread_process(&thread).lock().pid;
            if let Some(poll_rev) = epoll::check_poll_fd(pid, entry.fd, entry.events) {
                revents = poll_rev;
                watch_pipe = true;
            } else {
                let vnode_opt = {
                    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                    p.fd_table.get(efd).cloned().flatten()
                };
                 match vnode_opt {
                    None => {
                        let fd0_slot_empty =
                            efd == 0 && crate::tasks::thread_process(&thread).lock().fd_table.first().cloned().flatten().is_none();
                        if fd0_slot_empty {
                            if entry.events & POLLIN != 0 {
                                watch_stdin = true;
                                if !STDIN_BUFFER.lock().is_empty() {
                                    revents |= POLLIN;
                                }
                            }
                        } else if efd == 1 || efd == 2 {
                            if entry.events & POLLOUT != 0 {
                                revents |= POLLOUT;
                            }
                        } else {
                            revents |= POLLNVAL;
                        }
                    }
                    Some(v) => {
                        let vn = v.lock();
                        match &vn.vnode {
                            VNode::Pipe { shared, end, .. } => {
                                watch_pipe = true;
                                let pb = shared.lock();
                                if *end == crate::fs::vfs::PipeEnd::Read {
                                    if entry.events & POLLIN != 0
                                        && (!pb.buffer.is_empty()
                                            || Arc::strong_count(&pb.write_token) == 1)
                                    {
                                        revents |= POLLIN;
                                    }
                                } else if entry.events & POLLOUT != 0
                                    && Arc::strong_count(&pb.read_token) > 1
                                    && pb.buffer.len() < pb.capacity
                                {
                                    revents |= POLLOUT;
                                }
                            }
                            VNode::UnixSocket(sock) => {
                                let rev = crate::arch::x86_64::syscalls::net::sock_readiness(sock);
                                // Connected streams park on their own queue
                                // (targeted wakes from the peer's send);
                                // listeners keep the broad queue (v1).
                                let unix_end = {
                                    let g = sock.lock();
                                    match &g.kind {
                                        crate::arch::x86_64::syscalls::net::SockKind::Connected(st, e) => {
                                            Some((st.clone(), *e))
                                        }
                                        _ => None,
                                    }
                                };
                                if entry.events & POLLIN != 0 {
                                    if rev & EPOLLIN != 0 {
                                        revents |= POLLIN;
                                    } else if let Some((stream, end)) = &unix_end {
                                        push_watch(&mut socket_watches, (
                                            crate::arch::x86_64::syscalls::net::unix_wake_id(stream, *end),
                                            crate::arch::x86_64::syscalls::net::PollSockKind::Unix(Arc::downgrade(sock)),
                                        ));
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if rev & EPOLLOUT != 0 {
                                        revents |= POLLOUT;
                                    } else if let Some((stream, end)) = &unix_end {
                                        push_watch(&mut socket_watches, (
                                            crate::arch::x86_64::syscalls::net::unix_wake_id(stream, *end),
                                            crate::arch::x86_64::syscalls::net::PollSockKind::Unix(Arc::downgrade(sock)),
                                        ));
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                                // HUP/ERR are always reported (not gated on
                                // entry.events), as in Linux poll.
                                if rev & EPOLLHUP != 0 {
                                    revents |= POLLHUP;
                                }
                                if rev & EPOLLERR != 0 {
                                    revents |= POLLERR;
                                }
                            }
                            VNode::InetSocket(inet) => {
                                let rev = crate::arch::x86_64::syscalls::net::inet_readiness(inet);
                                if entry.events & POLLIN != 0 {
                                    if rev & EPOLLIN != 0 {
                                        revents |= POLLIN;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(inet) as u64, crate::arch::x86_64::syscalls::net::PollSockKind::Inet(Arc::downgrade(inet))));
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if rev & EPOLLOUT != 0 {
                                        revents |= POLLOUT;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(inet) as u64, crate::arch::x86_64::syscalls::net::PollSockKind::Inet(Arc::downgrade(inet))));
                                    }
                                }
                                // HUP/ERR always reported (Linux poll
                                // parity; Unix arm above does the same).
                                // inet_readiness sets EPOLLHUP|EPOLLRDHUP
                                // on peer-close states.
                                if rev & EPOLLHUP != 0 {
                                    revents |= POLLHUP;
                                }
                                if rev & EPOLLERR != 0 {
                                    revents |= POLLERR;
                                }
                            }
                            VNode::UdpSocket(udp) => {
                                let (r, w) = crate::arch::x86_64::syscalls::net::udp_readiness(udp);
                                if entry.events & POLLIN != 0 {
                                    if r {
                                        revents |= POLLIN;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(udp) as u64, crate::arch::x86_64::syscalls::net::PollSockKind::Udp(Arc::downgrade(udp))));
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if w {
                                        revents |= POLLOUT;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(udp) as u64, crate::arch::x86_64::syscalls::net::PollSockKind::Udp(Arc::downgrade(udp))));
                                    }
                                }
                            }
                            VNode::EventFd(e) => {
                                if entry.events & POLLIN != 0 {
                                    if e.lock().counter > 0 {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    revents |= POLLOUT;
                                }
                            }
                            VNode::SeccompListener(l) => {
                                if entry.events & POLLIN != 0 {
                                    if l.has_pending() {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                            }
                            VNode::TimerFd(t) => {
                                let mut st = t.lock();
                                st.update_expirations(super::epoll::monotonic_now_ns());
                                if entry.events & POLLIN != 0 {
                                    if st.expirations > 0 {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                            }
                            VNode::DrmDevice { .. } => {
                                // Event channel: readable only when flip/vblank
                                // events are queued (compositor repaint heartbeat).
                                if entry.events & POLLIN != 0 {
                                    if crate::drivers::drm::events_pending() {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                            }
                            VNode::InputEventDevice { minor } | VNode::InputMiceDevice { minor } => {
                                // Readable only while this open's evdev stream
                                // is queued; otherwise park on the input queue.
                                if entry.events & POLLIN != 0 {
                                    let key = Arc::as_ptr(&v) as usize;
                                    if crate::drivers::keyboard::input_pending(key, *minor) {
                                        revents |= POLLIN;
                                    } else {
                                        watch_input = true;
                                        watch_input_reader = Some((key, *minor));
                                    }
                                }
                            }
                            VNode::PtyMaster(pty) => {
                                let (r, w) = crate::fs::pty::pty_master_readiness(pty);
                                if entry.events & POLLIN != 0 {
                                    if r {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if w {
                                        revents |= POLLOUT;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                            }
                            VNode::PtySlave(pty) => {
                                let (r, w) = crate::fs::pty::pty_slave_readiness(pty);
                                if entry.events & POLLIN != 0 {
                                    if r {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if w {
                                        revents |= POLLOUT;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                            }
                            VNode::IoUring { slot } => {
                                // Readable iff CQEs are pending; park on
                                // the ring's IoWait key (post_cqe wakes it).
                                // The catch-all below used to mark rings
                                // always-readable, breaking every
                                // poll-driven io_uring client. NOTE: `vn`
                                // (this OpenFile's lock) is held here — use
                                // the slot directly, never ring_from_fd.
                                if entry.events & POLLIN != 0 {
                                    match crate::arch::x86_64::syscalls::io_uring::ring_cq_pending_slot(*slot) {
                                        Some((pending, rid)) => {
                                            if pending > 0 {
                                                revents |= POLLIN;
                                            } else {
                                                watch_io_ring = Some(rid);
                                            }
                                        }
                                        None => revents |= POLLNVAL,
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    revents |= POLLOUT;
                                }
                            }
                            VNode::SndPcmDevice { sub } => {
                                // ALSA PCM readiness from the substream state
                                // machine; POLLERR passes through unrequested.
                                let ready = sub.poll();
                                revents |= ((ready & (entry.events as u32)) | (ready & 0x8)) as i16;
                            }
                            VNode::SyncFile { fence } => {
                                // sync_file: ready iff the fence signaled.
                                if fence.is_signaled() {
                                    if entry.events & POLLIN != 0 {
                                        revents |= POLLIN | 0x0040; // | POLLRDNORM
                                    }
                                    if entry.events & POLLOUT != 0 {
                                        revents |= POLLOUT;
                                    }
                                }
                            }
                            _ => {
                                if entry.events & POLLIN != 0 {
                                    revents |= POLLIN;
                                }
                                if entry.events & POLLOUT != 0 {
                                    revents |= POLLOUT;
                                }
                            }
                        }
                    }
                }
            }
            entry.revents = revents;
            if revents != 0 {
                ready += 1;
            }
        }

        if ready > 0 {
            return ready as u64;
        }
        if timeout == 0 {
            return 0;
        }
        if timeout > 0 {
            let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            if now >= deadline {
                return 0;
            }
        }

        // Check for pending signals before sleeping (EINTR)
        //
        // Mesa's wl_display_dispatch_queue() calls poll(&pfd, 1, -1) waiting
        // for wl_callback.done, and does NOT retry on EINTR — it immediately
        // returns VK_ERROR_DEVICE_LOST (-4). For infinite-timeout polls,
        // loop back and re-check fds instead of failing. For bounded polls,
        // return EINTR so userspace can retry.
        {
            let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
            // select()/poll() return EINTR for ANY pending signal regardless
            // of the signal mask (the mask only affects handler delivery).
            let ready_sigs = thread.lock().pending | p.pending;
            if ready_sigs != 0 {
                return (-4i64) as u64; // EINTR
            }
        }

        if let Some(rid) = watch_io_ring {
            if timeout > 0 {
                // IoWait has no deadline expiry (wake_expired_waiters
                // sweeps Sleep/EpollWait/Futex only), so a timed ring
                // poll parked on IoWait would sleep past its timeout
                // whenever no CQE arrives. Park in bounded Sleep
                // slices instead and re-check pending CQEs on wake;
                // post_cqe also wakes Sleep? No — the 5ms slice bounds
                // the latency added on top of the caller's timeout.
                let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
                let wake = (now + 5).min(deadline);
                block_current_thread(PendingBlock::Sleep { deadline: wake });
            } else {
                // Record baseline before parking (lost-wakeup closure in
                // the IoWait park branch compares IO_WAKE_SEQ).
                if let Some(mut t) = crate::tasks::current_thread() {
                    t.lock().pipe_seq_baseline = crate::tasks::IO_WAKE_SEQ.load(core::sync::atomic::Ordering::Relaxed);
                    crate::tasks::set_current_thread(Some(t));
                }
                block_current_thread(PendingBlock::IoWait { ring_id: rid });
            }
        } else if socket_watches.len() == 1 && !watch_pipe && !watch_stdin && !watch_input {
            // Single watched socket, nothing else: targeted wake.
            let (sid, kind) = socket_watches.into_iter().next().unwrap();
            crate::arch::x86_64::syscalls::net::socket_wq_for(sid, kind);
            block_current_thread(PendingBlock::SocketWait { id: sid, deadline });
        } else if !socket_watches.is_empty() || watch_pipe || watch_stdin {
            // 2+ watched sockets (or mixed waits): broad park. A
            // single-socket SocketWait would miss activity on every
            // other watched socket; EpollWait rides PIPE_WAKE_SEQ,
            // bumped by net::poll activity via wake_pipe_waiters.
            block_current_thread(PendingBlock::EpollWait { deadline });
        } else if watch_pipe || watch_stdin {
            block_current_thread(PendingBlock::EpollWait { deadline });
        } else if watch_input {
            if timeout > 0 {
                block_current_thread(PendingBlock::EpollWait { deadline });
            } else {
                let (reader, dev) = watch_input_reader.unwrap_or((0, 0));
                block_current_thread(PendingBlock::Input { reader, dev });
            }
        } else if timeout > 0 {
            // No active fds to watch, but timeout > 0 requested (e.g. poll-as-sleep)
            block_current_thread(PendingBlock::Sleep { deadline });
        } else {
            return 0;
        }
    }
}

/// 271 — ponytail: ppoll == poll with timespec timeout; sigmask ignored
/// (no RT signal delivery to mask). Timeout semantics match sys_poll.
pub(crate) fn sys_ppoll(fds: *mut PollFd, nfds: usize, ts_ptr: u64, _sigmask: u64) -> u64 {
    let timeout: i32 = if ts_ptr == 0 {
        -1
    } else {
        if !validate_user_read_range(ts_ptr, 16) {
            return EFAULT;
        }
        let sec = unsafe { *(ts_ptr as *const i64) };
        let nsec = unsafe { *((ts_ptr + 8) as *const i64) };
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        sec.saturating_mul(1000)
            .saturating_add(nsec / 1_000_000)
            .min(i32::MAX as i64) as i32
    };
    sys_poll(fds, nfds, timeout)
}

/// 23: select(nfds, readfds, writefds, exceptfds, timeval*).
/// ponytail: thin fd_set translator over poll_core. exceptfds is validated
/// and zeroed but otherwise ignored (no OOB/priority data anywhere).
/// timeval is read-only (Linux writes back remaining time; we don't).
/// Empty fd set returns 0 at once instead of sleeping (nothing uses
/// select-as-sleep in-guest; revisit if a configure probe hangs on it).
pub(crate) fn sys_select(nfds: usize, readfds: u64, writefds: u64, exceptfds: u64, tv: u64) -> u64 {
    const FD_SETSIZE: usize = 1024;
    if nfds > FD_SETSIZE {
        return EINVAL;
    }
    let timeout: i32 = if tv == 0 {
        -1
    } else {
        if !validate_user_read_range(tv, 16) {
            return EFAULT;
        }
        let sec = unsafe { *(tv as *const i64) };
        let usec = unsafe { *((tv + 8) as *const i64) };
        if sec < 0 || usec < 0 || usec >= 1_000_000 {
            return EINVAL;
        }
        sec.saturating_mul(1000)
            .saturating_add(usec / 1000)
            .min(i32::MAX as i64) as i32
    };
    select_common(nfds, readfds, writefds, exceptfds, timeout)
}

/// 270: pselect6(nfds, readfds, writefds, exceptfds, timespec*, sigmask*).
/// ponytail: same as select with timespec timeout; sigmask ignored (no RT
/// signal delivery to mask — signals here are either pending or not).
pub(crate) fn sys_pselect6(
    nfds: usize,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    ts: u64,
    _sigmask: u64,
) -> u64 {
    const FD_SETSIZE: usize = 1024;
    if nfds > FD_SETSIZE {
        return EINVAL;
    }
    let timeout: i32 = if ts == 0 {
        -1
    } else {
        if !validate_user_read_range(ts, 16) {
            return EFAULT;
        }
        let sec = unsafe { *(ts as *const i64) };
        let nsec = unsafe { *((ts + 8) as *const i64) };
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        sec.saturating_mul(1000)
            .saturating_add(nsec / 1_000_000)
            .min(i32::MAX as i64) as i32
    };
    select_common(nfds, readfds, writefds, exceptfds, timeout)
}

fn select_common(nfds: usize, readfds: u64, writefds: u64, exceptfds: u64, timeout: i32) -> u64 {
    const POLLIN: i16 = 0x001;
    const POLLOUT: i16 = 0x004;
    const POLLERR: i16 = 0x008;
    const POLLHUP: i16 = 0x010;
    const POLLNVAL: i16 = 0x040;

    let set_bytes = (nfds + 7) / 8;
    let mut rbits = [0u8; 128];
    let mut wbits = [0u8; 128];
    if readfds != 0 {
        if !validate_user_read_range(readfds, set_bytes) {
            return EFAULT;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                readfds as *const u8,
                rbits.as_mut_ptr(),
                set_bytes,
            );
        }
        if !validate_user_write_range(readfds, set_bytes) {
            return EFAULT;
        }
    }
    if writefds != 0 {
        if !validate_user_read_range(writefds, set_bytes) {
            return EFAULT;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                writefds as *const u8,
                wbits.as_mut_ptr(),
                set_bytes,
            );
        }
        if !validate_user_write_range(writefds, set_bytes) {
            return EFAULT;
        }
    }
    // exceptfds: validated + zeroed on return, contents ignored.
    if exceptfds != 0 {
        if !validate_user_read_range(exceptfds, set_bytes)
            || !validate_user_write_range(exceptfds, set_bytes)
        {
            return EFAULT;
        }
    }

    let bit = |bits: &[u8; 128], fd: usize| -> bool {
        (bits[fd / 8] >> (fd % 8)) & 1 == 1
    };
    let mut pfds = alloc::vec::Vec::new();
    for fd in 0..nfds {
        let mut ev = 0i16;
        if readfds != 0 && bit(&rbits, fd) {
            ev |= POLLIN;
        }
        if writefds != 0 && bit(&wbits, fd) {
            ev |= POLLOUT;
        }
        if ev != 0 {
            pfds.push(PollFd {
                fd: fd as i32,
                events: ev,
                revents: 0,
            });
        }
    }

    let ret = poll_core(&mut pfds, timeout);
    // Note: poll_core's only error is ESRCH (no current thread), unreachable
    // mid-syscall, so `ret` is always the ready count here.

    for p in &pfds {
        let fd = p.fd as usize;
        let set = |bits: &mut [u8; 128]| {
            bits[fd / 8] |= 1 << (fd % 8);
        };
        let clr = |bits: &mut [u8; 128]| {
            bits[fd / 8] &= !(1 << (fd % 8));
        };
        if readfds != 0 {
            if p.revents & (POLLIN | POLLERR | POLLHUP | POLLNVAL) != 0 {
                set(&mut rbits);
            } else {
                clr(&mut rbits);
            }
        }
        if writefds != 0 {
            if p.revents & (POLLOUT | POLLERR | POLLHUP | POLLNVAL) != 0 {
                set(&mut wbits);
            } else {
                clr(&mut wbits);
            }
        }
    }
    if readfds != 0 {
        unsafe {
            core::ptr::copy_nonoverlapping(
                rbits.as_ptr(),
                readfds as *mut u8,
                set_bytes,
            );
        }
    }
    if writefds != 0 {
        unsafe {
            core::ptr::copy_nonoverlapping(
                wbits.as_ptr(),
                writefds as *mut u8,
                set_bytes,
            );
        }
    }
    if exceptfds != 0 {
        unsafe {
            core::ptr::write_bytes(exceptfds as *mut u8, 0, set_bytes);
        }
    }
    ret
}
