/* LTP-derived time and timer probe -- ORIGINAL code modelling LTP semantics.
 *
 * Covers:
 *   clock_gettime   CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME,
 *                   invalid clockid -> EINVAL
 *   clock_getres    valid clocks (non-NULL and NULL res), invalid -> EINVAL
 *   monotonicity    non-decreasing CLOCK_MONOTONIC across iterations
 *   nanosleep       short sleep, zero sleep, invalid timespec -> EINVAL
 *   clock_nanosleep relative, TIMER_ABSTIME (monotonic, past, realtime),
 *                   invalid clockid / flags / nsec -> EINVAL
 *   gettimeofday    basic tv/tz, NULL args, agreement with CLOCK_REALTIME
 *   alarm           arm and cancel (remaining > 0, then 0)
 *   setitimer       ITIMER_REAL -> SIGALRM, getitimer readback, cancel,
 *                   invalid which / tv_usec -> EINVAL
 *   timer_*         POSIX timer_create/settime/gettime/delete via syscall
 *                   (SIGEV_SIGNAL -> SIGUSR1), double-delete & invalid EINVAL
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <signal.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>

static volatile sig_atomic_t g_sigalrm_count;
static volatile sig_atomic_t g_sigusr1_count;

static void on_sigalrm(int sig)
{
    (void)sig;
    g_sigalrm_count++;
}

static void on_sigusr1(int sig)
{
    (void)sig;
    g_sigusr1_count++;
}

static int64_t ts_to_ns(const struct timespec *ts)
{
    return (int64_t)ts->tv_sec * 1000000000LL + (int64_t)ts->tv_nsec;
}

static int ts_valid(const struct timespec *ts)
{
    return ts->tv_sec >= 0 && ts->tv_nsec >= 0 && ts->tv_nsec < 1000000000L;
}

static int ts_ge(const struct timespec *a, const struct timespec *b)
{
    if (a->tv_sec != b->tv_sec)
        return a->tv_sec > b->tv_sec;
    return a->tv_nsec >= b->tv_nsec;
}

static void ts_add_ms(struct timespec *ts, long ms)
{
    ts->tv_sec += ms / 1000;
    ts->tv_nsec += (ms % 1000) * 1000000L;
    if (ts->tv_nsec >= 1000000000L) {
        ts->tv_sec += 1;
        ts->tv_nsec -= 1000000000L;
    }
}

static int install_handler(int sig, void (*fn)(int))
{
    struct sigaction sa;

    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = fn;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0; /* no SA_RESTART so nanosleep returns EINTR promptly */
    return sigaction(sig, &sa, NULL);
}

static void wait_for_flag(volatile sig_atomic_t *flag, long max_ms)
{
    struct timespec start, now, nap;

    clock_gettime(CLOCK_MONOTONIC, &start);
    nap.tv_sec = 0;
    nap.tv_nsec = 5000000L; /* 5 ms slice */
    while (!*flag) {
        if (nanosleep(&nap, NULL) != 0 && errno == EINTR)
            continue;
        clock_gettime(CLOCK_MONOTONIC, &now);
        if ((ts_to_ns(&now) - ts_to_ns(&start)) / 1000000LL >= max_ms)
            break;
    }
}

/* Direct syscall wrappers avoid any -lrt link dependency and hit the kernel
 * ABI directly without libc pre-validation. */
static int sys_timer_create_raw(clockid_t clockid, struct sigevent *sevp,
                                int *timerid)
{
    return (int)syscall(SYS_timer_create, clockid, sevp, timerid);
}

static int sys_timer_settime_raw(int timerid, int flags,
                                 const struct itimerspec *new_value,
                                 struct itimerspec *old_value)
{
    return (int)syscall(SYS_timer_settime, timerid, flags, new_value,
                        old_value);
}

static int sys_timer_gettime_raw(int timerid, struct itimerspec *curr_value)
{
    return (int)syscall(SYS_timer_gettime, timerid, curr_value);
}

static int sys_timer_delete_raw(int timerid)
{
    return (int)syscall(SYS_timer_delete, timerid);
}

