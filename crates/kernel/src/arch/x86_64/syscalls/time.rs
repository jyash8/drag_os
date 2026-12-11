use super::*;

pub(super) fn sys_gettimeofday(arg1: u64) -> u64 {
    let tv = arg1 as *mut u8;
    if !validate_user_write_range(tv as u64, 16) {
        return EFAULT;
    }
    let ns = crate::time::realtime_nanos();
    let sec = ns.div_euclid(1_000_000_000);
    let usec = ns.rem_euclid(1_000_000_000) / 1_000;
    let buf = unsafe { core::slice::from_raw_parts_mut(tv, 16) };
    crate::time::pack_timeval(buf, sec, usec);
    0
}

pub(super) fn sys_clock_gettime(clockid: i32, arg2: u64) -> u64 {
    let tp = arg2 as *mut u8;
    if !validate_user_write_range(tp as u64, 16) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts_mut(tp, 16) };
    match clockid {
        0 | 5 => {
            // CLOCK_REALTIME (0), CLOCK_REALTIME_COARSE (5)
            let ns = crate::time::realtime_nanos();
            let sec = ns.div_euclid(1_000_000_000);
            let nsec = ns.rem_euclid(1_000_000_000);
            crate::time::pack_timespec(buf, sec, nsec);
            0
        }
        1 | 4 | 6 | 7 => {
            // CLOCK_MONOTONIC (1), CLOCK_MONOTONIC_RAW (4), CLOCK_MONOTONIC_COARSE (6), CLOCK_BOOTTIME (7)
            let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed);
            let ns = crate::time::monotonic_nanos(ticks) as i64;
            let sec = ns.div_euclid(1_000_000_000);
            let nsec = ns.rem_euclid(1_000_000_000);
            crate::time::pack_timespec(buf, sec, nsec);
            0
        }
        _ => EINVAL,
    }
}

// ---------------------------------------------------------------------------
// POSIX per-process timers (222-226)
// ---------------------------------------------------------------------------

/// Kernel-side `struct sigevent` prefix (x86-64): 8-byte `sigev_value`,
/// then `sigev_signo` and `sigev_notify` (each 4 bytes), then the
/// `sigev_notify_thread_id`/`sigev_pid` union member. Only the prefix is read;
/// the trailing padding is irrelevant to us.
#[repr(C)]
#[derive(Clone, Copy)]
struct Sigevent {
    sigev_value: u64,
    sigev_signo: i32,
    sigev_notify: i32,
    _sigev_un: u64,
}

const TIMER_ABSTIME: i32 = 1;
const SIGEV_SIGNAL: i32 = 0;
/// `SIGEV_THREAD_ID`: like SIGEV_SIGNAL in the kernel; the glibc `SIGEV_THREAD`
/// value (2) is a *libc* implementation detail and is rejected here.
const SIGEV_THREAD_ID: i32 = 4;

fn current_pid() -> u64 {
    crate::tasks::current_thread()
        .map(|t| { let proc = t.lock().process.clone(); proc.lock().pid })
        .unwrap_or(0)
}

/// Convert a `struct timespec` into non-negative nanoseconds, rejecting the
/// malformed values Linux rejects (`tv_nsec` outside `[0, 1e9)`).
fn timespec_to_ns(ts: epoll::Timespec) -> Option<u64> {
    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return None;
    }
    (ts.tv_sec as u64)
        .checked_mul(1_000_000_000)?
        .checked_add(ts.tv_nsec as u64)
}

