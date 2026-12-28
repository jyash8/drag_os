use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use crate::sync::spinlock::SpinLock;
use crate::syscalls::{validate_user_read_range, validate_user_write_range};
use crate::syscalls::{EAGAIN, EBADF, EFAULT, EINVAL, ESRCH};
use crate::fs::vfs::{OpenFile, VNode};
use crate::tasks::PendingBlock;
use crate::tasks::wake_pipe_waiters;
pub use crate::fs::vfs::EpollEvent;
use crate::fs::vfs::{EpollInstance, EventFdState, TimerFdState, InotifyState, SignalFdState};

pub const EFD_SEMAPHORE: i32 = 1;
pub const EFD_CLOEXEC: i32 = 0x80000;
pub const EFD_NONBLOCK: i32 = 0x800;

pub const TFD_TIMER_ABSTIME: i32 = 1;
/// `TFD_TIMER_CANCEL_ON_SET` (`<linux/timerfd.h>` `(1 << 1)`): with ABSTIME on
/// a CLOCK_REALTIME timer, Linux cancels the timer on a discontinuous clock
/// change and makes read(2) return ECANCELED. Accepted here; delivery is not
/// implemented (see the arm comment in `sys_timerfd_settime`).
pub const TFD_TIMER_CANCEL_ON_SET: i32 = 2;
pub const TFD_CLOEXEC: i32 = 0x80000;
pub const TFD_NONBLOCK: i32 = 0x800;

/// Clock ids `timerfd_create` accepts: the hrtimer-backed clocks Linux allows
/// (the `*_ALARM` variants need CAP_WAKE_ALARM and are unsupported). Values
/// are the x86-64 uapi numbers `clock_gettime(2)` uses.
const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;
const CLOCK_BOOTTIME: i32 = 7;

pub const EPOLL_CTL_ADD: i32 = 1;
pub const EPOLL_CTL_DEL: i32 = 2;
pub const EPOLL_CTL_MOD: i32 = 3;

pub const EPOLLIN: u32 = 0x001;
pub const EPOLLOUT: u32 = 0x004;
pub const EPOLLERR: u32 = 0x008;
pub const EPOLLHUP: u32 = 0x010;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLLNVAL: u32 = 0x020;
pub const EPOLLET: u32 = 0x8000_0000;
// EPOLLEXCLUSIVE/EPOLLWAKEUP are accepted and stored in the interest
// mask but not acted on: exclusive one-waiter wakeup needs cross-
// instance wake suppression in the scheduler, and WAKEUP only pins
// suspend (no suspend states here). Both are wakeup hints, not
// readiness semantics, so ignoring them cannot lose events.
pub const EPOLLEXCLUSIVE: u32 = 0x1000_0000;
pub const EPOLLWAKEUP: u32 = 0x2000_0000;
pub const EPOLLONESHOT: u32 = 0x4000_0000;

#[derive(Debug, Clone, Copy, Default)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Itimerspec {
    pub it_interval: Timespec,
    pub it_value: Timespec,
}

fn current_pid_and_thread() -> Option<(u64, crate::tasks::ThreadHandle)> {
    let t = crate::tasks::current_thread()?;
    let pid = { let proc = t.lock().process.clone(); proc.lock().pid };
    Some((pid, t))
}

pub fn on_close(_fd: usize) {}

// ---------------------------------------------------------------------------
// Inotify (proper implementation, not stubs)
// ---------------------------------------------------------------------------

fn get_inotify_state(fd: i32) -> Option<Arc<SpinLock<InotifyState>>> {
    if fd < 0 { return None; }
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let vnode_arc = p.files.lock().fd_table.get(fd as usize).cloned().flatten()?;
    drop(p);
    let open_file = vnode_arc.lock();
    match &open_file.vnode {
        VNode::Inotify(st) => Some(st.clone()),
        _ => None,
    }
}

pub fn sys_inotify_init1(flags: i32) -> u64 {
    const IN_CLOEXEC: i32 = 0x80000;
    const IN_NONBLOCK: i32 = 0x800;
    // Linux rejects unknown flags instead of masking them off.
    if flags & !(IN_CLOEXEC | IN_NONBLOCK) != 0 {
        return EINVAL;
    }
    if current_pid_and_thread().is_none() {
        return ESRCH;
    }
    let cloexec = (flags & IN_CLOEXEC) != 0;
    let nonblock = (flags & IN_NONBLOCK) != 0;

    let state = Arc::new(SpinLock::new(InotifyState {
        watches: alloc::collections::BTreeMap::new(),
        key_to_wd: alloc::collections::BTreeMap::new(),
        next_wd: 1,
        queue: alloc::collections::VecDeque::new(),
        queued_bytes: 0,
        in_gen: 0,
        nonblock,
    }));

    // OpenFile.flags must carry O_NONBLOCK too: read_file derives
    // nonblocking semantics from it (state.nonblock alone only covers
    // the VNode::read fallback).
    let mut fd_flags = 0u64;
    if cloexec { fd_flags |= 0x80000; }
    if nonblock { fd_flags |= 0x800; }
    match alloc_fd_for_vnode(VNode::Inotify(state), fd_flags) {
        Ok((_pid, fd)) => fd as u64,
        Err(e) => e,
    }
}

pub fn sys_inotify_add_watch(fd: i32, path_ptr: u64, mask: u32) -> u64 {
    if fd < 0 { return EBADF as u64; }
    if crate::tasks::current_thread().is_none() {
        return ESRCH as u64;
    }
    let state = match get_inotify_state(fd) {
        Some(s) => s,
        None => return EBADF as u64,
    };
    // All locks dropped before touching userspace memory or resolving
    // the path (the core takes REGISTRY/state locks itself).
    let path = match crate::memory::space::read_user_cstring(path_ptr) {
        Some(p) => p,
        None => return EFAULT as u64,
    };
    match crate::fs::vfs::inotify::add_watch(&state, &path, mask) {
        Ok(wd) => wd as u64,
        Err(e) => e,
    }
}

pub fn sys_inotify_rm_watch(fd: i32, wd: i32) -> u64 {
    if fd < 0 { return EBADF as u64; }
    if crate::tasks::current_thread().is_none() {
        return ESRCH as u64;
    }
    let state = match get_inotify_state(fd) {
        Some(s) => s,
        None => return EBADF as u64,
    };
    match crate::fs::vfs::inotify::rm_watch(&state, wd) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub fn alloc_fd_for_vnode(vnode: VNode, flags: u64) -> Result<(u64, usize), u64> {
    let (pid, thread) = current_pid_and_thread().ok_or(ESRCH)?;
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    let arc_vnode = Arc::new(SpinLock::new(OpenFile {
        vnode,
        flags,
        path: alloc::string::String::new(),
    }));

    // O_CLOEXEC (0x80000). `dup2`/`fcntl(F_DUPFD)` can leave a stale flag
    // on a reused slot, so every allocation writes the flag, not just pushes.
    let cloexec = (flags & 0x80000) != 0;

    {
        let mut files = p.files.lock();
        for i in 0..files.fd_table.len() {
            if files.fd_table[i].is_none() {
                files.fd_table[i] = Some(arc_vnode.clone());
                files.fd_cloexec[i] = cloexec;
                return Ok((pid, i));
            }
        }
    }
    p.files.lock().fd_table.push(Some(arc_vnode));
    p.files.lock().fd_cloexec.push(cloexec);
    let fd = p.files.lock().fd_table.len() - 1;
    Ok((pid, fd))
}

pub fn monotonic_now_ns() -> u64 {
    let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed);
    crate::time::monotonic_nanos(ticks) as u64
}

/// Current time on `clockid`'s scale in nanoseconds: epoch-relative for
/// CLOCK_REALTIME, boot-relative otherwise (CLOCK_MONOTONIC and CLOCK_BOOTTIME
/// share the tick clock -- there is no suspend here). Mirrors `clock_now_ns`
/// in `syscalls/time.rs` (private there) and `clock_gettime(2)`'s mapping.
fn clock_now_ns(clockid: i32) -> u64 {
    match clockid {
        CLOCK_REALTIME => crate::time::realtime_nanos().max(0) as u64,
        _ => monotonic_now_ns(),
    }
}

fn get_epoll_instance(epfd: i32) -> Option<Arc<SpinLock<EpollInstance>>> {
    if epfd < 0 { return None; }
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let vnode_arc = p.files.lock().fd_table.get(epfd as usize).cloned().flatten()?;
    let open_file = vnode_arc.lock();
    match &open_file.vnode {
        VNode::Epoll(ep) => Some(ep.clone()),
        _ => None,
    }
}

/// The `OpenFile` behind `fd`, or None when it is not open.
///
/// `epoll_ctl` needs the descriptor itself (not a vnode kind) to apply the
/// O_PATH handle contract before the fd number reaches the interest map.
/// The process lock is released before the caller locks the OpenFile.
fn get_open_file(fd: i32) -> Option<Arc<SpinLock<OpenFile>>> {
    if fd < 0 { return None; }
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone();
    let p = proc_tmp.lock();
    p.files.lock().fd_table.get(fd as usize).cloned().flatten()
}

