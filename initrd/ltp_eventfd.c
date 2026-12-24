/* LTP-derived eventfd/timerfd probe -- ORIGINAL code modelling LTP
 * semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   eventfd01  counter semantics: a write adds to the counter, a read
 *              returns it and resets it to 0, and a read of a zero
 *              counter with EFD_NONBLOCK fails EAGAIN
 *   timerfd01  a one-shot TFD_TIMER_ABSTIME deadline already in the past
 *              fires immediately (it is not treated as a delay)
 *   timerfd02  a relative one-shot timer waits for its delay before the
 *              read returns, and reports one expiration
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <stdint.h>
#include <sys/eventfd.h>
#include <sys/timerfd.h>
#include <time.h>

static long ms_since(const struct timespec *t0)
{
    struct timespec t1;

    clock_gettime(CLOCK_MONOTONIC, &t1);
    return (t1.tv_sec - t0->tv_sec) * 1000 +
           (t1.tv_nsec - t0->tv_nsec) / 1000000;
}

int main(void)
{
    struct itimerspec its;
    struct timespec now, t0;
    uint64_t v, r;
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    /* ---- eventfd01: write adds, read consumes ---- */
    int efd = eventfd(0, EFD_NONBLOCK);

    ok = efd >= 0;
    v = 5;
    ok = ok && write(efd, &v, sizeof(v)) == sizeof(v);
    r = 0;
    ok = ok && read(efd, &r, sizeof(r)) == sizeof(r) && r == 5;
    ltp_check("EVENTFD_WRITE_READ", ok);

    /* ---- eventfd01: successive writes accumulate ---- */
    v = 3;
    ok = efd >= 0 && write(efd, &v, sizeof(v)) == sizeof(v);
    v = 4;
    ok = ok && write(efd, &v, sizeof(v)) == sizeof(v);
    r = 0;
    ok = ok && read(efd, &r, sizeof(r)) == sizeof(r) && r == 7;
    ltp_check("EVENTFD_ACCUMULATE", ok);

    /* ---- eventfd01: zero counter + EFD_NONBLOCK -> EAGAIN ---- */
    errno = 0;
    ok = efd >= 0 && read(efd, &r, sizeof(r)) == -1 && errno == EAGAIN;
    ltp_check("EVENTFD_NONBLOCK_EAGAIN", ok);
    if (efd >= 0)
        close(efd);

    /* ---- timerfd01: an absolute deadline in the past fires at once ---- */
    int tfd = timerfd_create(CLOCK_MONOTONIC, 0);

    ok = tfd >= 0 && clock_gettime(CLOCK_MONOTONIC, &now) == 0;
    if (ok) {
        long long past_ns = (long long)now.tv_sec * 1000000000LL +
                            now.tv_nsec - 1000000000LL;

        if (past_ns < 1)
            past_ns = 1;
        memset(&its, 0, sizeof(its));
        its.it_value.tv_sec = past_ns / 1000000000LL;
        its.it_value.tv_nsec = past_ns % 1000000000LL;
        ok = timerfd_settime(tfd, TFD_TIMER_ABSTIME, &its, NULL) == 0;
    }
    if (ok) {
        uint64_t exp = 0;

        clock_gettime(CLOCK_MONOTONIC, &t0);
        ok = read(tfd, &exp, sizeof(exp)) == sizeof(exp) && exp >= 1 &&
             ms_since(&t0) < 500;
    }
    ltp_check("TIMERFD_ABSTIME_PAST", ok);

    /* ---- timerfd02: a relative one-shot waits for its delay ---- */
    ok = tfd >= 0;
    if (ok) {
        memset(&its, 0, sizeof(its));
        its.it_value.tv_nsec = 150 * 1000 * 1000;
        ok = timerfd_settime(tfd, 0, &its, NULL) == 0;
    }
    if (ok) {
        uint64_t exp = 0;
        long waited;

        clock_gettime(CLOCK_MONOTONIC, &t0);
        ok = read(tfd, &exp, sizeof(exp)) == sizeof(exp) && exp == 1;
        waited = ms_since(&t0);
        ok = ok && waited >= 100 && waited < 2000;
    }
    ltp_check("TIMERFD_RELATIVE_WAIT", ok);
    if (tfd >= 0)
        close(tfd);

    return ltp_done();
}
