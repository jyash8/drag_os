use super::*;

/// `struct timezone` (x86-64): `{ int tz_minuteswest; int tz_dsttime; }`, the
/// legacy ABI state Linux keeps in the global `sys_tz`. DragOS's clock policy
/// is UTC: the RTC and `crate::time::realtime_nanos` are UTC, there is no
/// local-time clock and no DST database, so the default is {0, 0} -- exactly
/// what a default Linux boot reports. `settimeofday(2)` may update it (like
/// Linux's `sys_tz`); only `gettimeofday(2)` reads it back.
static SYS_TZ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Linux's do_sys_settimeofday64 rejects a `tz_minuteswest` outside +-15 h.
const TZ_MAX_MINUTESWEST: i32 = 15 * 60;

fn load_sys_tz() -> (i32, i32) {
    let v = SYS_TZ.load(core::sync::atomic::Ordering::Relaxed);
    (v as u32 as i32, (v >> 32) as u32 as i32)
}

fn store_sys_tz(minuteswest: i32, dsttime: i32) {
    let v = (minuteswest as u32 as u64) | ((dsttime as u32 as u64) << 32);
    SYS_TZ.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// gettimeofday(2) body: `tv` and `tz` are each optional (NULL is a no-op,
/// not EFAULT), and `tv` is written before `tz` so a failing `tz` leaves a
/// filled `tv`, exactly like Linux's SYSCALL_DEFINE2(gettimeofday).
fn gettimeofday_impl(tv: u64, tz: u64) -> u64 {
    if tv != 0 {
        if !validate_user_write_range(tv, 16) {
            return EFAULT;
        }
        let ns = crate::time::realtime_nanos_precise();
        let sec = ns.div_euclid(1_000_000_000);
        let usec = ns.rem_euclid(1_000_000_000) / 1_000;
        let buf = unsafe { core::slice::from_raw_parts_mut(tv as *mut u8, 16) };
        crate::time::pack_timeval(buf, sec, usec);
    }
    if tz != 0 {
        if !validate_user_write_range(tz, 8) {
            return EFAULT;
        }
        let (minuteswest, dsttime) = load_sys_tz();
        let buf = unsafe { core::slice::from_raw_parts_mut(tz as *mut u8, 8) };
        buf[0..4].copy_from_slice(&minuteswest.to_ne_bytes());
        buf[4..8].copy_from_slice(&dsttime.to_ne_bytes());
    }
    0
}

pub(super) fn sys_gettimeofday(arg1: u64, arg2: u64) -> u64 {
    gettimeofday_impl(arg1, arg2)
}

/// Pack nanoseconds into a user `struct timespec` (16 bytes, already
/// validated writable). Negative values (pre-RTC CLOCK_REALTIME) keep
/// Euclidean sec/nsec like the old tick path.
fn store_timespec(buf: &mut [u8], ns: i64) {
    let sec = ns.div_euclid(1_000_000_000);
    let nsec = ns.rem_euclid(1_000_000_000);
    crate::time::pack_timespec(buf, sec, nsec);
}

pub(super) fn sys_clock_gettime(clockid: i32, arg2: u64) -> u64 {
    let tp = arg2 as *mut u8;
    if !validate_user_write_range(tp as u64, 16) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts_mut(tp, 16) };
    match clockid {
        // CLOCK_REALTIME: sub-tick TSC resolution.
        0 => {
            store_timespec(buf, crate::time::realtime_nanos_precise());
            0
        }
        // CLOCK_REALTIME_COARSE stays at tick (jiffies) granularity, like Linux.
        5 => {
            store_timespec(buf, crate::time::realtime_nanos());
            0
        }
        // CLOCK_MONOTONIC (1), CLOCK_MONOTONIC_RAW (4), CLOCK_BOOTTIME (7):
        // TSC-interpolated monotonic time (no suspend, so BOOTTIME == MONOTONIC).
        1 | 4 | 7 => {
            store_timespec(buf, crate::time::monotonic_nanos_precise() as i64);
            0
        }
        // CLOCK_MONOTONIC_COARSE: tick granularity (Linux: jiffies).
        6 => {
            let ticks = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed);
            store_timespec(buf, crate::time::monotonic_nanos(ticks) as i64);
            0
        }
        // CLOCK_PROCESS_CPUTIME_ID (2), CLOCK_THREAD_CPUTIME_ID (3).
        2 => {
            store_timespec(buf, crate::time::process_cpu_nanos() as i64);
            0
        }
        3 => {
            store_timespec(buf, crate::time::thread_cpu_nanos() as i64);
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
    // The clocks this registry can expire: it is driven by the tick clock, so
    // PROCESS/THREAD_CPUTIME (served by clock_gettime, but not expirable on a
    // CPU-time basis here) are rejected rather than silently acting like
    // MONOTONIC.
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
            // signals (Linux rejects them too). Every other signal 1..=_NSIG
            // is accepted: the disposition table has a slot for RT signals
            // (32..=64) and the timer delivery path shifts by signo-1.
            if signo < 1 || signo > crate::tasks::NSIG || signo == 9 || signo == 19 {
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

/// `clock_settime(2)`: set CLOCK_REALTIME (0). Requires privilege
/// (effective uid 0), like Linux's CAP_SYS_TIME check. CLOCK_REALTIME_COARSE
/// (5) is *not* settable in Linux (host probe: EINVAL), and CLOCK_TAI (11)
/// has no TAI clock here, so only 0 remains.
pub(super) fn sys_clock_settime(clockid: i32, tp: u64) -> u64 {
    if clockid != 0 {
        return EINVAL;
    }
    // Linux order (clock_settime -> get_timespec64 -> do_clock_settime):
    // EFAULT/EINVAL for the timespec come before the CAP_SYS_TIME EPERM.
    if !validate_user_read_range(tp, 16) {
        return EFAULT;
    }
    let buf = unsafe { core::slice::from_raw_parts(tp as *const u8, 16) };
    let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(buf[8..16].try_into().unwrap());
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return EINVAL;
    }
    let uid = crate::fs::perm::current_creds().map(|c| c.uid).unwrap_or(u32::MAX);
    if uid != 0 {
        return EPERM;
    }
    let ns = sec
        .checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(nsec))
        .unwrap_or(i64::MAX);
    crate::time::set_realtime_nanos(ns);
    0
}

/// `settimeofday(2)`: the legacy timeval + timezone form of clock_settime.
/// Mirrors Linux kernel/time/time.c (`SYSCALL_DEFINE2(settimeofday)`) and
/// `do_sys_settimeofday64`: user copies first (EFAULT), then timeval
/// validation (EINVAL), then the CAP_SYS_TIME check (EPERM, modelled as
/// euid 0), then the +-15 h timezone range check (EINVAL), then updates.
/// `tv` and `tz` are each optional. Linux's "first time" clock warp (for an
/// RTC running local time) is not reproduced: our RTC and clock are UTC.
pub(super) fn sys_settimeofday(tv: u64, tz: u64) -> u64 {
    let mut new_time: Option<(i64, i64)> = None;
    if tv != 0 {
        if !validate_user_read_range(tv, 16) {
            return EFAULT;
        }
        let buf = unsafe { core::slice::from_raw_parts(tv as *const u8, 16) };
        let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap());
        let usec = i64::from_ne_bytes(buf[8..16].try_into().unwrap());
        // Linux: get_user() then `tv_nsec > USEC_PER_SEC || tv_nsec < 0` -> EINVAL.
        if usec > 1_000_000 || usec < 0 {
            return EINVAL;
        }
        new_time = Some((sec, usec));
    }
    let mut new_tz: Option<(i32, i32)> = None;
    if tz != 0 {
        if !validate_user_read_range(tz, 8) {
            return EFAULT;
        }
        let buf = unsafe { core::slice::from_raw_parts(tz as *const u8, 8) };
        new_tz = Some((
            i32::from_ne_bytes(buf[0..4].try_into().unwrap()),
            i32::from_ne_bytes(buf[4..8].try_into().unwrap()),
        ));
    }
    // do_sys_settimeofday64: timespec64_valid_settod on the timeval.
    let new_ns = match new_time {
        Some((sec, usec)) => {
            if sec < 0 || usec == 1_000_000 {
                return EINVAL;
            }
            Some(
                sec.checked_mul(1_000_000_000)
                    .and_then(|s| s.checked_add(usec * 1_000))
                    .unwrap_or(i64::MAX),
            )
        }
        None => None,
    };
    let uid = crate::fs::perm::current_creds().map(|c| c.uid).unwrap_or(u32::MAX);
    if uid != 0 {
        return EPERM;
    }
    if let Some((minuteswest, dsttime)) = new_tz {
        if !(-TZ_MAX_MINUTESWEST..=TZ_MAX_MINUTESWEST).contains(&minuteswest) {
            return EINVAL;
        }
        store_sys_tz(minuteswest, dsttime);
    }
    if let Some(ns) = new_ns {
        crate::time::set_realtime_nanos(ns);
    }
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
// tick clock and deliver SIGVTALRM/SIGPROF — the registry expires on elapsed
// ticks, not on CPU consumption (clock_gettime exposes CPU time, but the
// timer wheel is tick-driven), so those two fire on wall time rather than CPU
// time (the signal and interval semantics are otherwise exact).

/// (pid, which) -> POSIX timer id allocated for the legacy itimer.
static ITIMER_IDS: crate::sync::spinlock::SpinLock<alloc::vec::Vec<(u64, i32, i32)>> =
    crate::sync::spinlock::SpinLock::named("ITIMER_IDS", alloc::vec::Vec::new());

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
    // Linux validates the clock id before looking at `tp` (EINVAL even for
    // a NULL tp). Resolution mirrors what clock_gettime returns:
    //   REALTIME/MONOTONIC/MONOTONIC_RAW/BOOTTIME -> TSC-interpolated (1 ns);
    //   REALTIME_COARSE/MONOTONIC_COARSE          -> tick clock (1 ms);
    //   PROCESS/THREAD_CPUTIME                   -> 1 ms CPU-time accounting.
    let res_ns: i64 = match clockid {
        0 | 1 | 4 | 7 => 1,
        5 | 6 | 2 | 3 => 1_000_000,
        _ => return EINVAL,
    };
    if arg2 != 0 {
        if !validate_user_write_range(arg2, 16) {
            return EFAULT;
        }
        let buf = unsafe { core::slice::from_raw_parts_mut(arg2 as *mut u8, 16) };
        crate::time::pack_timespec(buf, 0, res_ns);
    }
    0
}