/// Absolute timerfd expiry in ticks (0 when disarmed), for poll's park
/// deadline: a poller watching only a timerfd must wake at its expiry,
/// since a timerfd has no producer-side wake.
pub fn timerfd_deadline_ticks(fd: i32) -> Option<u64> {
    let t = get_timerfd_state(fd)?;
    let mut st = t.lock();
    st.update_expirations(monotonic_now_ns());
    if st.deadline_ns == 0 {
        None
    } else {
        Some(st.deadline_ns / 1_000_000)
    }
}

fn get_timerfd_state(fd: i32) -> Option<Arc<SpinLock<TimerFdState>>> {
    if fd < 0 { return None; }
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let vnode_arc = p.files.lock().fd_table.get(fd as usize).cloned().flatten()?;
    let open_file = vnode_arc.try_lock()?;
    match &open_file.vnode {
        VNode::TimerFd(t) => Some(t.clone()),
        _ => None,
    }
}

/// Create-time clockid per timerfd, keyed by the `TimerFdState` Arc address
/// (the vnode identity shared by dup and fork). `TimerFdState` lives in
/// `fs/vfs.rs` and carries no clockid field; this unit owns only epoll.rs, so
/// the clock rides beside the state instead of inside it.
///
/// Leaf lock: every user copies the value out and drops the guard before
/// taking any other lock (the timer state lock included), so it adds no
/// lock-order edge. Entries hold a `Weak`, but a `Weak` itself keeps the
/// `ArcInner` allocation alive, so a dead entry can pin its address forever.
/// `remember_timerfd_clock` therefore sweeps dead entries before every
/// insert (and a stale entry is also pruned on its own key's lookup): the map
/// stays bounded by the number of live timerfds plus the one being created.
static TIMERFD_CLOCKS: SpinLock<alloc::collections::BTreeMap<usize, (Weak<SpinLock<TimerFdState>>, i32)>> =
    SpinLock::named("TIMERFD_CLOCKS", alloc::collections::BTreeMap::new());

fn timerfd_clock_key(t: &Arc<SpinLock<TimerFdState>>) -> usize {
    Arc::as_ptr(t) as usize
}

/// Record `t`'s create-time clock. Called from `sys_timerfd_create` only.
fn remember_timerfd_clock(t: &Arc<SpinLock<TimerFdState>>, clockid: i32) {
    let mut map = TIMERFD_CLOCKS.lock();
    // A `Weak` is still a reference: it keeps the `ArcInner` alive after the
    // last strong ref drops, so a dead entry would pin its own address and no
    // later create could ever reuse (and overwrite) that key. Sweep first;
    // the map then stays bounded by live timerfds + 1 however many timerfds
    // are created over a boot.
    map.retain(|_, (weak, _)| weak.strong_count() > 0);
    map.insert(timerfd_clock_key(t), (Arc::downgrade(t), clockid));
}

/// The clock `t` was created against. CLOCK_MONOTONIC when the registry has
/// no live entry -- unreachable for a timerfd created by this kernel, but a
/// safe default because every deadline is stored on the monotonic scale.
fn timerfd_clockid(t: &Arc<SpinLock<TimerFdState>>) -> i32 {
    let key = timerfd_clock_key(t);
    let mut map = TIMERFD_CLOCKS.lock();
    // Copy out of the entry before matching on it: the tuple is plain data,
    // so the map borrow ends and the stale-entry arm can remove.
    match map.get(&key).map(|(weak, clockid)| (weak.strong_count() > 0, *clockid)) {
        Some((true, clockid)) => clockid,
        Some((false, _)) => {
            map.remove(&key);
            CLOCK_MONOTONIC
        }
        None => CLOCK_MONOTONIC,
    }
}

/// True when `fd` is an epoll instance. Nested epoll fds are one of the
/// readiness sources NOT covered by FD_ACTIVITY_GEN: their readability
/// changes inside the inner instance (e.g. libinput queueing DEVICE_ADDED)
/// without any DragOS wake path bumping the global generation. The epoll
/// wait scan must therefore treat their presence like a timerfd --
/// always rescan -- or one empty scan parks the waiter forever and the
/// inner events are never dispatched (observed: libinput fd readable by
/// poll, compositor callback never called, no input at all).
fn is_nested_epoll_fd(fd: i32) -> bool {
    let Some(thread) = crate::tasks::current_thread() else { return false };
    let proc_tmp = thread.lock().process.clone();
    let p = proc_tmp.lock();
    let Some(of) = p.files.lock().fd_table.get(fd.max(0) as usize).cloned().flatten() else { return false };
    let Some(g) = of.try_lock() else { return false };
    matches!(g.vnode, VNode::Epoll(_))
}

fn get_eventfd_state(fd: i32) -> Option<Arc<SpinLock<EventFdState>>> {
    if fd < 0 { return None; }
    let thread = crate::tasks::current_thread()?;
    let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
    let vnode_arc = p.files.lock().fd_table.get(fd as usize).cloned().flatten()?;
    let open_file = vnode_arc.try_lock()?;
    match &open_file.vnode {
        VNode::EventFd(e) => Some(e.clone()),
        _ => None,
    }
}
/// Raise an eventfd owned by the current process from kernel context.
///
/// Equivalent to userspace `write(fd, &1u64, 8)`: bumps the counter so the
/// fd becomes readable and any epoll/timerfd waiter on it is woken. Used by
/// drivers that hand an eventfd to userspace as a completion signal (the
/// virtgpu out-fence) and then have to raise it themselves once the work is
/// actually done.
///
/// Returns false if `fd` is not an eventfd of the current process.
/// True when `fd` names an eventfd (used to validate SYNCOBJ_EVENTFD's fd).
pub fn is_eventfd(fd: i32) -> bool {
    get_eventfd_state(fd).is_some()
}

pub fn eventfd_signal_fd(fd: i32) -> bool {
    let Some(state) = get_eventfd_state(fd) else { return false };
    let mut st = state.lock();
    // A write of 1 to a non-semaphore eventfd adds to the counter; for a
    // semaphore eventfd it only wakes one waiter, so saturate at 1.
    if st.semaphore {
        st.counter = st.counter.max(1);
    } else {
        st.counter = st.counter.saturating_add(1);
    }
    // Wake waiters blocked on this eventfd (EPOLLIN) and epoll sets watching
    // it. Both are on PIPE_WAIT_QUEUE as far as blocking readers are concerned.
    drop(st);
    crate::tasks::wake_pipe_waiters();
    true
}

pub fn sys_eventfd(initval: u32, flags: i32) -> u64 {
    let state = Arc::new(SpinLock::new(EventFdState {
        counter: initval as u64,
        semaphore: (flags & EFD_SEMAPHORE) != 0,
        nonblock: (flags & EFD_NONBLOCK) != 0,
        edge_gen: 0,
    }));
    let (_pid, fd) = match alloc_fd_for_vnode(VNode::EventFd(state), flags as u64) {
        Ok(res) => res,
        Err(e) => return e,
    };
    fd as u64
}

pub fn sys_timerfd_create(clockid: i32, flags: i32) -> u64 {
    // Linux: CLOCK_REALTIME, CLOCK_MONOTONIC and CLOCK_BOOTTIME (plus the
    // *_ALARM variants with CAP_WAKE_ALARM, unsupported here). BOOTTIME equals
    // MONOTONIC on this platform (no suspend) but is remembered as itself.
    if !matches!(clockid, CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME) {
        return EINVAL;
    }
    let state = Arc::new(SpinLock::new(TimerFdState {
        deadline_ns: 0,
        interval_ns: 0,
        expirations: 0,
        nonblock: (flags & TFD_NONBLOCK) != 0,
        edge_gen: 0,
    }));
    remember_timerfd_clock(&state, clockid);
    let (_pid, fd) = match alloc_fd_for_vnode(VNode::TimerFd(state), flags as u64) {
        Ok(res) => res,
        Err(e) => return e,
    };
    fd as u64
}

