/* timer_probe.c — POSIX per-process timer probe (syscalls 222-226).
 *
 * Exercises the kernel timer API directly (raw syscall numbers, so the result
 * does not depend on whether libc implements timer_create in userspace):
 *
 *   1. timer_create(CLOCK_MONOTONIC, SIGEV_SIGNAL/SIGALRM) + a one-shot
 *      it_value: the SIGALRM handler must run, and timer_gettime must report
 *      the timer disarmed afterwards.
 *   2. A periodic timer (it_value == it_interval) must fire repeatedly.
 *   3. timer_delete must disarm and free the timer: subsequent timer_gettime /
 *      timer_getoverrun return EINVAL (ret -1, errno EINVAL).
 *   4. SIGEV_NONE must expire without delivering a signal.
 *
 * Prints TIMER_PASS on success, TIMER_FAIL:<reason> on failure.
 * Exit code 0 on success, 1 on failure.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/syscall.h>

#ifndef __NR_timer_create
#define __NR_timer_create 222
#define __NR_timer_settime 223
#define __NR_timer_gettime 224
#define __NR_timer_getoverrun 225
#define __NR_timer_delete 226
#endif

#define SIGEV_SIGNAL_ 0
#define SIGEV_NONE_ 1
#define TIMER_ABSTIME_ 1

/* Kernel-side struct sigevent prefix (x86-64): value:8, signo:4, notify:4,
 * union(pid/tid):4, padding:4. */
struct probe_sigevent {
    unsigned long sigev_value;
    int sigev_signo;
    int sigev_notify;
    int sigev_un;
    int pad;
};

static volatile sig_atomic_t alarms;

static void on_alarm(int sig) {
    (void)sig;
    alarms++;
}

/* Wait up to `ms` milliseconds *in user mode* for a signal to arrive.
 *
 * Signals with a custom handler are only delivered when the kernel takes a
 * timer interrupt while the thread is running a *user* frame (AGENTS.md
 * invariant 8). A nanosleep/pause loop spends almost all its time on kernel
 * frames, so the handler may be starved for seconds. clock_gettime(2) is served
 * by glibc from the vDSO, i.e. entirely in user space, which keeps the thread
 * on a user frame the whole time the timer is ticking.
 */
static void sleep_ms(long ms) {
    struct timespec start, now;
    volatile unsigned long spin = 0;

    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        for (int i = 0; i < 20000; i++) {
            spin++;
        }
        clock_gettime(CLOCK_MONOTONIC, &now);
        long elapsed_ms = (now.tv_sec - start.tv_sec) * 1000L
                        + (now.tv_nsec - start.tv_nsec) / 1000000L;
        if (elapsed_ms >= ms) {
            return;
        }
    }
}

static long timer_create_(int clockid, int signo, int notify) {
    struct probe_sigevent se;
    int id = -1;
    memset(&se, 0, sizeof(se));
    se.sigev_signo = signo;
    se.sigev_notify = notify;
    long rc = syscall(__NR_timer_create, clockid, &se, &id);
    if (rc != 0) return -1;
    return id;
}

static long timer_settime_(int id, int flags, long vsec, long vnsec,
                           long isec, long insec) {
    struct itimerspec its;
    memset(&its, 0, sizeof(its));
    its.it_value.tv_sec = vsec;
    its.it_value.tv_nsec = vnsec;
    its.it_interval.tv_sec = isec;
    its.it_interval.tv_nsec = insec;
    return syscall(__NR_timer_settime, id, flags, &its, NULL);
}

static int fail(const char *reason, long a, long b) {
    printf("TIMER_FAIL:%s (a=%ld b=%ld errno=%d)\n", reason, a, b, errno);
    return 1;
}

