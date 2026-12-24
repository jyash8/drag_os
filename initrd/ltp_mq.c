/* LTP-derived mqueue probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models:
 *   mq_open01         create; O_CREAT|O_EXCL on an existing name -> EEXIST;
 *                     open without O_CREAT on a missing name -> ENOENT
 *   mq_sendrecv01     highest priority first, FIFO within one priority,
 *                     and the priority is reported on receive
 *   mq_timedreceive01 an empty queue with a past deadline -> ETIMEDOUT
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define MQNAME "/ltp_mq_probe"

int main(void)
{
    struct mq_attr attr;
    mqd_t q;
    char buf[64];
    unsigned prio;
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    memset(&attr, 0, sizeof attr);
    attr.mq_maxmsg = 4;
    attr.mq_msgsize = 64;

    /* ---- mq_open01 ---- */
    mq_unlink(MQNAME);
    q = mq_open(MQNAME, O_CREAT | O_RDWR, 0600, &attr);
    ltp_check("MQ_OPEN_CREATE", q >= 0);

    errno = 0;
    ok = mq_open(MQNAME, O_CREAT | O_EXCL | O_RDWR, 0600, &attr) == (mqd_t)-1 &&
         errno == EEXIST;
    ltp_check("MQ_OPEN_EXCL_EEXIST", ok);

    mq_unlink(MQNAME);
    errno = 0;
    ok = mq_open(MQNAME, O_RDWR) == (mqd_t)-1 && errno == ENOENT;
    ltp_check("MQ_OPEN_NOENT", ok);

    /* ---- mq_sendrecv01: priority desc, FIFO within a priority ---- */
    ok = q >= 0;
    ok = ok && mq_send(q, "low", 3, 1) == 0;
    ok = ok && mq_send(q, "hi1", 3, 9) == 0;
    ok = ok && mq_send(q, "hi2", 3, 9) == 0;
    prio = 0;
    ok = ok && mq_receive(q, buf, sizeof buf, &prio) == 3 && prio == 9 &&
         memcmp(buf, "hi1", 3) == 0;
    ok = ok && mq_receive(q, buf, sizeof buf, &prio) == 3 && prio == 9 &&
         memcmp(buf, "hi2", 3) == 0;
    ok = ok && mq_receive(q, buf, sizeof buf, &prio) == 3 && prio == 1 &&
         memcmp(buf, "low", 3) == 0;
    ltp_check("MQ_PRIORITY_FIFO", ok);

    /* ---- mq_timedreceive01: empty queue, past deadline ---- */
    struct timespec dl;
    clock_gettime(CLOCK_REALTIME, &dl);
    dl.tv_nsec += 100 * 1000 * 1000;
    if (dl.tv_nsec >= 1000000000) {
        dl.tv_sec++;
        dl.tv_nsec -= 1000000000;
    }
    errno = 0;
    ok = mq_timedreceive(q, buf, sizeof buf, &prio, &dl) == -1 &&
         errno == ETIMEDOUT;
    ltp_check("MQ_TIMEDRECEIVE_ETIMEDOUT", ok);

    if (q >= 0) {
        mq_close(q);
    }
    mq_unlink(MQNAME);
    return ltp_done();
}