pub fn sys_timerfd_settime(
    fd: i32,
    flags: i32,
    new_value: *const Itimerspec,
    old_value: *mut Itimerspec,
) -> u64 {
    // Linux `TFD_SETTIME_FLAGS`: TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET,
    // anything else is EINVAL (checked before touching user memory,
    // matching `fs/timerfd.c`). CANCEL_ON_SET is accepted; its
    // ECANCELED-on-clock-set delivery is not implemented (see the arm
    // comment below).
    if flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
        return EINVAL;
    }
    if fd < 0 {
        return EBADF;
    }
    if !validate_user_read_range(new_value as u64, core::mem::size_of::<Itimerspec>()) {
        return EFAULT;
    }
    if !old_value.is_null()
        && !validate_user_write_range(old_value as u64, core::mem::size_of::<Itimerspec>())
    {
        return EFAULT;
    }

    let new_spec = unsafe { core::ptr::read_unaligned(new_value) };
    // SAFETY (implicit): new_spec is a plain copy of validated user
    // memory; no pointers are dereferenced from it.
    let bad_timespec = |ts: &Timespec| {
        ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000
    };
    if bad_timespec(&new_spec.it_value) || bad_timespec(&new_spec.it_interval) {
        return EINVAL;
    }

    let timer_arc = match get_timerfd_state(fd) {
        Some(t) => t,
        None => return EBADF,
    };

    // The timer's create-time clock; the registry lock is released before
    // the timer state lock is taken (leaf-lock discipline).
    let clockid = timerfd_clockid(&timer_arc);
    let now_ns = monotonic_now_ns();
    let mut state = timer_arc.lock();

    if !old_value.is_null() {
        let remaining_ns = if state.deadline_ns > now_ns {
            state.deadline_ns - now_ns
        } else {
            0
        };
        let old_spec = Itimerspec {
            it_interval: Timespec {
                tv_sec: (state.interval_ns / 1_000_000_000) as i64,
                tv_nsec: (state.interval_ns % 1_000_000_000) as i64,
            },
            it_value: Timespec {
                tv_sec: (remaining_ns / 1_000_000_000) as i64,
                tv_nsec: (remaining_ns % 1_000_000_000) as i64,
            },
        };
        unsafe {
            core::ptr::write_unaligned(old_value, old_spec);
        }
    }

    state.interval_ns = (new_spec.it_interval.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        + (new_spec.it_interval.tv_nsec as u64);
    let value_ns = (new_spec.it_value.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        + (new_spec.it_value.tv_nsec as u64);

    if value_ns == 0 {
        state.deadline_ns = 0;
    } else if flags & TFD_TIMER_ABSTIME != 0 {
        // TFD_TIMER_ABSTIME: it_value is an absolute time on the timer's
        // create-time clock, not an offset from now. Convert it once to the
        // CLOCK_MONOTONIC scale every consumer (read, poll, epoll,
        // earliest_timerfd_deadline) compares `deadline_ns` against. For
        // CLOCK_MONOTONIC this is the identity; for CLOCK_REALTIME it maps
        // wall time onto the tick clock at arm time. A deadline already in
        // the past fires on the next probe instead of waiting `value_ns`
        // more; `max(1)` keeps 0 reserved for "disarmed".
        //
        // CLOCK_REALTIME note: the conversion samples the wall clock once, so
        // a later clock_settime() does not retarget the armed timer. Linux
        // re-evaluates the realtime hrtimer and, with TFD_TIMER_CANCEL_ON_SET,
        // cancels it so read(2) returns ECANCELED. This kernel has no
        // clock-set notification hook and TimerFdState carries no canceled
        // field, so CANCEL_ON_SET is accepted (validated above) but not
        // delivered -- documented divergence.
        let now_clock = clock_now_ns(clockid);
        state.deadline_ns = if value_ns <= now_clock {
            now_ns.max(1)
        } else {
            now_ns.saturating_add(value_ns - now_clock)
        };
    } else {
        state.deadline_ns = now_ns.saturating_add(value_ns);
    }
    state.expirations = 0;

    0
}

pub fn sys_timerfd_gettime(fd: i32, curr_value: *mut Itimerspec) -> u64 {
    if fd < 0 {
        return EBADF;
    }
    if !validate_user_write_range(curr_value as u64, core::mem::size_of::<Itimerspec>()) {
        return EFAULT;
    }

    let timer_arc = match get_timerfd_state(fd) {
        Some(t) => t,
        None => return EBADF,
    };

    let now_ns = monotonic_now_ns();
    let state = timer_arc.lock();

    let remaining_ns = if state.deadline_ns > now_ns {
        state.deadline_ns - now_ns
    } else {
        0
    };

    let spec = Itimerspec {
        it_interval: Timespec {
            tv_sec: (state.interval_ns / 1_000_000_000) as i64,
            tv_nsec: (state.interval_ns % 1_000_000_000) as i64,
        },
        it_value: Timespec {
            tv_sec: (remaining_ns / 1_000_000_000) as i64,
            tv_nsec: (remaining_ns % 1_000_000_000) as i64,
        },
    };

    unsafe {
        core::ptr::write_unaligned(curr_value, spec);
    }

    0
}
pub fn sys_epoll_create1(flags: i32) -> u64 {
    let instance = Arc::new(SpinLock::new(EpollInstance { interest: alloc::collections::BTreeMap::new(), interest_target: alloc::collections::BTreeMap::new(), last_reported_events: alloc::collections::BTreeMap::new(), last_reported_gen: alloc::collections::BTreeMap::new() }));
    let (_pid, fd) = match alloc_fd_for_vnode(VNode::Epoll(instance), (flags as u64) & 0x80000) {
        Ok(res) => res,
        Err(e) => return e,
    };
    if crate::tasks::get_current_pid() == 4 {
        crate::dprintln!("[ep4new] fd={}", fd);
    }
    fd as u64
}

pub fn sys_epoll_ctl(epfd: i32, op: i32, fd: i32, event: *mut EpollEvent) -> u64 {
    if epfd < 0 || fd < 0 {
        crate::dprintln!("sys_epoll_ctl: epfd={} op={} fd={} -> EBADF", epfd, op, fd);
        return EBADF;
    }
    if crate::tasks::current_thread().map(|t| crate::tasks::thread_process(&t).lock().pid).unwrap_or(0) == 3 {
        crate::dprintln!("[dbus-epoll-ctl] epfd={} op={} fd={}", epfd, op, fd);
    }
    if crate::tasks::get_current_pid() == 4 && ((30..=200).contains(&fd) || op == 2) {
        let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
        let ev = if !validate_user_read_range(event as u64, core::mem::size_of::<EpollEvent>()) {
            0xFFFFFFFFu32 // unreadable marker
        } else {
            unsafe { core::ptr::read_unaligned(event) }.events
        };
        crate::dprintln!(
            "[ep4ctl] tid={} epfd={} op={} fd={} events={:#x} (IN={} OUT={})",
            tid, epfd, op, fd, ev,
            ev & 1 != 0, ev & 4 != 0
        );
    }
    // TEMP-DIAG (ffspin): rate-limited epoll_ctl trace; REMOVE after diagnosis.
    if crate::tasks::get_current_pid() == 8 {
        use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Relaxed);
        if n < 60 {
            crate::dprintln!("[ffepctl] n={} epfd={} op={} fd={}", n, epfd, op, fd);
        }
    }

    // Resolve epfd exactly as Linux does: closed -> EBADF, open but not an
    // epoll instance (an O_PATH fd included) -> EINVAL.
    let ep_file = match get_open_file(epfd) {
        Some(f) => f,
        None => return EBADF,
    };
    let epoll_arc = {
        let g = ep_file.lock();
        match &g.vnode {
            VNode::Epoll(ep) => ep.clone(),
            _ => return EINVAL,
        }
    };

    // Target descriptor contract before the interest map: it must be open
    // (EBADF), it must not be the epoll file itself (EINVAL, dup'd fds
    // included -- identity is the open file description, not the number),
    // and an O_PATH handle cannot participate in epoll at all. Linux
    // answers EBADF for ADD/MOD/DEL on O_PATH (f_mode == 0; measured on
    // 7.3.6 -- pre-check kernels answered EPERM for ADD via the
    // file_can_poll check).
    let target = match get_open_file(fd) {
        Some(f) => f,
        None => return EBADF,
    };
    if Arc::ptr_eq(&ep_file, &target) {
        return EINVAL;
    }
    let is_path_handle = { target.lock().is_path_handle() };
    if is_path_handle {
        return EBADF;
    }

    let mut ep = epoll_arc.lock();

    let res = match op {
        EPOLL_CTL_ADD => {
            if ep.interest.contains_key(&fd) {
                crate::syscalls::EEXIST
            } else if !validate_user_read_range(event as u64, core::mem::size_of::<EpollEvent>()) {
                crate::dprintln!("sys_epoll_ctl: validate_user_read_range failed for event {:p}", event);
                EFAULT
            } else {
                let ev = unsafe { core::ptr::read_unaligned(event) };
                ep.interest.insert(fd, ev);
                ep.interest_target.insert(fd, Arc::as_ptr(&target) as usize);
                // Fresh epitem: drop any stale scan state for this fd
                // number left by a previous watch. sys_close removes
                // the interest entry but not last_reported (fsio.rs),
                // so close+reuse+ADD would otherwise suppress the
                // first ET event on the new file (ready == stale last).
                // Linux allocates a fresh epitem on ADD; MOD/DEL clear.
                ep.last_reported_events.remove(&fd);
                ep.last_reported_gen.remove(&fd);
                0
            }
        }
        EPOLL_CTL_MOD => {
            if !ep.interest.contains_key(&fd) {
                crate::syscalls::ENOENT
            } else if !validate_user_read_range(event as u64, core::mem::size_of::<EpollEvent>()) {
                EFAULT
            } else {
                let ev = unsafe { core::ptr::read_unaligned(event) };
                ep.interest.insert(fd, ev);
                ep.interest_target.insert(fd, Arc::as_ptr(&target) as usize);
                ep.last_reported_events.remove(&fd);
                ep.last_reported_gen.remove(&fd);
                0
            }
        }
        EPOLL_CTL_DEL => {
            if ep.interest.remove(&fd).is_none() {
                crate::syscalls::ENOENT
            } else {
                ep.interest_target.remove(&fd);
                ep.last_reported_events.remove(&fd);
                ep.last_reported_gen.remove(&fd);
                0
            }
        }
        _ => EINVAL,
    };
    if crate::tasks::get_current_pid() == 4 && (res != 0 || (38..=50).contains(&fd)) {
        crate::dprintln!("[ep4res] epfd={} op={} fd={} res={}", epfd, op, fd, res);
    }
    res
}