int main(void) {
    struct sigaction sa;
    int id, id_none;
    long ret;
    struct itimerspec cur;
    int i;

    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_alarm;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGALRM, &sa, NULL) != 0) {
        return fail("sigaction", errno, 0);
    }

    /* ── 1. one-shot timer, SIGEV_SIGNAL ─────────────────────────────────── */
    id = (int)timer_create_(CLOCK_MONOTONIC, SIGALRM, SIGEV_SIGNAL_);
    if (id < 0) {
        return fail("timer_create", id, errno);
    }
    errno = 0;
    ret = timer_settime_(id, 0, 0, 80 * 1000000L, 0, 0);
    if (ret != 0) {
        return fail("timer_settime one-shot", ret, errno);
    }
    for (i = 0; i < 100 && alarms < 1; i++) {
        sleep_ms(10);
    }
    if (alarms < 1) {
        return fail("one-shot did not fire", alarms, 0);
    }

    errno = 0;
    if (syscall(__NR_timer_gettime, id, &cur) != 0) {
        return fail("timer_gettime after fire", errno, 0);
    }
    if (cur.it_value.tv_sec != 0 || cur.it_value.tv_nsec != 0) {
        return fail("one-shot still armed", cur.it_value.tv_sec,
                    cur.it_value.tv_nsec);
    }
    if (cur.it_interval.tv_sec != 0 || cur.it_interval.tv_nsec != 0) {
        return fail("one-shot interval nonzero", cur.it_interval.tv_sec,
                    cur.it_interval.tv_nsec);
    }
    ret = syscall(__NR_timer_getoverrun, id);
    if (ret < 0) {
        return fail("timer_getoverrun one-shot", ret, errno);
    }

    /* ── 2. periodic timer ───────────────────────────────────────────────── */
    {
        sig_atomic_t base = alarms;
        errno = 0;
        ret = timer_settime_(id, 0, 0, 30 * 1000000L, 0, 30 * 1000000L);
        if (ret != 0) {
            return fail("timer_settime periodic", ret, errno);
        }
        for (i = 0; i < 100 && alarms < base + 3; i++) {
            sleep_ms(10);
        }
        if (alarms < base + 3) {
            return fail("periodic did not fire 3x", alarms - base, 0);
        }
        errno = 0;
        if (syscall(__NR_timer_gettime, id, &cur) != 0) {
            return fail("timer_gettime periodic", errno, 0);
        }
        if (cur.it_interval.tv_nsec != 30000000L) {
            return fail("periodic interval lost", cur.it_interval.tv_nsec, 0);
        }
    }

    /* ── 3. delete disarms and frees ─────────────────────────────────────── */
    errno = 0;
    ret = syscall(__NR_timer_delete, id);
    if (ret != 0) {
        return fail("timer_delete", ret, errno);
    }
    errno = 0;
    ret = syscall(__NR_timer_gettime, id, &cur);
    if (ret != -1 || errno != EINVAL) {
        return fail("gettime on deleted timer", ret, errno);
    }
    errno = 0;
    ret = syscall(__NR_timer_getoverrun, id);
    if (ret != -1 || errno != EINVAL) {
        return fail("getoverrun on deleted timer", ret, errno);
    }
    errno = 0;
    ret = syscall(__NR_timer_delete, id);
    if (ret != -1 || errno != EINVAL) {
        return fail("double delete", ret, errno);
    }

    /* ── 4. SIGEV_NONE expires without a signal ──────────────────────────── */
    {
        sig_atomic_t base = alarms;
        id_none = (int)timer_create_(CLOCK_MONOTONIC, SIGALRM, SIGEV_NONE_);
        if (id_none < 0) {
            return fail("timer_create SIGEV_NONE", id_none, errno);
        }
        errno = 0;
        ret = timer_settime_(id_none, 0, 0, 40 * 1000000L, 0, 0);
        if (ret != 0) {
            return fail("timer_settime SIGEV_NONE", ret, errno);
        }
        sleep_ms(150);
        if (alarms != base) {
            return fail("SIGEV_NONE delivered signal", alarms - base, 0);
        }
        errno = 0;
        if (syscall(__NR_timer_gettime, id_none, &cur) != 0) {
            return fail("gettime SIGEV_NONE", errno, 0);
        }
        if (cur.it_value.tv_sec != 0 || cur.it_value.tv_nsec != 0) {
            return fail("SIGEV_NONE not expired", cur.it_value.tv_nsec, 0);
        }
        errno = 0;
        ret = syscall(__NR_timer_delete, id_none);
        if (ret != 0) {
            return fail("delete SIGEV_NONE", ret, errno);
        }
    }

    /* An invalid timer id must be EINVAL, not silent success. */
    errno = 0;
    ret = syscall(__NR_timer_gettime, 12345, &cur);
    if (ret != -1 || errno != EINVAL) {
        return fail("bogus id not EINVAL", ret, errno);
    }

    (void)TIMER_ABSTIME_;
    printf("TIMER_PASS:alarms=%d\n", (int)alarms);
    return 0;
}
