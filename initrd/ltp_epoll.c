/* LTP-derived epoll probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   epoll_create1_01  epoll_create1(2) returns a valid fd
 *   epoll_ctl01       EPOLL_CTL_ADD/EPOLL_CTL_DEL on a pipe read end
 *   epoll_wait01      EPOLLIN when data is queued, EPOLLHUP when the
 *                     write end closes, and a timeout with no events
 *                     returns 0 (after actually waiting)
 *   epoll_wait02      one epoll instance watched by another: readiness
 *                     propagates from the inner set to the outer wait
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <sys/epoll.h>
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
    struct epoll_event ev, out;
    struct timespec t0;
    int p[2] = {-1, -1};
    int ep, ok, n;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    ep = epoll_create1(0);
    ltp_check("EPOLL_CREATE1", ep >= 0);

    /* ---- epoll_ctl01/wait01: ADD a pipe read end, EPOLLIN on data ---- */
    ok = ep >= 0 && pipe(p) == 0;
    if (ok) {
        memset(&ev, 0, sizeof(ev));
        ev.events = EPOLLIN;
        ev.data.fd = p[0];
        ok = epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev) == 0 &&
             write(p[1], "x", 1) == 1;
        memset(&out, 0, sizeof(out));
        ok = ok && epoll_wait(ep, &out, 1, 1000) == 1 &&
             out.data.fd == p[0] && (out.events & EPOLLIN) != 0;
        if (ok) {
            char c;

            read(p[0], &c, 1); /* level-triggered: drain before next wait */
        }
    }
    ltp_check("EPOLL_ADD_IN", ok);

    /* ---- epoll_wait01: EPOLLHUP when the write end closes ---- */
    ok = p[0] >= 0 && p[1] >= 0;
    if (ok) {
        close(p[1]);
        p[1] = -1;
        memset(&out, 0, sizeof(out));
        ok = epoll_wait(ep, &out, 1, 1000) == 1 && out.data.fd == p[0] &&
             (out.events & EPOLLHUP) != 0;
    }
    ltp_check("EPOLL_HUP_WRITER_CLOSE", ok);

    /* ---- epoll_ctl01: DEL drops the interest ---- */
    ok = p[0] >= 0 && epoll_ctl(ep, EPOLL_CTL_DEL, p[0], NULL) == 0;
    if (ok) {
        memset(&out, 0, sizeof(out));
        ok = epoll_wait(ep, &out, 1, 100) == 0;
    }
    ltp_check("EPOLL_CTL_DEL", ok);
    if (p[0] >= 0)
        close(p[0]);
    p[0] = -1;

    /* ---- epoll_wait02: readiness propagates through nested epoll ---- */
    {
        int pin[2] = {-1, -1};
        int ein = epoll_create1(0);
        int eout = epoll_create1(0);

        ok = pipe(pin) == 0 && ein >= 0 && eout >= 0;
        if (ok) {
            memset(&ev, 0, sizeof(ev));
            ev.events = EPOLLIN;
            ev.data.fd = pin[0];
            ok = epoll_ctl(ein, EPOLL_CTL_ADD, pin[0], &ev) == 0;
            memset(&ev, 0, sizeof(ev));
            ev.events = EPOLLIN;
            ev.data.fd = ein;
            ok = ok && epoll_ctl(eout, EPOLL_CTL_ADD, ein, &ev) == 0;
            ok = ok && write(pin[1], "y", 1) == 1;
            memset(&out, 0, sizeof(out));
            ok = ok && epoll_wait(eout, &out, 1, 1000) == 1 &&
                 out.data.fd == ein && (out.events & EPOLLIN) != 0;
            if (ok) {
                char c;

                read(pin[0], &c, 1); /* drain: the inner set goes quiet */
            }
        }
        ltp_check("EPOLL_NESTED", ok);

        /* ---- epoll_wait01: timeout with no events returns 0 ---- */
        memset(&out, 0, sizeof(out));
        clock_gettime(CLOCK_MONOTONIC, &t0);
        n = eout >= 0 ? epoll_wait(eout, &out, 1, 100) : -1;
        ok = n == 0 && ms_since(&t0) >= 80;
        ltp_check("EPOLL_WAIT_TIMEOUT", ok);

        if (pin[0] >= 0)
            close(pin[0]);
        if (pin[1] >= 0)
            close(pin[1]);
        if (ein >= 0)
            close(ein);
        if (eout >= 0)
            close(eout);
    }

    if (ep >= 0)
        close(ep);
    return ltp_done();
}