/// Clear the ET `last_reported` state for `listener_fd` in every epoll
/// instance the caller owns. accept4 calls this after draining a listener:
/// Linux queues a fresh edge when the next connection arrives (poll
/// callback), but DragOS's scan-based ET only notices transitions between
/// waits — if the listener goes ready→drained→ready with no intervening
/// wait scan, the second edge is lost. Clearing on accept restores it.
pub fn note_accept_drained(listener_fd: i32) {
    let instances: Vec<alloc::sync::Arc<SpinLock<EpollInstance>>> = {
        let Some(t) = crate::tasks::current_thread() else { return };
        let proc_tmp = t.lock().process.clone(); let p = proc_tmp.lock();
        p.files.lock().fd_table
            .iter()
            .filter_map(|slot| slot.as_ref())
            .filter_map(|arc| {
                let g = arc.lock();
                match &g.vnode {
                    VNode::Epoll(ep) => Some(ep.clone()),
                    _ => None,
                }
            })
            .collect()
    };
    for ep in instances {
        let mut g = ep.lock();
        g.last_reported_events.remove(&listener_fd);
        g.last_reported_gen.remove(&listener_fd);
    }
}

pub(crate) fn check_fd_readiness(_pid: u64, fd: i32) -> u32 {
    // io_uring/poll callers keep the historical u32 contract;
    // unknown (try_lock contention) reads as not-ready there.
    check_fd_readiness_depth(_pid, fd, 0).unwrap_or(0)
}

/// Readiness probe with nesting depth for epoll-in-epoll. Nested instance
/// locks use try_lock (never block). Returns None when the probe could
/// not run (try_lock contention in the inet/udp/nested arms): callers
/// must not record None as a not-ready transition -- for EPOLLET that
/// would clear last_reported on a still-ready fd and lose the edge
/// behind the generation gate. Some(0) is a proven not-ready.
/// Depth cap breaks A-watches-B-watches-A cycles (Linux rejects those
/// with ELOOP at ADD time; we bound instead, reporting Some(0)).
fn check_fd_readiness_depth(_pid: u64, fd: i32, depth: u32) -> Option<u32> {
    let ufd = fd as usize;
    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return Some(EPOLLERR),
    };
    let vnode_opt = {
        let proc_tmp = thread.lock().process.clone(); let p = proc_tmp.lock();
        p.files.lock().fd_table.get(ufd).cloned().flatten()
    };

    // fd 0/1/2 shortcuts are only valid when the descriptor is empty or a
    // plain VT console. A reused numeric fd (dbus-daemon's accepted socket
    // landed on fd 0 after it closed stdin) must go through the fd-table
    // match below — the unconditional shortcut reported VT keyboard input
    // for a socket fd and the daemon never read its AUTH greeting.
    let is_console_desc = match &vnode_opt {
        None => true,
        Some(v) => matches!(v.lock().vnode, VNode::TtyDevice { .. }),
    };
    if ufd == 0 && is_console_desc {
        // Per-VT queues now, not the old global STDIN_BUFFER. Probe every VT:
        // epoll has no idea which one this descriptor names, and reporting
        // ready when any VT has input is the conservative answer for a
        // level-triggered watcher.
        return Some(if (1..=crate::graphics::vt::MAX_VTS as u16)
            .any(|n| crate::tty::has_input(n))
        {
            EPOLLIN
        } else {
            0
        });
    } else if (ufd == 1 || ufd == 2) && is_console_desc {
        return Some(EPOLLOUT);
    }

    Some(match vnode_opt {
        None => 0,
        Some(v) => {
            let vn = v.lock();
            match &vn.vnode {
                VNode::Pipe { shared, end, .. } => {
                    let pb = shared.lock();
                    let mut rev = 0;
                    if *end == crate::fs::vfs::PipeEnd::Read {
                        if !pb.buffer.is_empty() {
                            rev |= EPOLLIN;
                        }
                        if Arc::strong_count(&pb.write_token) == 1 {
                            rev |= EPOLLHUP | EPOLLIN;
                        }
                    } else {
                        if Arc::strong_count(&pb.read_token) == 1 {
                            rev |= EPOLLERR | EPOLLHUP;
                        }
                        if pb.buffer.len() < pb.capacity {
                            rev |= EPOLLOUT;
                        }
                    }
                    rev
                }
                VNode::EventFd(e) => {
                    let mut rev = 0;
                    if e.lock().counter > 0 { rev |= EPOLLIN; }
                    rev |= EPOLLOUT;
                    rev
                }
                VNode::SeccompListener(l) => {
                    if l.has_pending() { EPOLLIN } else { 0 }
                }
                VNode::TimerFd(t) => {
                    let mut st = t.lock();
                    st.update_expirations(monotonic_now_ns());
                    if st.expirations > 0 { EPOLLIN } else { 0 }
                }
                VNode::SignalFd(s) => {
                    if s.lock().queue.is_empty() { 0 } else { EPOLLIN }
                }
                VNode::FsNode { node, .. } => {
                    // V4L2 /dev/video*: readable iff a frame is queued.
                    if let Some(video) = node
                        .as_any()
                        .downcast_ref::<crate::drivers::media::videodev::VideoNode>()
                    {
                        if crate::drivers::media::videodev::video_poll(video.file()) & 0x1 != 0 {
                            EPOLLIN
                        } else {
                            0
                        }
                    } else {
                    // pidfd: readable iff the target has exited (Linux
                    // poll semantics on pidfds). try_lock inside the
                    // helper keeps this probe non-blocking: contention
                    // reads as not-exited and the next activity gen
                    // rescans.
                    match node.as_any().downcast_ref::<crate::fs::pidfd::PidFdNode>() {
                        Some(pfd) => {
                            if pidfd_exited(pfd.0) { EPOLLIN } else { 0 }
                        }
                        // Regular FsNodes keep the historical
                        // always-ready default of the `_` arm below.
                        None => EPOLLIN | EPOLLOUT,
                    }
                    }
                }
                VNode::UnixSocket(sock) => {
                    crate::syscalls::net::sock_readiness(sock)
                }
                VNode::InetSocket(inet) => {
                    // inet_readiness returns 0 both for "not ready" and
                    // for try_lock contention on InetInner/SOCKETS
                    // (net.rs). Report contention as unknown (None) so
                    // the ET scan does not record it as a not-ready
                    // transition. Guards are scoped to this block so
                    // they drop before the probe try_locks again.
                    // Residual race: a lock taken between this check
                    // and the probe still folds into a plain 0.
                    let contended = {
                        let a = inet.try_lock().is_none();
                        let b = crate::net::SOCKETS.try_lock().is_none();
                        a || b
                    };
                    if contended {
                        return None;
                    }
                    crate::syscalls::net::inet_readiness(inet)
                }
                VNode::UdpSocket(udp) => {
                    // udp_readiness folds SOCKETS try_lock failure into
                    // readable=false; surface contention as unknown.
                    let contended = crate::net::SOCKETS.try_lock().is_none();
                    if contended {
                        return None;
                    }
                    let (r, w) = crate::syscalls::net::udp_readiness(udp);
                    let mut rev = 0;
                    if r { rev |= EPOLLIN; }
                    if w { rev |= EPOLLOUT; }
                    rev
                }
                VNode::DrmDevice { .. } => {
                    let mut rev = EPOLLOUT;
                    if crate::drivers::drm::events_pending() {
                        rev |= EPOLLIN;
                    }
                    rev
                }
                VNode::SyncFile { fence } => {
                    if fence.is_signaled() { EPOLLIN | EPOLLOUT } else { 0 }
                }
                VNode::SndPcmDevice { sub } => {
                    let r = sub.poll();
                    let mut rev = 0;
                    if r & 0x1 != 0 { rev |= EPOLLIN; }
                    if r & 0x4 != 0 { rev |= EPOLLOUT; }
                    if r & 0x8 != 0 { rev |= EPOLLERR; }
                    rev
                }
                VNode::InputEventDevice { minor } | VNode::InputMiceDevice { minor } => {
                    if crate::drivers::keyboard::input_pending(Arc::as_ptr(&v) as usize, *minor) {
                        EPOLLIN
                    } else {
                        0
                    }
                }
                VNode::PtyMaster(pty) => {
                    let (r, w) = crate::fs::pty::pty_master_readiness(pty);
                    let mut rev = 0;
                    if r { rev |= EPOLLIN; }
                    if w { rev |= EPOLLOUT; }
                    rev
                }
                VNode::PtySlave(pty) => {
                    let (r, w) = crate::fs::pty::pty_slave_readiness(pty);
                    let mut rev = 0;
                    if r { rev |= EPOLLIN; }
                    if w { rev |= EPOLLOUT; }
                    rev
                }
                VNode::Epoll(nested) => {
                    // ponytail: nested epoll (fd 12 in mywima's set) fell
                    // into `_` below and reported always-ready, spinning the
                    // compositor's dispatch loop at 17K iters/sec. Propagate
                    // member readiness like Linux (level-triggered).
                    if depth >= 4 {
                        return Some(0);
                    }
                    match nested.try_lock() {
                        Some(nst) => {
                            let mut rev = 0;
                            let mut member_unknown = false;
                            for (&mfd, &interest) in nst.interest.iter() {
                                match check_fd_readiness_depth(_pid, mfd, depth + 1) {
                                    Some(r) => {
                                        rev |= r & (interest.events | EPOLLERR | EPOLLHUP);
                                        if rev != 0 {
                                            break;
                                        }
                                    }
                                    None => member_unknown = true,
                                }
                            }
                            // Unknown member + nothing proven ready:
                            // propagate unknown like the inet/udp arms.
                            if rev == 0 && member_unknown {
                                return None;
                            }
                            rev
                        }
                        // Contention, not not-ready (see inet arm).
                        None => return None,
                    }
                }
                VNode::Inotify(state) => {
                    let s = state.lock();
                    if !s.queue.is_empty() {
                        EPOLLIN
                    } else {
                        0
                    }
                }
                _ => EPOLLIN | EPOLLOUT,
            }
        }
    })
}


