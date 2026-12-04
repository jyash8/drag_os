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
        .map(|t| t.process.lock().pid)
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
            // signals (Linux rejects them too).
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