fn ns_to_timespec(ns: u64) -> epoll::Timespec {
    epoll::Timespec {
        tv_sec: (ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as i64,
    }
}

pub(super) fn sys_timer_create(clockid: i32, sevp: *const u8, timer_id: *mut i32) -> u64 {
    if timer_id.is_null() || !validate_user_write_range(timer_id as u64, 4) {
        return EFAULT;
    }
    // The clocks clock_gettime(2) serves. PROCESS/THREAD_CPUTIME have no
    // backing here and are rejected rather than silently acting like MONOTONIC.
    if !matches!(clockid, 0 | 1 | 4 | 5 | 6 | 7) {
        return EINVAL;
    }
    // POSIX: a NULL sigevent means SIGEV_SIGNAL with SIGALRM.
    let (signo, notify, value) = if sevp.is_null() {
        (SIGALRM, SIGEV_SIGNAL, 0u64)
    } else {
        if !validate_user_read_range(sevp as u64, core::mem::size_of::<Sigevent>()) {
            return EFAULT;
        }
        let se = unsafe { &*(sevp as *const Sigevent) };
        (se.sigev_signo, se.sigev_notify, se.sigev_value)
    };
    match notify {
        SIGEV_SIGNAL | SIGEV_THREAD_ID => {
            // SIGKILL/SIGSTOP cannot be caught, so they are not valid sigevent
            // signals (Linux rejects them too). The 1..=31 bound is a hard
            // kernel limit, not just a pending-mask limit: delivery indexes
            // `Process.sigactions` ([SigAction; 32], tasks.rs) by signo-1 at
            // several sites, and sys_rt_sigaction caps at 31 — accepting an
            // RT signo (32..=64) here would panic OOB on first expiry.
            // Widening needs a coordinated sigactions-ring widening in
            // tasks.rs/sig.rs/signal.rs; until then EINVAL is the clean
            // failure (documented deviation from Linux, which accepts
            // SIGRTMIN..SIGRTMAX timer signals).
            if signo < 1 || signo > 31 || signo == 9 || signo == 19 {
                return EINVAL;
            }
        }
        crate::time::SIGEV_NONE => {} // signo ignored
        _ => return EINVAL,
    }
    let id = crate::time::posix_timer_create(current_pid(), clockid, notify, signo, value);
    unsafe { core::ptr::write_unaligned(timer_id, id) };
    0
}

pub(super) fn sys_timer_settime(
    timer_id: i32,
    flags: i32,
    new_value: *const epoll::Itimerspec,
    old_value: *mut epoll::Itimerspec,
) -> u64 {
    if new_value.is_null()
        || !validate_user_read_range(new_value as u64, core::mem::size_of::<epoll::Itimerspec>())
    {
        return EFAULT;
    }
    if !old_value.is_null()
        && !validate_user_write_range(old_value as u64, core::mem::size_of::<epoll::Itimerspec>())
    {
        return EFAULT;
    }
    if flags & !TIMER_ABSTIME != 0 {
        return EINVAL;
    }
    let spec = unsafe { *new_value };
    let value_ns = match timespec_to_ns(spec.it_value) {
        Some(v) => v,
        None => return EINVAL,
    };
    let interval_ns = match timespec_to_ns(spec.it_interval) {
        Some(v) => v,
        None => return EINVAL,
    };
    match crate::time::posix_timer_arm(
        current_pid(),
        timer_id,
        flags & TIMER_ABSTIME != 0,
        value_ns,
        interval_ns,
    ) {
        Some((old_remaining_ns, old_interval_ns)) => {
            if !old_value.is_null() {
                let out = epoll::Itimerspec {
                    it_interval: ns_to_timespec(old_interval_ns),
                    it_value: ns_to_timespec(old_remaining_ns),
                };
                unsafe { core::ptr::write_unaligned(old_value, out) };
            }
            0
        }
        None => EINVAL,
    }
}

pub(super) fn sys_timer_gettime(timer_id: i32, curr_value: *mut epoll::Itimerspec) -> u64 {
    if curr_value.is_null()
        || !validate_user_write_range(curr_value as u64, core::mem::size_of::<epoll::Itimerspec>())
    {
        return EFAULT;
    }
    match crate::time::posix_timer_get(current_pid(), timer_id) {
        Some((remaining_ns, interval_ns)) => {
            let out = epoll::Itimerspec {
                it_interval: ns_to_timespec(interval_ns),
                it_value: ns_to_timespec(remaining_ns),
            };
            unsafe { core::ptr::write_unaligned(curr_value, out) };
            0
        }
        None => EINVAL,
    }
}

pub(super) fn sys_timer_getoverrun(timer_id: i32) -> u64 {
    match crate::time::posix_timer_getoverrun(current_pid(), timer_id) {
        Some(n) => n as u64,
        None => EINVAL,
    }
}

pub(super) fn sys_timer_delete(timer_id: i32) -> u64 {
    if crate::time::posix_timer_delete(current_pid(), timer_id) {
        0
    } else {
        EINVAL
    }
}

// ---------------------------------------------------------------------------
// Wall-clock setting (227 clock_settime, 164 settimeofday, 201 time)
// ---------------------------------------------------------------------------

/// `clock_settime(2)`: set CLOCK_REALTIME (0) / CLOCK_REALTIME_COARSE (5).
/// Requires privilege (effective uid 0), like Linux's CAP_SYS_TIME check.
pub(super) fn sys_clock_settime(clockid: i32, tp: u64) -> u64 {
    if clockid != 0 && clockid != 5 {
        return EINVAL;
    }
    let uid = crate::fs::perm::current_creds().map(|c| c.uid).unwrap_or(u32::MAX);
    if uid != 0 {
        return EPERM;
    }
    if !validate_user_read_range(tp, 16) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts(tp as *const u8, 16) };
    let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(buf[8..16].try_into().unwrap());
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return EINVAL;
    }
    let ns = sec
        .checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(nsec))
        .unwrap_or(i64::MAX);
    crate::time::set_realtime_nanos(ns);
    0
}