/// Producer edge generations for an fd watched by EPOLLET, as
/// (in_gen, out_gen): in_gen bumps when new read-ready work arrives
/// (pipe/socket write enqueue, accept enqueue, netlink reply queue,
/// eventfd write, timerfd expiry transition, inet readiness re-arm),
/// out_gen when write-ready space is freed (pipe/socket drain, inet
/// send-buffer drain re-arm). None for fd kinds without a tracked
/// producer (console, pty/ptmx, nested epoll, DRM, ...): the scan
/// falls back to readiness-mask transitions only, as before.
///
/// Generations are plain u64s under the owning object's existing
/// lock: producers bump inside the critical sections that enqueue or
/// drain, and this helper reads under the same locks, one at a time
/// and never nested, with no other lock held. No new lock-order edge.
fn fd_edge_gens(fd: i32) -> Option<(u64, u64)> {
    let thread = crate::tasks::current_thread()?;
    let vnode_opt = {
        let proc_tmp = thread.lock().process.clone();
        let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd.max(0) as usize).cloned().flatten()
    };
    let v = vnode_opt?;
    enum G {
        Pipe(Arc<SpinLock<crate::fs::vfs::PipeBuffer>>),
        Unix(Arc<SpinLock<crate::syscalls::net::SockInner>>),
        Inet(Arc<SpinLock<crate::syscalls::net::InetInner>>),
        EventFd(Arc<SpinLock<EventFdState>>),
        TimerFd(Arc<SpinLock<TimerFdState>>),
        Inotify(Arc<SpinLock<InotifyState>>),
        SignalFd(Arc<SpinLock<SignalFdState>>),
    }
    // Clone the shared Arc out, then drop the OpenFile guard before
    // locking the inner object (same discipline as the probe arms).
    let g = {
        let vn = v.lock();
        match &vn.vnode {
            VNode::Pipe { shared, .. } => G::Pipe(shared.clone()),
            VNode::UnixSocket(sock) => G::Unix(sock.clone()),
            VNode::InetSocket(inet) => G::Inet(inet.clone()),
            VNode::EventFd(e) => G::EventFd(e.clone()),
            VNode::TimerFd(t) => G::TimerFd(t.clone()),
            VNode::SignalFd(s) => G::SignalFd(s.clone()),
            VNode::Inotify(st) => G::Inotify(st.clone()),
            _ => return None,
        }
    };
    match g {
        G::Pipe(shared) => {
            let pb = shared.lock();
            Some((pb.in_gen, pb.out_gen))
        }
        G::EventFd(e) => Some((e.lock().edge_gen, 0)),
        G::TimerFd(t) => Some((t.lock().edge_gen, 0)),
        G::SignalFd(s) => Some((s.lock().edge_gen, 0)),
        G::Inotify(st) => Some((crate::fs::vfs::inotify::in_gen(&st), 0)),
        G::Inet(inet) => {
            let g = inet.lock();
            Some((g.in_gen, g.out_gen))
        }
        G::Unix(sock) => {
            use crate::syscalls::net::SockKind;
            let (conn, edge_gen) = {
                let s = sock.lock();
                let conn = match &s.kind {
                    SockKind::Connected(stream, my_end) => {
                        Some((stream.clone(), *my_end))
                    }
                    _ => None,
                };
                (conn, s.edge_gen)
            };
            match conn {
                // bufs[my_end] is what the peer writes for me to read
                // (in_gen); bufs[my_end ^ 1] is my transmit ring, whose
                // drain by the peer frees my write space (out_gen).
                Some((stream, my_end)) => {
                    let in_gen = stream.bufs[my_end].lock().in_gen;
                    let out_gen = stream.bufs[my_end ^ 1].lock().out_gen;
                    Some((in_gen, out_gen))
                }
                None => Some((edge_gen, 0)),
            }
        }
    }
}

/// Earliest tick deadline among armed TimerFds in an epoll set, for
/// timeout<0 waits that rely on timerfd expiry (calloop/polling pattern:
/// one timerfd armed per wait + epoll_wait(-1)). None when no timerfd is
/// armed — the park keeps deadline MAX.
/// Lock-safe: copies (fd, events) under the instance lock, then resolves
/// each fd with non-blocking try_lock (skips on contention; the re-scan
/// after any wake re-evaluates anyway). Same order as the readiness scan
/// (instance -> process -> vnode, never nested).
fn earliest_timerfd_deadline(epoll_arc: &Arc<SpinLock<EpollInstance>>) -> Option<u64> {
    let targets: alloc::vec::Vec<(i32, u32)> = {
        let ep = epoll_arc.lock();
        ep.interest.iter().map(|(&fd, ev)| (fd, ev.events)).collect()
    };
    let now_ns = monotonic_now_ns();
    let now_tick = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
    let mut best: Option<u64> = None;
    for (fd, events) in targets {
        if events & EPOLLIN == 0 {
            continue;
        }
        let t = match get_timerfd_state(fd) {
            Some(t) => t,
            None => continue,
        };
        let mut st = match t.try_lock() {
            Some(g) => g,
            None => continue,
        };
        st.update_expirations(now_ns);
        if st.expirations > 0 {
            return Some(now_tick); // already readable: wake on next tick
        }
        if st.deadline_ns > now_ns {
            let ticks = (st.deadline_ns - now_ns + 999_999) / 1_000_000;
            let d = now_tick.saturating_add(ticks).max(now_tick + 1);
            best = Some(best.map_or(d, |b: u64| b.min(d)));
        }
    }
    best
}

/// Shared `epoll_pwait`/`epoll_pwait2` core. Linux validates `sigsetsize`
/// only when `sigmask` is non-NULL (`fs/eventpoll.c`:
/// `if (sigmask && sigsetsize != sizeof(sigset_t)) return -EINVAL;`); a NULL
/// mask is exactly `epoll_wait` and the size argument is ignored. Checking
/// the size first broke every NULL-mask caller that passes 0 (rustix's
/// linux_raw `epoll_wait` does exactly that).
fn epoll_wait_with_mask(
    epfd: i32,
    events: *mut EpollEvent,
    maxevents: i32,
    timeout_ms: i32,
    mask_ptr: u64,
    sigsetsize: usize,
) -> u64 {
    if mask_ptr == 0 {
        return sys_epoll_wait(epfd, events, maxevents, timeout_ms);
    }
    if sigsetsize != 8 {
        return EINVAL;
    }
    if !validate_user_read_range(mask_ptr, core::mem::size_of::<u64>()) {
        return EFAULT;
    }
    let new_mask = unsafe { *(mask_ptr as *const u64) };

    let saved = match crate::tasks::current_thread() {
        Some(t) => {
            let saved = t.lock().sigmask;
            // Linux set_user_sigmask(): SIGKILL/SIGSTOP can never be blocked,
            // so a temporary mask carrying their bits is silently filtered.
            // The caller's mask is restored verbatim below on every path.
            t.lock().sigmask = new_mask & !crate::tasks::SIG_KILLSTOP_MASK;
            crate::tasks::set_current_thread(Some(t));
            saved
        }
        None => return ESRCH,
    };

    let ret = sys_epoll_wait(epfd, events, maxevents, timeout_ms);

    // Every return path restores the caller's mask, including the ones taken
    // after the wait was parked and resumed.
    if let Some(t) = crate::tasks::current_thread() {
        t.lock().sigmask = saved;
        crate::tasks::set_current_thread(Some(t));
    }
    // Restoring the mask can release a signal that arrived while blocked.
    crate::tasks::check_any_fatal();
    ret
}

