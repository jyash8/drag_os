// Spec probe: time subsystem semantics.
//  1. CLOCK_MONOTONIC never goes backwards and advances;
//  2. clock_getres is sane (0 < res <= 1ms for MONOTONIC; COARSE >= fine);
//  3. nanosleep sleeps at least the requested time (monotonic measure);
//  4. clock_nanosleep(TIMER_ABSTIME) returns immediately for a past deadline;
//  5. timerfd delivers at least one expiration.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <time.h>
#include <sys/timerfd.h>
#include <unistd.h>
#include <poll.h>

static long long ns(struct timespec t) { return (long long)t.tv_sec * 1000000000LL + t.tv_nsec; }

int main(void) {
    struct timespec a, b, r;
    // 1. monotonic advances, never backwards
    if (clock_gettime(CLOCK_MONOTONIC, &a)) { printf("TIME_GET_FAIL\n"); return 1; }
    for (int i = 0; i < 1000; i++) {
        if (clock_gettime(CLOCK_MONOTONIC, &b)) { printf("TIME_GET2_FAIL\n"); return 2; }
        if (ns(b) < ns(a)) { printf("TIME_WENT_BACKWARDS %lld -> %lld\n", ns(a), ns(b)); return 3; }
        a = b;
    }

    // 2. resolution
    if (clock_getres(CLOCK_MONOTONIC, &r)) { printf("TIME_RES_FAIL\n"); return 4; }
    long long res = ns(r);
    if (res <= 0 || res > 1000000) { printf("TIME_RES_INSANE %lld\n", res); return 5; }
    struct timespec rc;
    if (!clock_getres(CLOCK_MONOTONIC_COARSE, &rc) && ns(rc) < res) { printf("TIME_COARSE_FINER_THAN_FINE\n"); return 6; }

    // 3. nanosleep respects the request
    struct timespec req = {0, 50000000}; // 50ms
    clock_gettime(CLOCK_MONOTONIC, &a);
    if (nanosleep(&req, NULL) && errno != EINTR) { printf("TIME_NANOSLEEP_FAIL %s\n", strerror(errno)); return 7; }
    clock_gettime(CLOCK_MONOTONIC, &b);
    if (ns(b) - ns(a) < 45000000) { printf("TIME_NANOSLEEP_SHORT %lld\n", ns(b) - ns(a)); return 8; }

    // 4. absolute sleep with a past deadline returns immediately
    struct timespec past = {0, 1};
    clock_gettime(CLOCK_MONOTONIC, &a);
    int e = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &past, NULL);
    clock_gettime(CLOCK_MONOTONIC, &b);
    if (e != 0) { printf("TIME_ABSTIME_PAST_ERR %d\n", e); return 9; }
    if (ns(b) - ns(a) > 10000000) { printf("TIME_ABSTIME_PAST_SLEPT %lld\n", ns(b) - ns(a)); return 10; }

    // 5. timerfd one-shot
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    if (fd < 0) { printf("TIME_TIMERFD_CREATE_FAIL\n"); return 11; }
    struct itimerspec its; memset(&its, 0, sizeof its);
    its.it_value.tv_nsec = 20000000; // 20ms
    if (timerfd_settime(fd, 0, &its, NULL)) { printf("TIME_TIMERFD_SET_FAIL\n"); return 12; }
    usleep(60000);
    unsigned long long exp = 0;
    if (read(fd, &exp, sizeof exp) != sizeof exp || exp < 1) { printf("TIME_TIMERFD_NO_EXPIRY exp=%llu\n", exp); return 13; }
    close(fd);

    // 6. poll on a timerfd with an INFINITE timeout must wake at expiry:
    // the poller parks as EpollWait, whose deadline is swept by the tick,
    // and the park deadline is bounded by the watched timerfd's expiry.
    int pfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    if (pfd < 0) { printf("TIME_TFD2_CREATE_FAIL\n"); return 14; }
    struct itimerspec its2; memset(&its2, 0, sizeof its2);
    its2.it_value.tv_nsec = 30000000; // 30ms
    if (timerfd_settime(pfd, 0, &its2, NULL)) { printf("TIME_TFD2_SET_FAIL\n"); return 15; }
    struct pollfd pf = { .fd = pfd, .events = POLLIN, .revents = 0 };
    clock_gettime(CLOCK_MONOTONIC, &a);
    int pr = poll(&pf, 1, -1);
    clock_gettime(CLOCK_MONOTONIC, &b);
    if (pr != 1 || !(pf.revents & POLLIN)) { printf("TIME_TFD_POLL_FAIL pr=%d rev=%x\n", pr, (unsigned)pf.revents); return 16; }
    long long took = ns(b) - ns(a);
    if (took > 200000000) { printf("TIME_TFD_POLL_LATE %lld\n", took); return 17; }
    close(pfd);
    printf("TIMESPEC_OK\n");
    return 0;
}
