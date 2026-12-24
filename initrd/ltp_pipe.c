/* LTP-derived pipe probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   pipe01  write then read across the two ends of a pipe
 *   pipe02  lseek(2) on a pipe fails ESPIPE -- a pipe is a byte stream
 *           with no file position (it must not "succeed" returning 0)
 *   pipe03  read returns 0 at EOF once every write end is closed
 *   pipe04  data written before the writer closes is returned before
 *           EOF: buffered bytes are never lost when the writer exits
 *   pipe05  a blocking read on an empty pipe with a live writer waits
 *           for data instead of returning 0
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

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
    struct timespec t0;
    int p[2] = {-1, -1};
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    /* ---- pipe02: lseek on either end -> ESPIPE ---- */
    ok = pipe(p) == 0;
    if (ok) {
        errno = 0;
        ok = lseek(p[0], 0, SEEK_CUR) == -1 && errno == ESPIPE;
        errno = 0;
        ok = ok && lseek(p[1], 0, SEEK_CUR) == -1 && errno == ESPIPE;
        close(p[0]);
        close(p[1]);
        p[0] = p[1] = -1;
    }
    ltp_check("PIPE_LSEEK_ESPIPE", ok);

    /* ---- pipe04: data written before the writer exits is readable ---- */
    ok = pipe(p) == 0;
    if (ok) {
        pid_t pid = fork();
        int sig = 0;
        char buf[1024];
        size_t total = 0;
        ssize_t n;

        if (pid == 0) {
            char chunk[4096];

            memset(chunk, 'D', sizeof(chunk));
            close(p[0]);
            _exit(write(p[1], chunk, sizeof(chunk)) == (ssize_t)sizeof(chunk)
                      ? 0
                      : 1);
        }
        close(p[1]);
        p[1] = -1;
        usleep(300000); /* the writer has exited by now */
        while ((n = read(p[0], buf, sizeof(buf))) > 0)
            total += (size_t)n;
        ok = n == 0 && total == 4096 && ltp_wait_child(pid, &sig) == 0;
        close(p[0]);
        p[0] = -1;
    }
    ltp_check("PIPE_DATA_BEFORE_EOF", ok);

    /* ---- pipe03/pipe04: buffered data is returned, then 0 at EOF ---- */
    ok = pipe(p) == 0;
    if (ok) {
        pid_t pid = fork();
        int sig = 0;
        char buf[8] = {0};
        ssize_t n1, n2;

        if (pid == 0) {
            close(p[0]);
            _exit(write(p[1], "abc", 3) == 3 ? 0 : 1);
        }
        close(p[1]);
        p[1] = -1;
        usleep(300000); /* writer gone: the data must survive to EOF */
        n1 = read(p[0], buf, sizeof(buf));
        n2 = read(p[0], buf, sizeof(buf));
        ok = n1 == 3 && memcmp(buf, "abc", 3) == 0 && n2 == 0 &&
             ltp_wait_child(pid, &sig) == 0;
        close(p[0]);
        p[0] = -1;
    }
    ltp_check("PIPE_READ_THEN_EOF", ok);

    /* ---- pipe03: no writer, empty buffer -> immediate 0 ---- */
    ok = pipe(p) == 0;
    if (ok) {
        char c = 'x';
        ssize_t n;

        close(p[1]);
        p[1] = -1;
        clock_gettime(CLOCK_MONOTONIC, &t0);
        n = read(p[0], &c, 1);
        ok = n == 0 && ms_since(&t0) < 1000;
        close(p[0]);
        p[0] = -1;
    }
    ltp_check("PIPE_WRITE_CLOSED_EOF", ok);

    /* ---- pipe05: blocking read waits for a live writer's data ---- */
    ok = pipe(p) == 0;
    if (ok) {
        pid_t pid = fork();
        int sig = 0;
        char buf[8] = {0};
        ssize_t n;
        long waited;

        if (pid == 0) {
            close(p[0]);
            usleep(300000); /* writer stays open but produces nothing */
            _exit(write(p[1], "ping", 4) == 4 ? 0 : 1);
        }
        close(p[1]);
        p[1] = -1;
        clock_gettime(CLOCK_MONOTONIC, &t0);
        n = read(p[0], buf, sizeof(buf));
        waited = ms_since(&t0);
        ok = n == 4 && memcmp(buf, "ping", 4) == 0 && waited >= 200 &&
             ltp_wait_child(pid, &sig) == 0;
        close(p[0]);
        p[0] = -1;
    }
    ltp_check("PIPE_EMPTY_READ_BLOCKS", ok);

    return ltp_done();
}
