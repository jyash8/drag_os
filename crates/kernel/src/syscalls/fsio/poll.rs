use super::*;
use super::super::epoll::{EPOLLOUT, EPOLLIN, EPOLLHUP, EPOLLERR};

pub(crate) fn sys_poll(fds: *mut PollFd, nfds: usize, timeout: i32, mask_override: Option<u64>) -> u64 {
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
    poll_core(fds, timeout, mask_override)
}

/// Slice-based poll core shared by poll/ppoll/select/pselect: `fds` may be
/// user memory (validated by the caller) or a kernel Vec. Never blocks with
/// locks held; parks on Keyboard/PipeWait/Input like the old inline loop.
/// TEMP-DIAG (GOAL s3): short vnode kind tag for the FF poll trace.
/// Delete with the rest of the GOAL s3 traces.
fn vnode_tag(v: &VNode) -> &'static str {
    match v {
        VNode::Pipe { .. } => "pipe",
        VNode::UnixSocket(_) => "unix",
        VNode::InetSocket(_) => "inet",
        VNode::UdpSocket(_) => "udp",
        VNode::EventFd(_) => "eventfd",
        VNode::SignalFd(_) => "signalfd",
        VNode::TimerFd(_) => "timerfd",
        VNode::Inotify(_) => "inotify",
        VNode::Epoll(_) => "epoll",
        VNode::IoUring { .. } => "io_uring",
        VNode::TtyDevice { .. } => "tty",
        VNode::SerialDevice => "serial",
        VNode::FbDevice { .. } => "fb",
        VNode::InputEventDevice { .. } | VNode::InputMiceDevice { .. } => "input",
        VNode::PtyMaster(_) => "pty_m",
        VNode::PtySlave(_) => "pty_s",
        VNode::FsNode { .. } => "fsnode",
        VNode::DrmDevice { .. } => "drm",
        VNode::SyncFile { .. } => "syncfile",
        VNode::DmaBuf(_) => "dmabuf",
        VNode::NullDevice => "null",
        VNode::RandomDevice => "random",
        VNode::ZeroDevice => "zero",
        VNode::Directory { .. } => "dir",
        _ => "other",
    }
}