/// `settimeofday(2)`: legacy timeval form of clock_settime. The timezone
/// argument is accepted and ignored (we have no DST database).
pub(super) fn sys_settimeofday(tv: u64, _tz: u64) -> u64 {
    let uid = crate::fs::perm::current_creds().map(|c| c.uid).unwrap_or(u32::MAX);
    if uid != 0 {
        return EPERM;
    }
    if !validate_user_read_range(tv, 16) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts(tv as *const u8, 16) };
    let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap());
    let usec = i64::from_ne_bytes(buf[8..16].try_into().unwrap());
    if sec < 0 || !(0..1_000_000).contains(&usec) {
        return EINVAL;
    }
    let ns = sec
        .checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(usec * 1_000))
        .unwrap_or(i64::MAX);
    crate::time::set_realtime_nanos(ns);
    0
}

/// `time(2)`: wall-clock seconds since the epoch; optionally stored via `tloc`.
pub(super) fn sys_time(tloc: u64) -> u64 {
    let sec = crate::time::realtime_nanos().div_euclid(1_000_000_000);
    if tloc != 0 {
        if !validate_user_write_range(tloc, 8) {
            return EFAULT;
        }
        let buf = unsafe { core::slice::from_raw_parts_mut(tloc as *mut u8, 8) };
        buf.copy_from_slice(&sec.to_ne_bytes());
    }
    sec as u64
}

// ---------------------------------------------------------------------------
// Legacy interval timers (36 getitimer, 37 alarm, 38 setitimer)
// ---------------------------------------------------------------------------
//
// Backed by the POSIX per-process timer registry above: each (pid, which)
// owns one registry timer. ITIMER_REAL is a true wall-clock (realtime tick
// domain) timer delivering SIGALRM; ITIMER_VIRTUAL/PROF are armed on the
// tick clock and deliver SIGVTALRM/SIGPROF — DragOS does not track
// per-process CPU time, so those two fire on elapsed ticks rather than CPU
// consumption (the signal and interval semantics are otherwise exact).

/// (pid, which) -> POSIX timer id allocated for the legacy itimer.
static ITIMER_IDS: crate::arch::sync::spinlock::SpinLock<alloc::vec::Vec<(u64, i32, i32)>> =
    crate::arch::sync::spinlock::SpinLock::named("ITIMER_IDS", alloc::vec::Vec::new());

fn itimer_clockid_signo(which: i32) -> Option<(i32, i32)> {
    match which {
        0 => Some((0, 14)), // ITIMER_REAL -> SIGALRM
        1 => Some((1, 26)), // ITIMER_VIRTUAL -> SIGVTALRM
        2 => Some((1, 27)), // ITIMER_PROF -> SIGPROF
        _ => None,
    }
}

fn itimer_id(pid: u64, which: i32) -> i32 {
    let (clockid, signo) = itimer_clockid_signo(which).unwrap();
    let mut ids = ITIMER_IDS.lock();
    if let Some(&(_, _, id)) = ids.iter().find(|&&(p, w, _)| p == pid && w == which) {
        return id;
    }
    let id = crate::time::posix_timer_create(pid, clockid, SIGEV_SIGNAL, signo, 0);
    ids.push((pid, which, id));
    id
}