// ---------------------------------------------------------------------------
// Sleep (35 nanosleep, 230 clock_nanosleep)
// ---------------------------------------------------------------------------
//
// Both syscalls park on `PendingBlock::Sleep { deadline }` (FUTEX_WAIT_QUEUE);
// the per-tick sweep in `wake_expired_waiters` resumes a thread once
// `TICKS >= deadline`, and `wake_sleep_waiters_for_pid` resumes it early on a
// signal. The deadline is in timer ticks (1 tick = 1 ms on this kernel).
//
// `clock_nanosleep` semantics that this implements (Linux time/posix-timers.c):
//   - `clockid` selects the time base of `req` for TIMER_ABSTIME: only
//     CLOCK_REALTIME (0), CLOCK_MONOTONIC (1) and CLOCK_BOOTTIME (7) are valid
//     here; any other id is EINVAL (not silently treated as MONOTONIC).
//   - TIMER_ABSTIME: `req` is an absolute time; a deadline already in the past
//     returns 0 immediately without parking (the old code treated it as a
//     relative duration, so an absolute time in the past slept for the whole
//     epoch). `rem` is ignored, exactly like Linux.
//   - Without TIMER_ABSTIME the call is a relative sleep and `rem` receives
//     the unslept remainder on EINTR.
//   - CLOCK_REALTIME absolute sleeps are converted against the *current*
//     realtime base on every pass (and the park is chunked) so a concurrent
//     settimeofday()/clock_settime() cannot leave the sleeper parked against a
//     stale conversion of the deadline.
//
// The helpers are `pub(super)` so the dispatcher in syscalls/mod.rs can
// delegate to them (`sys_nanosleep`/`sys_clock_nanosleep` there are the old
// bodies and must be replaced by these).