fn poll_core(fds: &mut [PollFd], timeout: i32, mask_override: Option<u64>) -> u64 {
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
    // TEMP-DIAG (GOAL s3): per-thread poll tracing for the FF poll spin.
    // Delete after fix.
    let trace_tid = thread.lock().id;
    let trace_pid = crate::tasks::thread_process(&thread).lock().pid;
    let trace = trace_pid == 6 || trace_pid == 5;

    let deadline = if timeout > 0 {
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        now.saturating_add(timeout as u64)
    } else {
        u64::MAX
    };

    loop {
        // Capture the wake sequence BEFORE this iteration's readiness scan:
        // the EpollWait park arm rechecks PIPE_WAKE_SEQ against this
        // baseline, so any wake landing between the scan and the park is
        // still observed. Capturing after the scan leaves that window open
        // (the poll6-park spin on tids 8/17).
        if let Some(t) = crate::tasks::current_thread() {
            let seq = crate::tasks::PIPE_WAKE_SEQ
                .load(core::sync::atomic::Ordering::Relaxed);
            t.lock().pipe_seq_baseline = seq;
        }
        // Softirq-on-probe (Ferrite inet poll discipline): harvest
        // RX / drive TCP before scanning, so readiness discovered by
        // this probe is never missed waiting for the next tick.
        crate::net::poll();
        let mut ready = 0usize;
        let mut watch_stdin = false;
        let mut watch_pipe = false;
        let mut watch_input = false;
        let mut watch_io_ring: Option<u64> = None;
        // Earliest timerfd expiry among the watched fds, in ticks: the
        // EpollWait park is deadline-swept by the tick, so this is what
        // makes an infinite-timeout poll on a timerfd wake on expiry
        // (a timerfd has no producer-side wake of its own).
        let mut timer_wake_deadline: u64 = u64::MAX;
        // ponytail: first input fd's (reader, dev) for the park below; last
        // wins if several event fds are polled (same as Linux: one waiter per
        // fd, we park once — levels stay correct, we re-poll on wakeup).
        let mut watch_input_reader: Option<(usize, usize)> = None;
        // ALL unready sockets watched (deduped by id): a single
        // Option overwrote earlier watches, parking only on the LAST
        // socket — activity on any other watched socket never woke
        // the thread (Firefox PR_Poll stall, audit-ffstall Rank 1).
        let mut socket_watches: alloc::vec::Vec<(u64, crate::syscalls::net::PollSockKind, u32)> = alloc::vec::Vec::new();
        let push_watch = |watches: &mut alloc::vec::Vec<(u64, crate::syscalls::net::PollSockKind, u32)>, w: (u64, crate::syscalls::net::PollSockKind, u32)| {
            if let Some(existing) = watches.iter_mut().find(|(id, _, _)| *id == w.0) {
                existing.2 |= w.2;
            } else {
                watches.push(w);
            }
        };
        // TEMP-DIAG (GOAL s3): (fd, events, revents) of the first 4 entries,
        // printed with the park variant. Delete after fix.
        let mut trace_pairs = [(0i32, 0i16, 0i16); 8];
        let mut trace_kinds: [&'static str; 8] = ["none"; 8];
        let mut trace_npairs = 0usize;
        for entry in fds.iter_mut() {
            let mut revents = 0i16;
            // TEMP-DIAG (GOAL s3): vnode kind of this entry for the trace.
            let mut trace_tag: &'static str = "none";
            let efd = entry.fd;
            if efd < 0 {
                entry.revents = 0;
                continue;
            }
            let efd = efd as usize;

            let pid = trace_pid;
            // Set when this entry is an epoll fd: its readiness is probed
            // only after the OpenFile guard below drops (see the probe
            // after this if/else).
            let mut probe_epoll = false;
            if let Some(poll_rev) = epoll::check_poll_fd(pid, entry.fd, entry.events) {
                revents = poll_rev;
                trace_tag = "special-fd";
                watch_pipe = true;
                // A timerfd has no producer-side wake: bound the EpollWait
                // park by its expiry so the tick sweep can wake us.
                if revents == 0 {
                    if let Some(d) = epoll::timerfd_deadline_ticks(entry.fd) {
                        timer_wake_deadline = timer_wake_deadline.min(d);
                    }
                }
            } else {
                let vnode_opt = {
                    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
                    p.files.lock().fd_table.get(efd).cloned().flatten()
                };
                 match vnode_opt {
                    None => {
                        let fd0_slot_empty =
                            efd == 0 && crate::tasks::thread_process(&thread).lock().files.lock().fd_table.first().cloned().flatten().is_none();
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
                        trace_tag = vnode_tag(&vn.vnode);
                        match &vn.vnode {
                            VNode::Pipe { shared, end, .. } => {
                                watch_pipe = true;
                                let pb = shared.lock();
                                if *end == crate::fs::vfs::PipeEnd::Read {
                                    if entry.events & POLLIN != 0
                                        && !pb.buffer.is_empty()
                                    {
                                        revents |= POLLIN;
                                    }
                                    // Linux pipe_poll: no live writer => HUP
                                    // (unconditional, independent of the
                                    // requested events). Same rule as the
                                    // epoll arm below in this kernel; the
                                    // missing bit left EOF pipes permanently
                                    // "readable" with no HUP for the app to
                                    // act on (tight poll loop).
                                    if Arc::strong_count(&pb.write_token) == 1 {
                                        revents |= POLLHUP | POLLIN;
                                    }
                                } else {
                                    // Linux: no live reader => ERR (a write
                                    // would EPIPE). Without it a broken pipe's
                                    // write end stays POLLOUT-ready forever.
                                    if Arc::strong_count(&pb.read_token) == 1 {
                                        revents |= POLLERR | POLLHUP;
                                    }
                                    if entry.events & POLLOUT != 0
                                        && pb.buffer.len() < pb.capacity
                                    {
                                        revents |= POLLOUT;
                                    }
                                }
                            }
                            VNode::UnixSocket(sock) => {
                                let rev = crate::syscalls::net::sock_readiness(sock);
                                // Connected streams park on their own queue
                                // (targeted wakes from the peer's send);
                                // listeners keep the broad queue (v1).
                                let unix_end = {
                                    let g = sock.lock();
                                    match &g.kind {
                                        crate::syscalls::net::SockKind::Connected(st, e) => {
                                            trace_tag = "unix-conn";
                                            Some((st.clone(), *e))
                                        }
                                        crate::syscalls::net::SockKind::Listening { .. } => {
                                            trace_tag = "unix-listen";
                                            None
                                        }
                                        _ => {
                                            trace_tag = "unix-other";
                                            None
                                        }
                                    }
                                };
                                if entry.events & POLLIN != 0 {
                                    if rev & EPOLLIN != 0 {
                                        revents |= POLLIN;
                                    } else if let Some((stream, end)) = &unix_end {
                                        trace_tag = "unix-conn";
                                        push_watch(&mut socket_watches, (
                                            crate::syscalls::net::unix_wake_id(stream, *end),
                                            crate::syscalls::net::PollSockKind::Unix(Arc::downgrade(sock)),
                                            EPOLLIN | EPOLLERR | EPOLLHUP,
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
                                            crate::syscalls::net::unix_wake_id(stream, *end),
                                            crate::syscalls::net::PollSockKind::Unix(Arc::downgrade(sock)),
                                            EPOLLOUT | EPOLLERR | EPOLLHUP,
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
                                let rev = crate::syscalls::net::inet_readiness(inet);
                                if entry.events & POLLIN != 0 {
                                    if rev & EPOLLIN != 0 {
                                        revents |= POLLIN;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(inet) as u64, crate::syscalls::net::PollSockKind::Inet(Arc::downgrade(inet)), EPOLLIN | EPOLLERR | EPOLLHUP));
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if rev & EPOLLOUT != 0 {
                                        revents |= POLLOUT;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(inet) as u64, crate::syscalls::net::PollSockKind::Inet(Arc::downgrade(inet)), EPOLLOUT | EPOLLERR | EPOLLHUP));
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
                                let (r, w) = crate::syscalls::net::udp_readiness(udp);
                                if entry.events & POLLIN != 0 {
                                    if r {
                                        revents |= POLLIN;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(udp) as u64, crate::syscalls::net::PollSockKind::Udp(Arc::downgrade(udp)), EPOLLIN | EPOLLERR | EPOLLHUP));
                                    }
                                }
                                if entry.events & POLLOUT != 0 {
                                    if w {
                                        revents |= POLLOUT;
                                    } else {
                                        push_watch(&mut socket_watches, (alloc::sync::Arc::as_ptr(udp) as u64, crate::syscalls::net::PollSockKind::Udp(Arc::downgrade(udp)), EPOLLOUT | EPOLLERR | EPOLLHUP));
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
                            VNode::SignalFd(s) => {
                                if entry.events & POLLIN != 0 {
                                    if !s.lock().queue.is_empty() {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                    }
                                }
                            }
                            VNode::FsNode { node, .. } => {
                                // V4L2 /dev/video*: POLLIN iff a frame is
                                // queued; no dedicated wait queue, so a
                                // pending read parks in the broad wake.
                                // (No `continue` here: revents must reach
                                // entry.revents and the ready count below.)
                                if let Some(video) = node
                                    .as_any()
                                    .downcast_ref::<crate::drivers::media::videodev::VideoNode>()
                                {
                                    if entry.events & POLLIN != 0 {
                                        if crate::drivers::media::videodev::video_poll(video.file()) & 0x1 != 0 {
                                            revents |= POLLIN;
                                        } else {
                                            watch_pipe = true;
                                        }
                                    }
                                } else {
                                // pidfd: POLLIN iff target exited;
                                // other FsNodes keep the `_` default.
                                match node.as_any().downcast_ref::<crate::fs::pidfd::PidFdNode>() {
                                    Some(pfd) => {
                                        if entry.events & POLLIN != 0 {
                                            if super::epoll::pidfd_exited(pfd.0) {
                                                revents |= POLLIN;
                                            } else {
                                                watch_pipe = true;
                                            }
                                        }
                                    }
                                    None => {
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
                            VNode::TimerFd(t) => {
                                let mut st = t.lock();
                                st.update_expirations(super::epoll::monotonic_now_ns());
                                if entry.events & POLLIN != 0 {
                                    if st.expirations > 0 {
                                        revents |= POLLIN;
                                    } else {
                                        watch_pipe = true;
                                        if st.deadline_ns != 0 {
                                            timer_wake_deadline = timer_wake_deadline
                                                .min(st.deadline_ns / 1_000_000);
                                        }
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
                                    match crate::syscalls::io_uring::ring_cq_pending_slot(*slot) {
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
                            VNode::Epoll(_) => {
                                // Nested epoll: readiness is probed after
                                // this OpenFile guard drops. check_fd_readiness
                                // takes the process lock and try_locks
                                // OpenFiles (epoll.rs), so calling it here
                                // would re-enter this same OpenFile on this
                                // CPU (same-CPU reentry) or invert the order.
                                probe_epoll = true;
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
            if probe_epoll {
                // Nested epoll readiness, propagated level-triggered like
                // Linux. No OpenFile guard is held here: check_fd_readiness
                // takes the process lock and locks/try_locks the fd table's
                // OpenFiles itself (epoll.rs check_fd_readiness_depth).
                let nested = epoll::check_fd_readiness(pid, entry.fd);
                // EPOLL and POLL numbers coincide for IN/OUT/ERR/HUP/RDHUP,
                // so the readiness mask needs no translation. ERR/HUP are
                // always reported, as in Linux poll.
                let requested = (entry.events as u16) as u32;
                revents |= (nested & (requested | EPOLLERR | EPOLLHUP)) as i16;
                if revents == 0 {
                    // Nested readiness is not covered by FD_ACTIVITY_GEN
                    // (epoll.rs is_nested_epoll_fd): park on the broad
                    // queue so member activity rescans, mirroring
                    // epoll_wait's sticky has_nested_epoll.
                    watch_pipe = true;
                }
            }
            entry.revents = revents;
            // TEMP-DIAG (GOAL s3): name the always-ready fd behind the tid20
            // tight poll spin (nfds=2 timeout=-1 -> 1). Per-thread cap; only
            // ready entries printed. Delete after fix.
            if trace && revents != 0 {
                static NP: [core::sync::atomic::AtomicU32; 8] =
                    [const { core::sync::atomic::AtomicU32::new(0) }; 8];
                if NP[(trace_tid as usize) & 7]
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
                    < 32
                {
                    crate::dprintln!(
                        "[poll6] tid={} fd={} ev={:#x} rev={:#x} kind={}",
                        trace_tid, entry.fd, entry.events, revents, trace_tag
                    );
                }
            }
            if revents != 0 {
                ready += 1;
            }
            if (trace || trace_pid == 4) && trace_npairs < 8 {
                trace_pairs[trace_npairs] = (entry.fd, entry.events, revents);
                trace_kinds[trace_npairs] = trace_tag;
                trace_npairs += 1;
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

        // Check for pending signals before sleeping (EINTR).
        // Linux: poll/ppoll return EINTR only for signals that would
        // be delivered now -- pending AND NOT blocked by the effective
        // mask (thread sigmask, or ppoll's temporary sigmask). A
        // pending-but-blocked signal must NOT interrupt (it stays
        // pending); EINTR-ing on it spins ppoll forever (FF socket
        // thread: 250+ instant EINTR returns, v171 trace).
        {
            let (proc_tmp, t_pending, t_sigmask) = {
                let g = thread.lock();
                (g.process.clone(), g.pending, g.sigmask)
            };
            let p_pending = proc_tmp.lock().pending;
            let eff_mask = mask_override.unwrap_or(t_sigmask);
            // SIGKILL/SIGSTOP are never blockable: a pending KILL/STOP must
            // interrupt even if the effective mask somehow carries its bit.
            let ready_sigs =
                (t_pending | p_pending) & (!eff_mask | crate::tasks::SIG_KILLSTOP_MASK);
            if ready_sigs != 0 {
                return (-4i64) as u64; // EINTR
            }
        }

        // TEMP-DIAG (GOAL s3): which park variant a spinning poll takes.
        // Delete after fix.
        #[cfg(feature = "trace_syscalls")]
        if trace {
            static NPP: [core::sync::atomic::AtomicU32; 8] =
                [const { core::sync::atomic::AtomicU32::new(0) }; 8];
            if NPP[(trace_tid as usize) & 7]
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
                < 32
            {
                crate::dprintln!(
                    "[poll6-park] tid={} io_ring={} socks={} pipe={} stdin={} input={} timeout={} fds={:?} kinds={:?}",
                    trace_tid, watch_io_ring.is_some(), socket_watches.len(), watch_pipe,
                    watch_stdin, watch_input, timeout, &trace_pairs[..trace_npairs],
                    &trace_kinds[..trace_npairs]
                );
            }
        }

        if trace_pid == 4 {
            static NP4: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if NP4.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40 {
                crate::dprintln!(
                    "[poll4-park] tid={} socks={} pipe={} timeout={} fds={:?} kinds={:?}",
                    trace_tid, socket_watches.len(), watch_pipe, timeout,
                    &trace_pairs[..trace_npairs], &trace_kinds[..trace_npairs]
                );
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
                if let Some(t) = crate::tasks::current_thread() {
                    t.lock().pipe_seq_baseline = crate::tasks::IO_WAKE_SEQ.load(core::sync::atomic::Ordering::Relaxed);
                    crate::tasks::set_current_thread(Some(t));
                }
                block_current_thread(PendingBlock::IoWait { ring_id: rid });
            }
        } else if socket_watches.len() == 1 && !watch_pipe && !watch_stdin && !watch_input {
            // Single watched socket, nothing else: targeted wake.
            let (sid, kind, events) = socket_watches.into_iter().next().unwrap();
            crate::syscalls::net::socket_wq_for(sid, kind);
            block_current_thread(PendingBlock::SocketWait { id: sid, deadline, events });
        } else if !socket_watches.is_empty() || watch_pipe || watch_stdin {
            // 2+ watched sockets (or mixed waits): broad park. A
            // single-socket SocketWait would miss activity on every
            // other watched socket; EpollWait rides PIPE_WAKE_SEQ,
            // bumped by net::poll activity via wake_pipe_waiters.
            block_current_thread(PendingBlock::EpollWait { deadline: deadline.min(timer_wake_deadline) });
        } else if watch_pipe || watch_stdin {
            block_current_thread(PendingBlock::EpollWait { deadline: deadline.min(timer_wake_deadline) });
        } else if watch_input {
            if timeout > 0 {
                block_current_thread(PendingBlock::EpollWait { deadline: deadline.min(timer_wake_deadline) });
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

/// Linux `set_user_sigmask()`/`restore_sigmask()` pair (fs/select.c): swap the
/// caller's temporary mask in for the duration of a wait, then restore the
/// original on every return path. SIGKILL/SIGSTOP are silently dropped from
/// the temporary mask (they can never be blocked); a fatal signal released by
/// the restore is delivered synchronously (same rule as `rt_sigprocmask` /
/// `rt_sigsuspend`).
fn with_user_sigmask<F: FnOnce() -> u64>(temp: u64, f: F) -> u64 {
    let temp = temp & !crate::tasks::SIG_KILLSTOP_MASK;
    let saved = match crate::tasks::current_thread() {
        Some(t) => {
            let mut g = t.lock();
            let saved = g.sigmask;
            g.sigmask = temp;
            saved
        }
        None => return ESRCH,
    };
    let ret = f();
    if let Some(t) = crate::tasks::current_thread() {
        t.lock().sigmask = saved;
    }
    crate::tasks::check_any_fatal();
    ret
}

/// 271 — ppoll == poll with timespec timeout plus a temporary
/// sigmask (mask_override) honored by poll_core's EINTR check.
/// Timeout semantics match sys_poll.
pub(crate) fn sys_ppoll(fds: *mut PollFd, nfds: usize, ts_ptr: u64, sigmask: u64) -> u64 {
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
    let mask_override = if sigmask == 0 {
        None
    } else {
        if !validate_user_read_range(sigmask, 8) {
            return EFAULT;
        }
        // SAFETY: kernel sigset (8 bytes) validated readable above.
        Some(unsafe { *(sigmask as *const u64) })
    };
    match mask_override {
        // NULL sigmask: wait under the caller's own mask.
        None => sys_poll(fds, nfds, timeout, None),
        // Linux ppoll(): the temporary mask is the thread's mask for the
        // whole wait (delivery and the EINTR test both see it), then it is
        // restored on every return path.
        Some(m) => with_user_sigmask(m, || sys_poll(fds, nfds, timeout, Some(m))),
    }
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
    select_common(nfds, readfds, writefds, exceptfds, timeout, None)
}

/// 270: pselect6(nfds, readfds, writefds, exceptfds, timespec*, sigmask*).
/// The sigmask is plumbed as poll_core's mask_override exactly like
/// ppoll: EINTR is returned only for pending signals outside the
/// temporary mask (a NULL mask pointer means the caller's own mask).
pub(crate) fn sys_pselect6(
    nfds: usize,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    ts: u64,
    sigmask: u64,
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
    let mask_override = if sigmask == 0 {
        None
    } else {
        if !validate_user_read_range(sigmask, 8) {
            return EFAULT;
        }
        // SAFETY: kernel sigset (8 bytes) validated readable above.
        Some(unsafe { core::ptr::read_unaligned(sigmask as *const u64) })
    };
    select_common(nfds, readfds, writefds, exceptfds, timeout, mask_override)
}

fn select_common(nfds: usize, readfds: u64, writefds: u64, exceptfds: u64, timeout: i32, mask_override: Option<u64>) -> u64 {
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

    let ret = poll_core(&mut pfds, timeout, mask_override);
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