fn itimer_get(pid: u64, which: i32) -> (u64, u64) {
    let id = itimer_id(pid, which);
    crate::time::posix_timer_get(pid, id).unwrap_or((0, 0))
}

fn write_itimer(ptr: u64, remaining_ns: u64, interval_ns: u64) -> u64 {
    if ptr == 0 {
        return 0;
    }
    if !validate_user_write_range(ptr, 32) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts_mut(ptr as *mut u8, 32) };
    // struct itimerval (32 bytes): it_interval (timeval), then it_value.
    crate::time::pack_timeval(
        &mut buf[0..16],
        (interval_ns / 1_000_000_000) as i64,
        ((interval_ns % 1_000_000_000) / 1_000) as i64,
    );
    crate::time::pack_timeval(
        &mut buf[16..32],
        (remaining_ns / 1_000_000_000) as i64,
        ((remaining_ns % 1_000_000_000) / 1_000) as i64,
    );
    0
}

pub(super) fn sys_setitimer(which: i32, new_ptr: u64, old_ptr: u64) -> u64 {
    if itimer_clockid_signo(which).is_none() {
        return EINVAL;
    }
    if new_ptr != 0 && !validate_user_read_range(new_ptr, 32) {
        return EFAULT;
    }
    if old_ptr != 0 && !validate_user_write_range(old_ptr, 32) {
        return EFAULT;
    }
    let pid = current_pid();
    let id = itimer_id(pid, which);
    let (old_remaining, old_interval) = crate::time::posix_timer_get(pid, id).unwrap_or((0, 0));
    if old_ptr != 0 {
        let r = write_itimer(old_ptr, old_remaining, old_interval);
        if r != 0 {
            return r;
        }
    }
    if new_ptr != 0 {
        // struct itimerval is 32 bytes: it_interval (timeval), it_value (timeval).
        let buf = unsafe { core::slice::from_raw_parts(new_ptr as *const u8, 32) };
        let rd = |o: usize| i64::from_ne_bytes(buf[o..o + 8].try_into().unwrap());
        let conv = |sec: i64, usec: i64| -> Option<u64> {
            if sec < 0 || !(0..1_000_000).contains(&usec) {
                return None;
            }
            Some((sec as u64).checked_mul(1_000_000_000)?.checked_add((usec as u64) * 1_000)?)
        };
        let (Some(interval_ns), Some(value_ns)) =
            (conv(rd(0), rd(8)), conv(rd(16), rd(24)))
        else {
            return EINVAL;
        };
        if crate::time::posix_timer_arm(pid, id, false, value_ns, interval_ns).is_none() {
            return EINVAL;
        }
    }
    0
}

pub(super) fn sys_getitimer(which: i32, cur_ptr: u64) -> u64 {
    if itimer_clockid_signo(which).is_none() {
        return EINVAL;
    }
    if cur_ptr == 0 || !validate_user_write_range(cur_ptr, 32) {
        return EFAULT;
    }
    let (remaining, interval) = itimer_get(current_pid(), which);
    write_itimer(cur_ptr, remaining, interval)
}

/// `alarm(2)`: schedule SIGALRM in `secs` seconds, return seconds remaining
/// on any previous alarm (rounded up, 0 if none was pending).
pub(super) fn sys_alarm(secs: u32) -> u64 {
    let pid = current_pid();
    let id = itimer_id(pid, 0);
    let (remaining_ns, _) = crate::time::posix_timer_get(pid, id).unwrap_or((0, 0));
    let value_ns = (secs as u64).saturating_mul(1_000_000_000);
    if crate::time::posix_timer_arm(pid, id, false, value_ns, 0).is_none() {
        return EINVAL;
    }
    ((remaining_ns + 999_999_999) / 1_000_000_000)
}

pub(super) fn sys_clock_getres(clockid: i32, arg2: u64) -> u64 {
    let tp = arg2 as *mut u8;
    if (tp as u64) != 0 && !validate_user_write_range(tp as u64, 16) {
        return EFAULT;
    }
    if (tp as u64) != 0 {
        let buf = unsafe { core::slice::from_raw_parts_mut(tp, 16) };
        match clockid {
            0 | 1 | 4 | 5 | 6 | 7 => {
                crate::time::pack_timespec(buf, 0, 1_000_000);
                0
            }
            _ => EINVAL,
        }
    } else {
        0
    }
}