const NSEC_PER_SEC: i64 = 1_000_000_000;

/// Longest single park for an absolute CLOCK_REALTIME sleep: the deadline is
/// recomputed against the current realtime base after each chunk so a wall
/// clock jump is noticed within this many ticks (1 s) instead of sleeping the
/// whole (stale) interval. Monotonic sleeps need no chunking: their deadline
/// is already in the tick domain.
const REALTIME_ABS_CHUNK_TICKS: u64 = 1_000;

fn ticks_now() -> u64 {
    crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64
}

/// Read a user `struct timespec` (16 bytes) as non-negative nanoseconds.
/// Rejects what Linux rejects: `tv_sec < 0` or `tv_nsec` outside `[0, 1e9)`
/// is EINVAL; an unreadable pointer is EFAULT.
fn read_timespec_ns(ptr: u64) -> Result<u64, u64> {
    let mut tsb = [0u8; 16];
    if crate::memory::uaccess::copy_from_user(&mut tsb, ptr).is_err() {
        return Err(EFAULT);
    }
    let sec = i64::from_ne_bytes(tsb[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(tsb[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= NSEC_PER_SEC {
        return Err(EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64))
}

/// Write `ns` as a user `struct timespec`; `ptr == 0` is a no-op.
fn write_timespec_ns(ptr: u64, ns: u64) -> u64 {
    if ptr == 0 {
        return 0;
    }
    if !validate_user_write_range(ptr, 16) {
        return EFAULT;
    }
    let mut tsb = [0u8; 16];
    crate::time::pack_timespec(
        &mut tsb,
        (ns / 1_000_000_000) as i64,
        (ns % 1_000_000_000) as i64,
    );
    if crate::memory::uaccess::copy_to_user(ptr, &tsb).is_err() {
        return EFAULT;
    }
    0
}

/// Nanoseconds elapsed on `clockid`'s time base (epoch-relative for
/// CLOCK_REALTIME, boot-relative otherwise).
fn clock_now_ns(clockid: i32) -> u64 {
    match clockid {
        0 => crate::time::realtime_nanos().max(0) as u64,
        _ => crate::time::monotonic_nanos(ticks_now() as usize) as u64,
    }
}

/// Relative nanoseconds -> absolute tick deadline (saturating; rounds up so a
/// sub-tick request still sleeps one tick instead of returning immediately).
fn deadline_from_ns(ns: u64) -> u64 {
    ticks_now().saturating_add(ns.saturating_add(999_999) / 1_000_000)
}

/// Sleep until `deadline` (relative form, `target_ns == None`) or until
/// `target_ns` is reached on `clockid`'s time base (absolute form).
/// Returns `Ok(())` once the wakeup time has passed, `Err(remaining_ns)` when
/// an unmasked signal interrupted the sleep first.
fn sleep_until(clockid: i32, target_ns: Option<u64>, deadline: u64) -> Result<(), u64> {
    loop {
        let now_ticks = ticks_now();
        // Recompute the deadline from the clock's *current* base on every
        // pass: for CLOCK_REALTIME this is what makes a settimeofday() during
        // the sleep take effect instead of converting the absolute time once.
        let park_deadline = match target_ns {
            Some(target) => {
                let now_ns = clock_now_ns(clockid);
                if target <= now_ns {
                    // Absolute deadline already in the past: return 0 now
                    // (Linux), never park against a negative delta.
                    return Ok(());
                }
                let dl =
                    now_ticks.saturating_add((target - now_ns).saturating_add(999_999) / 1_000_000);
                if clockid == 0 {
                    dl.min(now_ticks.saturating_add(REALTIME_ABS_CHUNK_TICKS))
                } else {
                    dl
                }
            }
            None => deadline,
        };
        if now_ticks >= park_deadline {
            return Ok(());
        }
        if crate::tasks::signal_ready() != 0 {
            return Err(park_deadline
                .saturating_sub(now_ticks)
                .saturating_mul(1_000_000));
        }
        crate::tasks::block_current_thread(crate::tasks::PendingBlock::Sleep {
            deadline: park_deadline,
        });
    }
}

pub(super) fn sys_nanosleep(req_ptr: u64, rem_ptr: u64) -> u64 {
    let req_ns = match read_timespec_ns(req_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if req_ns == 0 {
        return 0;
    }
    match sleep_until(1, None, deadline_from_ns(req_ns)) {
        Ok(()) => 0,
        Err(rem_ns) => {
            // `rem` is only touched when the sleep is interrupted (Linux
            // stores it in the restart block and writes it on EINTR); an
            // unwritable `rem` therefore only fails the interrupted call.
            let r = write_timespec_ns(rem_ptr, rem_ns);
            if r != 0 { r } else { EINTR }
        }
    }
}

pub(super) fn sys_clock_nanosleep(clockid: i32, flags: i32, req_ptr: u64, rem_ptr: u64) -> u64 {
    if flags & !TIMER_ABSTIME != 0 {
        return EINVAL;
    }
    // Linux clock_nanosleep accepts the hrtimer-backed clocks; anything else
    // (including MONOTONIC_RAW/COARSE) is EINVAL, never a silent MONOTONIC.
    if !matches!(clockid, 0 | 1 | 7) {
        return EINVAL;
    }
    let req_ns = match read_timespec_ns(req_ptr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if flags & TIMER_ABSTIME != 0 {
        // `rem` is ignored for the absolute form (Linux); the deadline is
        // already in `clockid`'s domain and a past one returns 0 at once.
        match sleep_until(clockid, Some(req_ns), u64::MAX) {
            Ok(()) => 0,
            Err(_) => EINTR,
        }
    } else {
        if req_ns == 0 {
            return 0;
        }
        match sleep_until(clockid, None, deadline_from_ns(req_ns)) {
            Ok(()) => 0,
            Err(rem_ns) => {
                let r = write_timespec_ns(rem_ptr, rem_ns);
                if r != 0 { r } else { EINTR }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Clock discipline: adjtimex (159) / clock_adjtime (305)
// ---------------------------------------------------------------------------
//
// Linux keeps a single NTP/clock-discipline state (kernel/time/ntp.c) behind
// these two calls; `clock_adjtime` is the clockid-addressed form. This kernel
// has no NTP PLL, so the state is a small explicit record in this file and the
// adjustments that can be applied to the real wall clock are applied:
//   - ADJ_SETOFFSET and ADJ_OFFSET step `CLOCK_REALTIME` by the requested
//     delta (Linux *slews* a plain ADJ_OFFSET; stepping is the documented
//     divergence -- the correction is real, its shape is not);
//   - ADJ_FREQUENCY stores the scaled-ppm frequency and applies the elapsed
//     correction on each later adjtimex call (a discrete PLL: between calls
//     the clock is uncorrected, which is the best a syscall-layer
//     implementation can do without touching the tick clock);
//   - ADJ_STATUS/ADJ_TAI/ADJ_MAXERROR/ADJ_ESTERROR/ADJ_TIMECONST/ADJ_TICK
//     update the reported state;
//   - every other field is reported back exactly as `get_ntp_data` does.
// Permission model follows clock_settime above: the setters need CAP_SYS_TIME,
// modelled as euid 0 (the tree's capability model has no CAP_SYS_TIME bit).

/// `struct timex` (linux/timex.h via `struct __kernel_timex`), x86-64:
/// 208 bytes. Field order and padding are ABI -- declare it exactly as the
/// uapi header does (modes, offset, freq, maxerror, esterror, status,
/// constant, precision, tolerance, time{sec,usec}, tick, ppsfreq, jitter,
/// shift, stabil, jitcnt, calcnt, errcnt, stbcnt, tai, 44 bytes pad).
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)] // padding fields exist only to pin the ABI layout
struct Timex {
    modes: u32,
    _pad0: u32,
    offset: i64,
    freq: i64,
    maxerror: i64,
    esterror: i64,
    status: i32,
    _pad1: i32,
    constant: i64,
    precision: i64,
    tolerance: i64,
    time_sec: i64,
    time_usec: i64,
    tick: i64,
    ppsfreq: i64,
    jitter: i64,
    shift: i32,
    _pad2: i32,
    stabil: i64,
    jitcnt: i64,
    calcnt: i64,
    errcnt: i64,
    stbcnt: i64,
    tai: i32,
    _pad3: [i32; 11],
}

const _: () = assert!(core::mem::size_of::<Timex>() == 208);

// Mode bits (linux/timex.h): the uapi ADJ_* values plus the kernel-internal
// ADJ_ADJTIME/ADJ_OFFSET_READONLY pair that encode the old adjtime() API.
const ADJ_OFFSET: u32 = 0x0001;
const ADJ_FREQUENCY: u32 = 0x0002;
const ADJ_MAXERROR: u32 = 0x0004;
const ADJ_ESTERROR: u32 = 0x0008;
const ADJ_STATUS: u32 = 0x0010;
const ADJ_TIMECONST: u32 = 0x0020;
const ADJ_TAI: u32 = 0x0080;
const ADJ_SETOFFSET: u32 = 0x0100;
#[allow(dead_code)]
const ADJ_MICRO: u32 = 0x1000;
const ADJ_NANO: u32 = 0x2000;
const ADJ_TICK: u32 = 0x4000;
/// ADJ_OFFSET_SINGLESHOT is ADJ_ADJTIME | ADJ_OFFSET; ADJ_OFFSET_SS_READ is
/// ADJ_ADJTIME | ADJ_OFFSET | ADJ_OFFSET_READONLY (== ADJ_NANO bit, reused).
const ADJ_ADJTIME: u32 = 0x8000;
const ADJ_OFFSET_READONLY: u32 = 0x2000;

// Status bits (STA_*, linux/timex.h). STA_RONLY are read-only report bits.
#[allow(dead_code)]
const STA_PLL: i32 = 0x0001;
#[allow(dead_code)]
const STA_FLL: i32 = 0x0008;
#[allow(dead_code)]
const STA_INS: i32 = 0x0010;
#[allow(dead_code)]
const STA_DEL: i32 = 0x0020;
const STA_UNSYNC: i32 = 0x0040;
const STA_NANO: i32 = 0x2000;
const STA_RONLY: i32 = 0x0100 | 0x0200 | 0x0400 | 0x0800 | 0x1000 | 0x2000 | 0x4000 | 0x8000;

// Clock states returned by adjtimex(2) (TIME_*), also the syscall result.
const TIME_OK: i32 = 0;
const TIME_ERROR: i32 = 5;

/// adjtimex(2) clamps `freq` to +-32768000 scaled ppm (500 ppm).
const MAXFREQ_CLAMP: i64 = 32_768_000;
const NTP_PHASE_LIMIT: i64 = 16_000_000; // 16 s in usec
const USER_HZ: i64 = 100;
const NSEC_PER_USEC: i64 = 1_000;
const PPM_SCALE: i64 = 1 << 16;

struct ClockAdj {
    status: i32,
    time_state: i32,
    freq: i64,
    offset: i64,
    maxerror: i64,
    esterror: i64,
    constant: i64,
    tolerance: i64,
    tick: i64,
    tai: i32,
    /// Tick at which `freq` was last folded into the wall clock.
    last_apply: u64,
}

static CLOCK_ADJ: SpinLock<ClockAdj> = SpinLock::named(
    "CLOCK_ADJ",
    ClockAdj {
        status: STA_UNSYNC,
        time_state: TIME_ERROR,
        freq: 0,
        offset: 0,
        maxerror: 0,
        esterror: 0,
        constant: 2,
        tolerance: 32_768_000, // 500 ppm in scaled-ppm units
        tick: 10_000,         // 10000 usec == USER_HZ 100
        tai: 0,
        last_apply: 0,
    },
);

fn clock_adj_now_ns() -> i64 {
    crate::time::realtime_nanos()
}

/// Fold the elapsed time since the last call at the stored frequency into the
/// wall clock (see the section comment: discrete application, not continuous).
fn apply_frequency(st: &mut ClockAdj) {
    let now = ticks_now();
    if st.last_apply == 0 {
        // First use: establish the reference tick without a correction.
        st.last_apply = now;
        return;
    }
    let elapsed_ms = now.saturating_sub(st.last_apply);
    st.last_apply = now;
    if st.freq == 0 || elapsed_ms == 0 {
        return;
    }
    // freq is scaled ppm (ppm << 16): correction_ns =
    // elapsed_ns * freq / (1e6 ppm * 2^16).
    let corr_ns = (elapsed_ms as i128)
        .saturating_mul(1_000_000)
        .saturating_mul(st.freq as i128)
        / (1_000_000i128 * PPM_SCALE as i128);
    if corr_ns != 0 {
        let now_ns = clock_adj_now_ns() as i128;
        crate::time::set_realtime_nanos((now_ns + corr_ns) as i64);
    }
}

fn step_clock_ns(delta_ns: i64) {
    let now = clock_adj_now_ns();
    crate::time::set_realtime_nanos(now.saturating_add(delta_ns));
}

/// `do_adjtimex` (kernel/time/ntp.c): validate, apply, then report the state.
/// Returns the TIME_* state (0..5) on success or a negative errno.
fn do_adjtimex(tx: &mut Timex) -> u64 {
    let modes = tx.modes;
    let privileged = {
        let uid = crate::fs::perm::current_creds().map(|c| c.uid).unwrap_or(u32::MAX);
        uid == 0
    };
    let mut st = CLOCK_ADJ.lock();

    // ---- Permission (ntp_validate_timex) ---------------------------------
    let is_setter = modes
        & (ADJ_OFFSET | ADJ_FREQUENCY | ADJ_MAXERROR | ADJ_ESTERROR | ADJ_STATUS
            | ADJ_TIMECONST | ADJ_TAI | ADJ_SETOFFSET | ADJ_TICK)
        != 0;
    if modes & ADJ_ADJTIME != 0 {
        // Old adjtime() API: the read-only form needs no privilege.
        if modes & ADJ_OFFSET != 0 && modes & ADJ_OFFSET_READONLY == 0 && !privileged {
            return EPERM;
        }
    } else if is_setter && !privileged {
        return EPERM;
    }

    // ---- Field validation (EINVAL before any mutation) -------------------
    // The man page (adjtimex(2)) documents that read-only status bits are
    // silently ignored, so they are masked out at apply time, not rejected.
    if modes & ADJ_TICK != 0
        && !(900_000 / USER_HZ..=1_100_000 / USER_HZ).contains(&tx.tick)
    {
        return EINVAL;
    }
    if modes & ADJ_MAXERROR != 0 && !(0..NTP_PHASE_LIMIT).contains(&tx.maxerror) {
        return EINVAL;
    }
    if modes & ADJ_ESTERROR != 0 && !(0..NTP_PHASE_LIMIT).contains(&tx.esterror) {
        return EINVAL;
    }
    if modes & ADJ_TIMECONST != 0 && tx.constant < 0 {
        return EINVAL;
    }
    let mut setoffset_ns: i64 = 0;
    if modes & ADJ_SETOFFSET != 0 {
        // txc->time.tv_usec < USEC_PER_SEC (and nonnegative), then scaled to
        // ns unless ADJ_NANO. tv_sec may be negative: time is the sum of the
        // two fields, only tv_usec must be normalized nonnegative.
        if tx.time_usec < 0 || tx.time_usec >= 1_000_000 {
            return EINVAL;
        }
        let usec_ns = if modes & ADJ_NANO != 0 {
            tx.time_usec
        } else {
            tx.time_usec.saturating_mul(NSEC_PER_USEC)
        };
        setoffset_ns = tx.time_sec.saturating_mul(1_000_000_000).saturating_add(usec_ns);
    }
    // adjtimex(2): ADJ_OFFSET and ADJ_FREQUENCY are clamped, not rejected.
    // The offset unit is ns in ADJ_NANO mode, usec otherwise.
    let offset_limit: i64 = if modes & ADJ_NANO != 0 {
        500_000_000
    } else {
        500_000
    };
    let offset = tx.offset.clamp(-offset_limit, offset_limit);
    let freq = tx.freq.clamp(-MAXFREQ_CLAMP, MAXFREQ_CLAMP);

    // ---- Apply -----------------------------------------------------------
    apply_frequency(&mut st);
    if modes & ADJ_ADJTIME != 0 {
        if modes & ADJ_OFFSET != 0 {
            if modes & ADJ_OFFSET_READONLY == 0 {
                let scale = if modes & ADJ_NANO != 0 { 1 } else { NSEC_PER_USEC };
                step_clock_ns(offset.saturating_mul(scale));
                st.offset = 0;
            }
        }
    } else {
        if modes & ADJ_SETOFFSET != 0 {
            step_clock_ns(setoffset_ns);
        }
        if modes & ADJ_OFFSET != 0 {
            let scale = if modes & ADJ_NANO != 0 { 1 } else { NSEC_PER_USEC };
            step_clock_ns(offset.saturating_mul(scale));
            // The correction was applied as a step, so the residual error
            // reported back is zero (Linux reports the un-slewed remainder).
            st.offset = 0;
        }
        if modes & ADJ_FREQUENCY != 0 {
            st.freq = freq;
        }
        if modes & ADJ_MAXERROR != 0 {
            st.maxerror = tx.maxerror;
        }
        if modes & ADJ_ESTERROR != 0 {
            st.esterror = tx.esterror;
        }
        if modes & ADJ_TIMECONST != 0 {
            // adjtimex(2): without STA_NANO the kernel adds 4 to the PLL
            // time constant (microsecond-resolution userspace value).
            st.constant = if st.status & STA_NANO != 0 {
                tx.constant
            } else {
                tx.constant.saturating_add(4)
            };
        }
        if modes & ADJ_TAI != 0 {
            // ADJ_TAI carries the TAI-UTC offset in `constant`, not `tai`
            // (the man page and ntp.c's process_adjtimex_modes agree).
            st.tai = tx.constant as i32;
        }
        if modes & ADJ_TICK != 0 {
            st.tick = tx.tick;
        }
    }
    if modes & ADJ_STATUS != 0 {
        st.status = (st.status & STA_RONLY) | (tx.status & !STA_RONLY);
        // No leap-second machinery exists: INS/DEL cannot be scheduled, and
        // the state is TIME_OK only while the clock is marked synchronized.
        st.time_state = if st.status & STA_UNSYNC != 0 {
            TIME_ERROR
        } else {
            TIME_OK
        };
    }
    if modes & ADJ_ADJTIME == 0 {
        // STA_NANO is set via ADJ_NANO and cleared via ADJ_MICRO (man page);
        // it selects the unit of `offset`, `time.tv_usec` and `jitter`.
        if modes & ADJ_NANO != 0 {
            st.status |= STA_NANO;
        } else if modes & ADJ_MICRO != 0 {
            st.status &= !STA_NANO;
        }
    }

    // ---- Report (get_ntp_data) -------------------------------------------
    let now_ns = clock_adj_now_ns();
    tx.modes = 0;
    tx.offset = st.offset;
    tx.freq = st.freq;
    tx.maxerror = st.maxerror;
    tx.esterror = st.esterror;
    tx.status = st.status;
    tx.constant = st.constant;
    tx.precision = 1; // usec
    tx.tolerance = st.tolerance;
    tx.time_sec = now_ns.div_euclid(1_000_000_000);
    tx.time_usec = if st.status & STA_NANO != 0 {
        now_ns.rem_euclid(1_000_000_000)
    } else {
        now_ns.rem_euclid(1_000_000_000).div_euclid(NSEC_PER_USEC)
    };
    tx.tick = st.tick;
    tx.ppsfreq = 0;
    tx.jitter = 0;
    tx.shift = 0;
    tx.stabil = 0;
    tx.jitcnt = 0;
    tx.calcnt = 0;
    tx.errcnt = 0;
    tx.stbcnt = 0;
    tx.tai = st.tai;
    let state = st.time_state;
    drop(st);
    state as u64
}

/// `adjtimex(2)` (159): `adjtimex(struct timex *txc)`.
pub(super) fn sys_adjtimex(tx_ptr: u64) -> u64 {
    if !validate_user_read_range(tx_ptr, core::mem::size_of::<Timex>()) {
        return EFAULT;
    }
    // SAFETY: the range was validated readable above; Timex is Copy with no
    // invalid bit patterns, and the read happens in syscall context on the
    // caller's address space (uaccess fixup is not involved for a direct
    // read, same as the other syscalls in this file).
    let mut tx = unsafe { core::ptr::read_unaligned(tx_ptr as *const Timex) };
    let r = do_adjtimex(&mut tx);
    if (r as i64) < 0 {
        return r;
    }
    if !validate_user_write_range(tx_ptr, core::mem::size_of::<Timex>()) {
        return EFAULT;
    }
    // SAFETY: validated writable above; same context as the read.
    unsafe { core::ptr::write_unaligned(tx_ptr as *mut Timex, tx) };
    r
}

/// `clock_adjtime(2)` (305): the clockid-addressed form. Only CLOCK_REALTIME
/// is adjustable; Linux's posix_clock_realtime_adj rejects other clocks with
/// EINVAL and an unknown clock id is EINVAL from clockid_to_kclock.
pub(super) fn sys_clock_adjtime(clockid: i32, tx_ptr: u64) -> u64 {
    if clockid == 0 {
        sys_adjtimex(tx_ptr)
    } else {
        EINVAL
    }
}