/// `epoll_pwait(2)` (281). Linux applies the supplied signal mask for the
/// duration of the wait and restores the caller's mask on return.
pub fn sys_epoll_pwait(
    epfd: i32,
    events: *mut EpollEvent,
    maxevents: i32,
    timeout: i32,
    mask_ptr: u64,
    sigsetsize: usize,
) -> u64 {
    epoll_wait_with_mask(epfd, events, maxevents, timeout, mask_ptr, sigsetsize)
}

/// `epoll_pwait2(2)` (441). Like `epoll_pwait` but the timeout is a
/// `struct timespec *` (NULL = infinite). Negative fields or
/// `tv_nsec >= 1e9` are EINVAL, matching Linux.
pub fn sys_epoll_pwait2(
    epfd: i32,
    events: *mut EpollEvent,
    maxevents: i32,
    timeout_ptr: u64,
    mask_ptr: u64,
    sigsetsize: usize,
) -> u64 {
    let timeout_ms: i32 = if timeout_ptr == 0 {
        -1
    } else {
        if !validate_user_read_range(timeout_ptr, 16) {
            return EFAULT;
        }
        let sec = unsafe { *(timeout_ptr as *const i64) };
        let nsec = unsafe { *((timeout_ptr + 8) as *const i64) };
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        // Round up to whole ms so a sub-ms timeout still waits a tick rather
        // than busy-returning (Linux waits the full nanoseconds; our tick is
        // ~1ms, so rounding down would return early for any <1ms timeout).
        let ms = (sec as u64)
            .saturating_mul(1000)
            .saturating_add(((nsec as u64) + 999_999) / 1_000_000);
        ms.min(i32::MAX as u64) as i32
    };
    epoll_wait_with_mask(epfd, events, maxevents, timeout_ms, mask_ptr, sigsetsize)
}

// Mask-aware EINTR discipline: `epoll_pwait` swaps the temporary mask
// into `sigmask` before calling `sys_epoll_wait`, so `Thread.sigmask`
// IS the effective mask for both plain and pwait forms. The canonical
// `crate::tasks::signal_ready()` ((thread|process pending) & !sigmask,
// locks taken one at a time per AGENTS §1/§16.12) replaces the former
// local `epoll_pending_deliverable` helper — identical semantics,
// one implementation (GOAL dedupe).