int main(void)
{
    struct timespec ts, t0, t1, res, req;
    struct timeval tv;
    struct timezone tz;
    struct itimerval itv, cur_itv;
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    /* ---- clock_gettime ---- */
    errno = 0;
    ok = clock_gettime(CLOCK_REALTIME, &ts) == 0 && ts_valid(&ts);
    ltp_check("CLOCK_GETTIME_REALTIME", ok);

    errno = 0;
    ok = clock_gettime(CLOCK_MONOTONIC, &ts) == 0 && ts_valid(&ts);
    ltp_check("CLOCK_GETTIME_MONOTONIC", ok);

    errno = 0;
    ok = clock_gettime(CLOCK_BOOTTIME, &ts) == 0 && ts_valid(&ts);
    ltp_check("CLOCK_GETTIME_BOOTTIME", ok);

    errno = 0;
    ok = clock_gettime((clockid_t)99, &ts) == -1 && errno == EINVAL;
    ltp_check("CLOCK_GETTIME_INVALID_EINVAL", ok);

    /* ---- clock_getres ---- */
    errno = 0;
    res.tv_sec = -1;
    res.tv_nsec = -1;
    ok = clock_getres(CLOCK_MONOTONIC, &res) == 0 && ts_valid(&res) &&
         (res.tv_sec > 0 || res.tv_nsec > 0);
    ltp_check("CLOCK_GETRES_MONOTONIC", ok);

    errno = 0;
    ok = clock_getres(CLOCK_REALTIME, NULL) == 0;
    ltp_check("CLOCK_GETRES_REALTIME_NULL", ok);

    errno = 0;
    ok = clock_getres((clockid_t)99, &res) == -1 && errno == EINVAL;
    if (ok) {
        errno = 0;
        ok = clock_getres((clockid_t)99, NULL) == -1 && errno == EINVAL;
    }
    ltp_check("CLOCK_GETRES_INVALID_EINVAL", ok);

    /* ---- CLOCK_MONOTONIC monotonicity across iterations ---- */
    errno = 0;
    ok = clock_gettime(CLOCK_MONOTONIC, &t0) == 0;
    for (int i = 0; ok && i < 256; i++) {
        if (clock_gettime(CLOCK_MONOTONIC, &t1) != 0 || !ts_ge(&t1, &t0)) {
            ok = 0;
            break;
        }
        t0 = t1;
    }
    ltp_check("CLOCK_MONOTONIC_NONDECREASING", ok);

    /* ---- nanosleep ---- */
    req.tv_sec = 0;
    req.tv_nsec = 20000000L; /* 20 ms */
    errno = 0;
    ok = clock_gettime(CLOCK_MONOTONIC, &t0) == 0 &&
         nanosleep(&req, NULL) == 0 &&
         clock_gettime(CLOCK_MONOTONIC, &t1) == 0 &&
         (ts_to_ns(&t1) - ts_to_ns(&t0)) >= 10000000LL;
    ltp_check("NANOSLEEP_SHORT", ok);

    req.tv_sec = 0;
    req.tv_nsec = 0;
    errno = 0;
    ok = nanosleep(&req, NULL) == 0;
    ltp_check("NANOSLEEP_ZERO", ok);

    req.tv_sec = 0;
    req.tv_nsec = 1000000000L;
    errno = 0;
    ok = nanosleep(&req, NULL) == -1 && errno == EINVAL;
    if (ok) {
        req.tv_sec = 0;
        req.tv_nsec = -1L;
        errno = 0;
        ok = nanosleep(&req, NULL) == -1 && errno == EINVAL;
    }
    if (ok) {
        req.tv_sec = -1;
        req.tv_nsec = 0;
        errno = 0;
        ok = nanosleep(&req, NULL) == -1 && errno == EINVAL;
    }
    ltp_check("NANOSLEEP_INVALID_EINVAL", ok);

    /* ---- clock_nanosleep (returns positive error number directly) ---- */
    req.tv_sec = 0;
    req.tv_nsec = 20000000L; /* 20 ms */
    {
        int r1, r2, r3, r4;

        ok = clock_gettime(CLOCK_MONOTONIC, &t0) == 0 &&
             clock_nanosleep(CLOCK_MONOTONIC, 0, &req, NULL) == 0 &&
             clock_gettime(CLOCK_MONOTONIC, &t1) == 0 &&
             (ts_to_ns(&t1) - ts_to_ns(&t0)) >= 10000000LL;
        ltp_check("CLOCK_NANOSLEEP_REL", ok);

        /* TIMER_ABSTIME future on CLOCK_MONOTONIC */
        ok = clock_gettime(CLOCK_MONOTONIC, &t0) == 0;
        if (ok) {
            req = t0;
            ts_add_ms(&req, 20);
            ok = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &req, NULL) == 0 &&
                 clock_gettime(CLOCK_MONOTONIC, &t1) == 0 &&
                 (ts_to_ns(&t1) - ts_to_ns(&t0)) >= 10000000LL;
        }
        ltp_check("CLOCK_NANOSLEEP_ABSTIME_MONO", ok);

        /* TIMER_ABSTIME in the past returns 0 immediately */
        req.tv_sec = 0;
        req.tv_nsec = 1000000L;
        ok = clock_gettime(CLOCK_MONOTONIC, &t0) == 0 &&
             clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &req, NULL) == 0 &&
             clock_gettime(CLOCK_MONOTONIC, &t1) == 0 &&
             (ts_to_ns(&t1) - ts_to_ns(&t0)) < 500000000LL;
        ltp_check("CLOCK_NANOSLEEP_ABSTIME_PAST", ok);

        /* TIMER_ABSTIME future on CLOCK_REALTIME */
        ok = clock_gettime(CLOCK_REALTIME, &t0) == 0;
        if (ok) {
            req = t0;
            ts_add_ms(&req, 20);
            ok = clock_nanosleep(CLOCK_REALTIME, TIMER_ABSTIME, &req, NULL) == 0 &&
                 clock_gettime(CLOCK_REALTIME, &t1) == 0 &&
                 (ts_to_ns(&t1) - ts_to_ns(&t0)) >= 10000000LL;
        }
        ltp_check("CLOCK_NANOSLEEP_ABSTIME_REALTIME", ok);

        /* Invalid clockid, flags, and nsec */
        req.tv_sec = 0;
        req.tv_nsec = 1000000L;
        r1 = clock_nanosleep((clockid_t)99, 0, &req, NULL);
        r2 = clock_nanosleep(CLOCK_MONOTONIC_RAW, 0, &req, NULL);
        r3 = clock_nanosleep(CLOCK_MONOTONIC, 0x2, &req, NULL);
        req.tv_nsec = 1000000000L;
        r4 = clock_nanosleep(CLOCK_MONOTONIC, 0, &req, NULL);
        errno = r1 != EINVAL ? r1 : (r2 != EINVAL ? r2 : (r3 != EINVAL ? r3 : r4));
        ok = r1 == EINVAL && r2 == EINVAL && r3 == EINVAL && r4 == EINVAL;
        ltp_check("CLOCK_NANOSLEEP_INVALID_EINVAL", ok);
    }

    /* ---- gettimeofday ---- */
    memset(&tz, 0, sizeof(tz));
    errno = 0;
    ok = gettimeofday(&tv, &tz) == 0 &&
         clock_gettime(CLOCK_REALTIME, &ts) == 0 &&
         tv.tv_sec >= 0 && tv.tv_usec >= 0 && tv.tv_usec < 1000000L;
    if (ok) {
        long long diff = (long long)tv.tv_sec - (long long)ts.tv_sec;
        if (diff < 0)
            diff = -diff;
        ok = diff <= 2;
    }
    if (ok) {
        errno = 0;
        ok = syscall(SYS_gettimeofday, 0L, 0L) == 0;
    }
    ltp_check("GETTIMEOFDAY_BASIC", ok);

    /* ---- alarm arm & cancel (note: shares ITIMER_REAL with watchdog) ---- */
    {
        unsigned int prev, rem, after;

        alarm(0); /* clear watchdog while testing alarm() */
        prev = alarm(5);
        rem = alarm(0);
        after = alarm(0);
        ok = prev == 0 && rem >= 1 && rem <= 5 && after == 0;
        ltp_check("ALARM_SET_AND_CANCEL", ok);
    }

    /* ---- setitimer / getitimer (ITIMER_REAL -> SIGALRM) ---- */
    g_sigalrm_count = 0;
    ok = install_handler(SIGALRM, on_sigalrm) == 0;
    if (ok) {
        memset(&itv, 0, sizeof(itv));
        itv.it_value.tv_usec = 30000; /* 30 ms one-shot */
        errno = 0;
        ok = setitimer(ITIMER_REAL, &itv, NULL) == 0;
        if (ok) {
            memset(&cur_itv, 0, sizeof(cur_itv));
            errno = 0;
            ok = getitimer(ITIMER_REAL, &cur_itv) == 0 &&
                 (cur_itv.it_value.tv_sec > 0 ||
                  cur_itv.it_value.tv_usec > 0 ||
                  g_sigalrm_count > 0);
        }
        if (ok) {
            wait_for_flag(&g_sigalrm_count, 250);
            ok = g_sigalrm_count == 1;
        }
    }
    ltp_check("SETITIMER_REAL_SIGALRM", ok);

    /* Cancel armed ITIMER_REAL */
    g_sigalrm_count = 0;
    memset(&itv, 0, sizeof(itv));
    itv.it_value.tv_sec = 5;
    errno = 0;
    ok = setitimer(ITIMER_REAL, &itv, NULL) == 0;
    if (ok) {
        memset(&itv, 0, sizeof(itv));
        errno = 0;
        ok = setitimer(ITIMER_REAL, &itv, &cur_itv) == 0 &&
             (cur_itv.it_value.tv_sec > 0 || cur_itv.it_value.tv_usec > 0);
    }
    if (ok) {
        memset(&cur_itv, 0, sizeof(cur_itv));
        errno = 0;
        ok = getitimer(ITIMER_REAL, &cur_itv) == 0 &&
             cur_itv.it_value.tv_sec == 0 &&
             cur_itv.it_value.tv_usec == 0 &&
             g_sigalrm_count == 0;
    }
    ltp_check("SETITIMER_REAL_CANCEL", ok);

    /* Invalid which / tv_usec */
    memset(&itv, 0, sizeof(itv));
    errno = 0;
    ok = setitimer(99, &itv, NULL) == -1 && errno == EINVAL;
    if (ok) {
        errno = 0;
        ok = getitimer(99, &cur_itv) == -1 && errno == EINVAL;
    }
    if (ok) {
        itv.it_value.tv_usec = 1000000L;
        errno = 0;
        ok = setitimer(ITIMER_REAL, &itv, NULL) == -1 && errno == EINVAL;
    }
    ltp_check("SETITIMER_INVALID_EINVAL", ok);

    /* Restore default SIGALRM disposition and watchdog for remaining tests */
    signal(SIGALRM, SIG_DFL);
    alarm(30);

    /* ---- POSIX timer_create / timer_settime / timer_gettime / timer_delete ---- */
    g_sigusr1_count = 0;
    ok = install_handler(SIGUSR1, on_sigusr1) == 0;
    if (ok) {
        struct sigevent sev;
        struct itimerspec its, cur_its;
        int tid = -1;

        memset(&sev, 0, sizeof(sev));
        sev.sigev_notify = SIGEV_SIGNAL;
        sev.sigev_signo = SIGUSR1;

        errno = 0;
        ok = sys_timer_create_raw(CLOCK_MONOTONIC, &sev, &tid) == 0 && tid >= 0;
        if (ok) {
            memset(&its, 0, sizeof(its));
            its.it_value.tv_nsec = 30000000L; /* 30 ms one-shot */
            errno = 0;
            ok = sys_timer_settime_raw(tid, 0, &its, NULL) == 0;
        }
        if (ok) {
            memset(&cur_its, 0, sizeof(cur_its));
            errno = 0;
            ok = sys_timer_gettime_raw(tid, &cur_its) == 0 &&
                 (cur_its.it_value.tv_sec > 0 ||
                  cur_its.it_value.tv_nsec > 0 ||
                  g_sigusr1_count > 0);
        }
        if (ok) {
            wait_for_flag(&g_sigusr1_count, 250);
            ok = g_sigusr1_count == 1;
        }
        if (tid >= 0) {
            errno = 0;
            if (sys_timer_delete_raw(tid) != 0)
                ok = 0;
            errno = 0;
            if (!(sys_timer_delete_raw(tid) == -1 && errno == EINVAL))
                ok = 0;
        }
    }
    ltp_check("POSIX_TIMER_ONESHOT_DELETE", ok);

    /* Invalid clockid & invalid tv_nsec */
    {
        struct itimerspec bad_its;
        int tid = -1;

        errno = 0;
        ok = sys_timer_create_raw((clockid_t)99, NULL, &tid) == -1 &&
             errno == EINVAL;
        if (ok) {
            errno = 0;
            ok = sys_timer_create_raw(CLOCK_MONOTONIC, NULL, &tid) == 0 &&
                 tid >= 0;
            if (ok) {
                memset(&bad_its, 0, sizeof(bad_its));
                bad_its.it_value.tv_nsec = 1000000000L;
                errno = 0;
                ok = sys_timer_settime_raw(tid, 0, &bad_its, NULL) == -1 &&
                     errno == EINVAL;
                sys_timer_delete_raw(tid);
            }
        }
        ltp_check("POSIX_TIMER_INVALID_EINVAL", ok);
    }

    return ltp_done();
}
