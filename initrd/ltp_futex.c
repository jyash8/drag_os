/* LTP-derived futex probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   futex_wake01  FUTEX_WAKE with no waiters returns 0
 *   futex_wait01  FUTEX_WAIT times out with ETIMEDOUT; it returns EAGAIN
 *                 (EWOULDBLOCK) when the word no longer holds the expected
 *                 value; a waiter is woken by FUTEX_WAKE (one and all)
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <linux/futex.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>

static int futex_op(int *uaddr, int op, int val, const struct timespec *ts)
{
    return (int)syscall(SYS_futex, uaddr, op, val, ts, NULL, 0);
}

/* Shared futex word (MAP_SHARED so forked children see the parent's stores). */
static int *shared_word(void)
{
    int *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                  MAP_SHARED | MAP_ANONYMOUS, -1, 0);

    if (p != MAP_FAILED)
        *p = 0;
    return p;
}

int main(void)
{
    ltp_serial();

    int ok;
    int *w = shared_word();
    struct timespec ts;

    ok = w != MAP_FAILED;
    if (!ok)
        return ltp_done();

    /* ---- futex_wake01: no waiters -> 0 ---- */
    errno = 0;
    ok = futex_op(w, FUTEX_WAKE, 1, NULL) == 0;
    ltp_check("FUTEX_WAKE_NO_WAITERS", ok);

    /* ---- futex_wait01: value mismatch -> EAGAIN ---- */
    *w = 1;
    errno = 0;
    ok = futex_op(w, FUTEX_WAIT, 0, NULL) == -1 && errno == EAGAIN;
    ltp_check("FUTEX_WAIT_EAGAIN", ok);

    /* ---- futex_wait01: no wake -> ETIMEDOUT ---- */
    *w = 0;
    ts.tv_sec = 0;
    ts.tv_nsec = 100 * 1000 * 1000;
    errno = 0;
    ok = futex_op(w, FUTEX_WAIT, 0, &ts) == -1 && errno == ETIMEDOUT;
    ltp_check("FUTEX_WAIT_TIMEOUT", ok);

    /* ---- FUTEX_WAKE wakes one waiter ---- */
    *w = 0;
    pid_t pid = fork();

    if (pid == 0) {
        struct timespec t = {5, 0};

        alarm(8);
        _exit(futex_op(w, FUTEX_WAIT, 0, &t) == 0 ? 0 : 1);
    }
    usleep(200000); /* let the child park */
    *w = 1;
    int woke = futex_op(w, FUTEX_WAKE, 1, NULL);
    int sig = 0;

    ok = woke == 1 && ltp_wait_child(pid, &sig) == 0;
    ltp_check("FUTEX_WAKE_ONE", ok);

    /* ---- FUTEX_WAKE wakes all waiters ---- */
    *w = 0;
    pid_t kids[2];

    for (int i = 0; i < 2; i++) {
        kids[i] = fork();
        if (kids[i] == 0) {
            struct timespec t = {5, 0};

            alarm(8);
            _exit(futex_op(w, FUTEX_WAIT, 0, &t) == 0 ? 0 : 1);
        }
    }
    usleep(200000);
    *w = 2;
    woke = futex_op(w, FUTEX_WAKE, 2, NULL);
    ok = woke == 2;
    for (int i = 0; i < 2; i++)
        ok = ok && ltp_wait_child(kids[i], &sig) == 0;
    ltp_check("FUTEX_WAKE_ALL", ok);

    return ltp_done();
}