pub fn sys_epoll_wait(epfd: i32, events: *mut EpollEvent, maxevents: i32, timeout: i32) -> u64 {
    if maxevents <= 0 {
        return EINVAL;
    }
    // Linux (ep_send_events) copies events one slot at a time: only the
    // slots actually returned must be writable. Validating the whole
    // maxevents array up front turned a valid short result into EFAULT
    // whenever the tail page of the caller's buffer was unbacked
    // (mywima's calloop event array hit exactly this and its event loop
    // died with EFAULT). The first slot is still checked now: a fault
    // there is a real EFAULT.
    if !validate_user_write_range(events as u64, core::mem::size_of::<EpollEvent>()) {
        return EFAULT;
    }

    let (pid, _) = match current_pid_and_thread() {
        Some(pt) => pt,
        None => return ESRCH,
    };

    // TEMP-DIAG (GOAL/Chromium): pid5 epoll_wait entries.
    if pid == 5 {
        static NEP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if NEP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
            crate::dprintln!("[ep5-enter] pid={} epfd={} max={} timeout={}", pid, epfd, maxevents, timeout);
        }
    }

    let epoll_arc = match get_epoll_instance(epfd) {
        Some(ep) => ep,
        None => {
            // Linux: a closed epfd is EBADF; an open non-epoll fd -- an
            // O_PATH handle included -- is EINVAL.
            return if get_open_file(epfd).is_some() { EINVAL } else { EBADF };
        }
    };

    // Deadline computed ONCE (tick units): one tick is 1 ms
    // (time::monotonic_nanos), so a millisecond timeout maps 1:1 to ticks.
    // The resume loop below must not recompute it, or expiry would never
    // arrive. timeout==0 is non-blocking (returns before any park) and
    // timeout<0 starts at deadline MAX, narrowed per-park from armed
    // timerfds (see park site).
    let deadline = if timeout > 0 {
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        now.saturating_add(timeout as u64).max(now + 1)
    } else {
        u64::MAX
    };

    let mut last_scan_gen = u64::MAX;
    let mut has_timerfd = false;
    // Sticky like has_timerfd: once a nested epoll fd is watched, every
    // park wake rescans (its readiness changes are not gen-covered).
    let mut has_nested_epoll = false;
    loop {
        // Ferrite softirq-on-probe (inet poll discipline): harvest
        // network/input activity BEFORE the generation check, so
        // readiness discovered by this very probe is never skipped
        // by the gen gate (a missed FD_ACTIVITY_GEN bump on any
        // wake path would otherwise park the waiter forever despite
        // readable data — Firefox PR_Poll stall class). try_lock
        // inside net::poll makes this safe if tick is mid-poll.
        crate::net::poll();
        let activity_gen = crate::tasks::FD_ACTIVITY_GEN.load(core::sync::atomic::Ordering::Relaxed);
        let mut count = 0;
        let mut probe_unknown = false;
        // Ferrite generation discipline: if no fd activity happened
        // since the last scan (and no timerfd — clock-derived
        // readiness), skip the full readiness rescan and re-park.
        if activity_gen == last_scan_gen && !has_timerfd && !has_nested_epoll {
        } else {
        last_scan_gen = activity_gen;
        let ep_guard = epoll_arc.lock();
        // Preload the last_reported map (clone to avoid holding lock too long)
        let mut last_reported = ep_guard.last_reported_events.clone();
        let mut last_reported_gens = ep_guard.last_reported_gen.clone();
        drop(ep_guard); // drop lock before calling check_fd_readiness to avoid inversion

        // Take a snapshot of the interest map and DROP the lock before the loop.
        //
        // The obvious form — `for (&fd, &i) in epoll_arc.lock().interest.iter()`
        // — keeps the guard alive for the whole loop body, because a temporary
        // in a `for` iterator expression lives until the end of the `for`. So
        // `check_fd_readiness` ran with the epoll lock held, and any fd whose
        // readiness probe re-enters epoll locked it a second time on the same
        // CPU: `SAME-CPU REENTRY ... epoll.rs:614`, a hard deadlock. It is
        // reproducible whenever a process epolls something whose readiness
        // check touches its own epoll set — zellij's client does.
        if let Some(t) = crate::tasks::current_thread() {
            t.lock().pipe_seq_baseline = crate::tasks::PIPE_WAKE_SEQ.load(core::sync::atomic::Ordering::Relaxed);
            crate::tasks::set_current_thread(Some(t));
        }
        let interest_snapshot: Vec<(i32, EpollEvent)> = {
            let g = epoll_arc.lock();
            g.interest.iter().map(|(&fd, &i)| (fd, i)).collect()
        };
        has_timerfd = interest_snapshot.iter().any(|(fd, _)| get_timerfd_state(*fd).is_some());
        has_nested_epoll = interest_snapshot.iter().any(|(fd, _)| is_nested_epoll_fd(*fd));

        for (target_fd, interest) in interest_snapshot {
            if count >= maxevents as usize {
                break;
            }
            let interest_events = interest.events;
            let interest_data = interest.data;
            // EPOLLONESHOT: once an event has been reported for this fd
            // it stays disabled until EPOLL_CTL_MOD re-arms it (MOD
            // clears last_reported). The marker is the EPOLLONESHOT bit
            // OR-ed into the stored last_reported events at report
            // time below; effective_ready can never carry that bit (no
            // probe returns it), so the marker cannot alias a real
            // mask. Checked before probing so a disabled fd's probe
            // side effects (timerfd accounting, socket state) are
            // not touched.
            let oneshot = interest_events & EPOLLONESHOT != 0;
            if oneshot
                && last_reported
                    .get(&target_fd)
                    .map_or(false, |l| l.events & EPOLLONESHOT != 0)
            {
                continue;
            }
            // None = probe could not run (try_lock contention in the
            // inet/udp/nested arms). Skip without touching ET state:
            // recording it as not-ready would clear last_reported and
            // lose the pending edge. probe_unknown (below) forces a
            // near-term rescan instead of an indefinite park.
            let ready = match check_fd_readiness_depth(pid, target_fd, 0) {
                Some(r) => r,
                None => {
                    probe_unknown = true;
                    continue;
                }
            };
            // Mask readiness with interest BEFORE any reporting decision.
            // This prevents spurious wakeups where a fd is ready for an event
            // the caller didn't register interest in (e.g. EPOLLOUT when only
            // EPOLLIN was requested), which would deliver events==0 to userspace.
            // EPOLLERR/EPOLLHUP are always reported (Linux ep_send_events
            // masks with `events | EPOLLERR | EPOLLHUP`); EPOLLRDHUP is
            // reported only when explicitly requested.
            let effective_ready = ready & (interest_events | EPOLLERR | EPOLLHUP);
            let mut report = false;

            if interest_events & EPOLLET != 0 {
                // Edge-triggered: report on a readiness transition OR a
                // producer generation change. The generation half
                // closes the drain-and-refill-between-scans hole in
                // the scan model: when a consumer drains and a
                // producer refills entirely between two scans, the
                // mask at this scan equals the last reported mask,
                // but the producer bumped in_gen (data arrival) or
                // out_gen (space freed) since the report, so the edge
                // still fires -- the behaviour Linux gets from its
                // poll callbacks. fd kinds without a tracked producer
                // (fd_edge_gens None) keep pure mask-transition
                // semantics. Hangup/error bits are monotone (a close
                // cannot un-happen), so mask transitions alone cover
                // them and they need no producer bump.
                let cur_gens = fd_edge_gens(target_fd);
                let gen_fires = match (cur_gens, last_reported_gens.get(&target_fd)) {
                    (Some(c), Some(l)) => {
                        (c.0 != l.0
                            && effective_ready
                                & (EPOLLIN | EPOLLHUP | EPOLLRDHUP | EPOLLERR)
                                != 0)
                            || (c.1 != l.1 && effective_ready & EPOLLOUT != 0)
                    }
                    _ => false,
                };
                let mut updated = false;
                let mut gens_updated = false;
                {
                    if let Some(last) = last_reported.get_mut(&target_fd) {
                        if effective_ready != 0
                            && (last.events == 0
                                || last.events != effective_ready
                                || gen_fires)
                        {
                            // not-ready->ready, mask change while ready,
                            // or producer edge with unchanged mask
                            report = true;
                            updated = true;
                            last.events = effective_ready;
                        } else if effective_ready == 0 && last.events != 0 {
                            // transition to not-ready: clear last reported
                            updated = true;
                            last.events = 0;
                        }
                        if updated {
                            if let Some(c) = cur_gens {
                                last_reported_gens.insert(target_fd, c);
                                gens_updated = true;
                            }
                        }
                    } else {
                        // first time seeing this fd with EPOLLET
                        if effective_ready != 0 {
                            report = true;
                            updated = true;
                        }
                        last_reported.insert(target_fd, EpollEvent { events: effective_ready, data: interest_data });
                        if let Some(c) = cur_gens {
                            last_reported_gens.insert(target_fd, c);
                            gens_updated = true;
                        }
                    }
                }
                // update the shared map if we changed anything
                if updated {
                    let mut ep = epoll_arc.lock();
                    if let Some(existing) = ep.last_reported_events.get_mut(&target_fd) {
                        existing.events = last_reported[&target_fd].events;
                    } else {
                        ep.last_reported_events.insert(target_fd, last_reported[&target_fd].clone());
                    }
                }
                if gens_updated {
                    let mut ep = epoll_arc.lock();
                    if let Some(c) = last_reported_gens.get(&target_fd) {
                        ep.last_reported_gen.insert(target_fd, *c);
                    }
                }
            } else {
                // Level-triggered: report only if effective readiness is non-zero
                if effective_ready != 0 {
                    report = true;
                }
            }
            if pid == 4 && (30..=200).contains(&target_fd) {
                use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
                static NS4: AtomicU64 = AtomicU64::new(0);
                let n = NS4.fetch_add(1, Relaxed);
                if n < 4000 {
                    let tid = crate::tasks::current_thread().map(|t| t.lock().id).unwrap_or(0);
                    let last_ev = last_reported.get(&target_fd).map(|e| e.events).unwrap_or(0);
                    let last_g = last_reported_gens.get(&target_fd).copied();
                    let cur_g = fd_edge_gens(target_fd);
                    crate::dprintln!("[ep4scan] n={} tid={} epfd={} fd={} ready={:#x} eff={:#x} int={:#x} report={} last={:#x} lg={:?} cg={:?}", n, tid, epfd, target_fd, ready, effective_ready, interest_events, report, last_ev, last_g, cur_g);
                }
            }

            if report {
                // effective_ready is guaranteed non-zero here (both branches
                // check it before setting report=true), so out_ev.events != 0.
                let out_ev = EpollEvent {
                    events: effective_ready,
                    data: interest_data,
                };
                let slot = unsafe { events.add(count) };
                if !validate_user_write_range(slot as u64, core::mem::size_of::<EpollEvent>()) {
                    // Linux returns the events already copied.
                    break;
                }
                unsafe {
                    core::ptr::write_unaligned(slot, out_ev);
                }
                count += 1;
                if oneshot {
                    // Disable until EPOLL_CTL_MOD (which removes the
                    // last_reported entry, re-arming the fd).
                    let mut ep = epoll_arc.lock();
                    match ep.last_reported_events.get_mut(&target_fd) {
                        Some(existing) => existing.events |= EPOLLONESHOT,
                        None => {
                            ep.last_reported_events.insert(
                                target_fd,
                                EpollEvent {
                                    events: effective_ready | EPOLLONESHOT,
                                    data: interest_data,
                                },
                            );
                        }
                    }
                    if let Some(l) = last_reported.get_mut(&target_fd) {
                        l.events |= EPOLLONESHOT;
                    }
                }
            }
        }

        } // end generation-gated scan
        if count > 0 {
            if pid == 5 {
                static NEPR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NEPR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                    crate::dprintln!("[ep5-ret] pid={} count={} ready={:#x}", pid, count, crate::tasks::signal_ready());
                }
            }
            return count as u64;
        }
        if timeout == 0 {
            return 0;
        }
        // Park instead of spinning: fd activity wakes early via the broad
        // pipe wakeups, the per-tick sweep wakes deadline expiry.
        // Spinning here on sched_yield burned both cores under mywima's
        // 16ms dispatch loop. Resume always re-scans, so no wakeup-cause
        // bookkeeping is needed.
        // ponytail: timeout<0 parks below derive the deadline from armed
        // timerfds (calloop/polling arms one per wait) — without it the
        // sweep never wakes them and the compositor heartbeat freezes.
        let mut park_deadline = deadline;
        if park_deadline == u64::MAX {
            if let Some(d) = earliest_timerfd_deadline(&epoll_arc) {
                park_deadline = d;
            }
        }
        if probe_unknown {
            // A probe could not run (contention): re-scan on the next
            // tick instead of parking until the next fd-activity bump
            // that may never come (the data is already queued).
            // last_scan_gen reset forces the rescan past the gen gate.
            let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            park_deadline = park_deadline.min(now + 1);
            last_scan_gen = u64::MAX;
        }
        if timeout > 0 {
            let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
            if now >= deadline {
                return 0;
            }
        }
        // Pending-but-deliverable signals interrupt the wait instead
        // of parking (poll.rs ppoll discipline); a pending-but-blocked
        // signal must NOT return EINTR — it stays pending and the wait
        // continues, or the caller spins on instant EINTRs forever.
        if crate::tasks::signal_ready() != 0 {
            if pid == 5 {
                static NEPE1: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NEPE1.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                    crate::dprintln!("[ep5-eintr-pre] pid={}", pid);
                }
            }
            return (-4i64) as u64; // EINTR
        }
        if pid == 5 {
            static NEPP: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if NEPP.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                crate::dprintln!("[ep5-park] pid={} deadline={} ready={:#x}", pid, park_deadline, crate::tasks::signal_ready());
            }
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::EpollWait { deadline: park_deadline });
        // After being woken (e.g. by SIGCHLD from a session child exit),
        // check for pending signals and return EINTR so userspace can
        // handle them (dropbear's main loop needs this to reap the child
        // and close the SSH channel). Mask-filtered like the pre-park
        // check above: only a signal that would actually be delivered
        // under the effective (possibly pwait-temporary) mask counts.
        if crate::tasks::signal_ready() != 0 {
            if pid == 5 {
                static NEPE2: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                if NEPE2.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 100 {
                    crate::dprintln!("[ep5-eintr] pid={}", pid);
                }
            }
            return (-4i64) as u64; // EINTR
        }
    }
}
pub fn try_read(fd: usize, buf_ptr: *mut u8, count: usize) -> Option<u64> {
    if let Some(efd) = get_eventfd_state(fd as i32) {
        if count < 8 { return Some(EINVAL); }
        if !validate_user_write_range(buf_ptr as u64, 8) { return Some(EFAULT); }
        loop {
            let mut st = efd.lock();
            if st.counter == 0 {
                if st.nonblock { return Some(EAGAIN); }
                drop(st);
                crate::tasks::block_current_thread(PendingBlock::PipeWait);
                continue;
            }
            let val = if st.semaphore {
                st.counter -= 1;
                1u64
            } else {
                let v = st.counter;
                st.counter = 0;
                v
            };
            unsafe { core::ptr::write_unaligned(buf_ptr as *mut u64, val); }
            return Some(8);
        }
    }
    
    if let Some(sfd) = get_signalfd_state(fd as i32) {
        // Linux: the buffer must hold a whole number of 128-byte
        // signalfd_siginfo records, else EINVAL.
        if count % 128 != 0 { return Some(EINVAL); }
        if count == 0 { return Some(0); }
        if !validate_user_write_range(buf_ptr as u64, count) { return Some(EFAULT); }
        loop {
            let mut st = sfd.lock();
            if st.queue.is_empty() {
                if st.nonblock { return Some(EAGAIN); }
                drop(st);
                crate::tasks::block_current_thread(PendingBlock::PipeWait);
                continue;
            }
            let nrec = st.queue.len().min(count / 128);
            let mut recs = alloc::vec::Vec::with_capacity(nrec);
            for _ in 0..nrec {
                recs.push(st.queue.pop_front().expect("queue len checked"));
            }
            drop(st);
            // SAFETY: buf/range validated writable above for `count`
            // bytes and nrec*128 <= count; records are plain Copy data.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    recs.as_ptr() as *const u8,
                    buf_ptr,
                    nrec * 128,
                );
            }
            return Some((nrec * 128) as u64);
        }
    }

    if let Some(tfd) = get_timerfd_state(fd as i32) {
        if count < 8 { return Some(EINVAL); }
        if !validate_user_write_range(buf_ptr as u64, 8) { return Some(EFAULT); }
        loop {
            let mut st = tfd.lock();
            let now = monotonic_now_ns();
            st.update_expirations(now);
            if st.expirations == 0 {
                if st.nonblock { return Some(EAGAIN); }
                let deadline = if st.deadline_ns != 0 && st.deadline_ns > now {
                    let diff_ns = st.deadline_ns - now;
                    let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
                    ticks.saturating_add(diff_ns.saturating_add(999_999) / 1_000_000)
                } else {
                    u64::MAX
                };
                drop(st);
                crate::tasks::block_current_thread(PendingBlock::EpollWait { deadline });
                continue;
            }
            let exp = st.expirations;
            st.expirations = 0;
            unsafe { core::ptr::write_unaligned(buf_ptr as *mut u64, exp); }
            return Some(8);
        }
    }
    None
}

