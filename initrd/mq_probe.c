// mq_probe.c -- POSIX message queue smoke test for DragOS.
// Expected (guest): every line PASS, then "MQPROBE DONE (0 failures)".
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define NAME "/mqprobe"
static int fails;

static void check(const char *what, int cond) {
    printf("%s %s\n", cond ? "PASS" : "FAIL", what);
    if (!cond) { printf("  errno=%d (%s)\n", errno, strerror(errno)); fails++; }
}

int main(void) {
    mq_unlink(NAME);
    struct mq_attr a; memset(&a, 0, sizeof a);
    a.mq_maxmsg = 4; a.mq_msgsize = 64;
    mqd_t q = mq_open(NAME, O_CREAT | O_RDWR, 0600, &a);
    check("open", q >= 0);
    struct mq_attr g;
    check("getattr",
          mq_getattr(q, &g) == 0 && g.mq_maxmsg == 4 && g.mq_msgsize == 64 &&
              g.mq_curmsgs == 0);

    // Priority order: highest priority first, FIFO within one priority.
    check("send p1", mq_send(q, "a", 1, 1) == 0);
    check("send p9", mq_send(q, "b", 1, 9) == 0);
    check("send p1 second", mq_send(q, "c", 1, 1) == 0);
    char buf[64]; unsigned pri = 0;
    check("recv p9 first",
          mq_receive(q, buf, sizeof buf, &pri) == 1 && pri == 9 && buf[0] == 'b');
    check("recv p1 fifo 1",
          mq_receive(q, buf, sizeof buf, &pri) == 1 && pri == 1 && buf[0] == 'a');
    check("recv p1 fifo 2",
          mq_receive(q, buf, sizeof buf, &pri) == 1 && pri == 1 && buf[0] == 'c');

    // O_NONBLOCK: empty receive is EAGAIN.
    mqd_t qn = mq_open(NAME, O_RDWR | O_NONBLOCK);
    check("open nonblock", qn >= 0);
    errno = 0;
    check("recv empty EAGAIN",
          mq_receive(qn, buf, sizeof buf, &pri) == -1 && errno == EAGAIN);

    // Fill: the next nonblocking send is EAGAIN.
    for (int i = 0; i < 4; i++) mq_send(q, "x", 1, 0);
    errno = 0;
    check("send full EAGAIN", mq_send(qn, "x", 1, 0) == -1 && errno == EAGAIN);
    for (int i = 0; i < 4; i++) mq_receive(q, buf, sizeof buf, &pri);

    // Absolute CLOCK_REALTIME timeout 100 ms in the future -> ETIMEDOUT.
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    ts.tv_nsec += 100 * 1000 * 1000;
    if (ts.tv_nsec >= 1000000000) { ts.tv_sec++; ts.tv_nsec -= 1000000000; }
    errno = 0;
    check("recv timeout ETIMEDOUT",
          mq_timedreceive(q, buf, sizeof buf, &pri, &ts) == -1 && errno == ETIMEDOUT);

    // Round trip.
    check("send rt", mq_send(q, "hello", 5, 3) == 0);
    check("recv rt",
          mq_receive(q, buf, sizeof buf, &pri) == 5 && pri == 3 &&
              memcmp(buf, "hello", 5) == 0);

    // unlink: the name is gone, the fd keeps working.
    check("unlink", mq_unlink(NAME) == 0);
    errno = 0;
    check("open unlinked ENOENT", mq_open(NAME, O_RDONLY) == -1 && errno == ENOENT);
    check("fd survives unlink",
          mq_send(q, "z", 1, 0) == 0 && mq_receive(q, buf, sizeof buf, &pri) == 1);

    close(q); close(qn);
    printf("MQPROBE %s (%d failures)\n", fails ? "FAIL" : "DONE", fails);
    return fails != 0;
}