pub fn try_write(fd: usize, buf_ptr: *const u8, count: usize) -> Option<u64> {
    if let Some(efd) = get_eventfd_state(fd as i32) {
        if count < 8 { return Some(EINVAL); }
        if !validate_user_read_range(buf_ptr as u64, 8) { return Some(EFAULT); }
        let val = unsafe { core::ptr::read_unaligned(buf_ptr as *const u64) };
        if val == 0xFFFFFFFFFFFFFFFF { return Some(EINVAL); }
        let mut st = efd.lock();
        if st.counter.checked_add(val).is_none() || st.counter + val == 0xFFFFFFFFFFFFFFFF {
            if st.nonblock { return Some(EAGAIN); }
            return Some(EINVAL);
        }
        st.counter += val;
        st.edge_gen += 1;
        drop(st);
        wake_pipe_waiters();
        return Some(8);
    }
    None
}

pub fn check_poll_fd(_pid: u64, fd: i32, events: i16) -> Option<i16> {
    if let Some(efd) = get_eventfd_state(fd) {
        let st = efd.lock();
        let mut rev = 0i16;
        if (events & 0x001) != 0 && st.counter > 0 { rev |= 0x001; }
        if (events & 0x004) != 0 { rev |= 0x004; }
        return Some(rev);
    }
    if let Some(tfd) = get_timerfd_state(fd) {
        let mut st = tfd.lock();
        let now = monotonic_now_ns();
        st.update_expirations(now);
        let mut rev = 0i16;
        if (events & 0x001) != 0 && st.expirations > 0 { rev |= 0x001; }
        return Some(rev);
    }
    if let Some(ist) = get_inotify_state(fd) {
        let mut rev = 0i16;
        if (events & 0x001) != 0 && !ist.lock().queue.is_empty() { rev |= 0x001; }
        return Some(rev);
    }
    if let Some(sfd) = get_signalfd_state(fd) {
        let st = sfd.lock();
        let mut rev = 0i16;
        if (events & 0x001) != 0 && !st.queue.is_empty() { rev |= 0x001; }
        return Some(rev);
    }
    None
}

/// pidfd poll contract (Linux): readable iff the target process has
/// exited. "Exited" = absent from PROCESS_TABLE (reaped) or Zombie.
/// try_lock throughout: this runs inside readiness probes with an
/// OpenFile guard held, so contention reads as not-exited (the next
/// FD_ACTIVITY_GEN / pipe-waiter wake rescans; child exit bumps both).
/// Lives here rather than in fs/pidfd.rs because epoll.rs is this
/// unit's owned glob; the pidfd.rs header still claims poll is
/// unimplemented — stale doc, noted for its owner.
pub(crate) fn pidfd_exited(pid: u64) -> bool {
    let Some(table) = crate::tasks::PROCESS_TABLE.try_lock() else {
        return false;
    };
    match table.get(&pid) {
        None => true,
        Some(p) => match p.try_lock() {
            Some(g) => g.status == crate::tasks::ProcessStatus::Zombie,
            None => false,
        },
    }
}

pub fn is_timer_fd(fd: i32) -> bool {
    get_timerfd_state(fd).is_some()
}

pub const SFD_NONBLOCK: i32 = 0x800;
pub const SFD_CLOEXEC: i32 = 0x80000;

/// `signalfd(2)`/`signalfd4(2)`: create (fd == -1) or re-mask an
/// existing signalfd. `sigsetsize` must be the kernel sigset size (8)
/// or Linux returns EINVAL. Records are deposited at signal-generation
/// time by `tasks::signalfd_deposit` into every signalfd of the target
/// process whose mask includes the signo; `try_read` dequeues them.
///
/// Re-masking an existing fd (fd >= 0) follows Linux: the fd must be a
/// signalfd (else EINVAL), the new mask replaces the old one, pending
/// records are kept, and the same fd is returned. `flags` are ignored
/// on the update form (Linux only honors them at creation via
/// `signalfd4`; the fd's nonblock state is unchanged).
pub fn sys_signalfd(fd: i32, mask_ptr: u64, sigsetsize: usize, flags: i32) -> u64 {
    if sigsetsize != 8 {
        return EINVAL;
    }
    if flags & !(SFD_NONBLOCK | SFD_CLOEXEC) != 0 {
        return EINVAL;
    }
    if mask_ptr == 0 {
        return super::EFAULT;
    }
    if !validate_user_read_range(mask_ptr, 8) {
        return super::EFAULT;
    }
    // SAFETY: 8-byte kernel sigset at a validated-readable user range.
    // Linux do_signalfd4(): sigdelsetmask(&mask, sigmask(SIGKILL) |
    // sigmask(SIGSTOP)) -- KILL/STOP can never be reported through a
    // signalfd, so they are dropped at store time (create and re-mask alike).
    let mask = unsafe { core::ptr::read_unaligned(mask_ptr as *const u64) }
        & !crate::tasks::SIG_KILLSTOP_MASK;
    if fd == -1 {
        let state = Arc::new(SpinLock::new(SignalFdState {
            mask,
            queue: alloc::collections::VecDeque::new(),
            nonblock: (flags & SFD_NONBLOCK) != 0,
            edge_gen: 0,
        }));
        // flags as u64 carries O_NONBLOCK (0x800, == SFD_NONBLOCK) and
        // O_CLOEXEC (0x80000, == SFD_CLOEXEC) into OpenFile.flags, so
        // the fcntl-visible status flags stay in sync with the state.
        let (_pid, new_fd) = match alloc_fd_for_vnode(VNode::SignalFd(state), flags as u64) {
            Ok(res) => res,
            Err(e) => return e,
        };
        new_fd as u64
    } else if fd >= 0 {
        match get_signalfd_state(fd) {
            Some(state) => {
                state.lock().mask = mask;
                fd as u64
            }
            None => EINVAL,
        }
    } else {
        EBADF
    }
}

fn get_signalfd_state(fd: i32) -> Option<Arc<SpinLock<SignalFdState>>> {
    if fd < 0 {
        return None;
    }
    let thread = crate::tasks::current_thread()?;
    let vnode_arc = {
        let proc_tmp = thread.lock().process.clone();
        let p = proc_tmp.lock();
        p.files.lock().fd_table.get(fd as usize).cloned().flatten()?
    };
    let open_file = vnode_arc.try_lock()?;
    match &open_file.vnode {
        VNode::SignalFd(s) => Some(s.clone()),
        _ => None,
    }
}
