/* io_uring probe: skeleton cases (Task 3) — NOP submit+complete,
 * file WRITE/READ via workers, GETEVENTS min_complete blocking.
 * Later tasks append opcode-group cases (IOU_<CASE>_PASS markers).
 * Output to /dev/ttyS0 (harness reads COM1; AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/mman.h>
#include <poll.h>
#include <time.h>
#include <errno.h>
#include <sys/socket.h>
#include <sys/epoll.h>
#include <sys/stat.h>
#include <sys/eventfd.h>
#include <sys/wait.h>
#include <sys/un.h>
#include <netinet/in.h>
#include <arpa/inet.h>

#ifndef __NR_io_uring_setup
#define __NR_io_uring_setup 425
#define __NR_io_uring_enter 426
#define __NR_io_uring_register 427
#endif

struct io_uring_sqe {
    uint8_t opcode;
    uint8_t flags;
    uint16_t ioprio;
    int32_t fd;
    uint64_t off;
    uint64_t addr;
    uint32_t len;
    uint32_t rw_flags;
    uint64_t user_data;
    uint16_t buf_index;
    uint16_t personality;
    uint32_t file_index;
    uint64_t addr3;
    uint64_t pad2;
};

struct io_uring_cqe {
    uint64_t user_data;
    int32_t res;
    uint32_t flags;
};

struct io_sqring_offsets {
    uint32_t head, tail, ring_mask, ring_entries, flags, dropped, array, resv1;
    uint64_t user_addr;
};
struct io_cqring_offsets {
    uint32_t head, tail, ring_mask, ring_entries, overflow, cqes, flags, resv1;
    uint64_t user_addr;
};
struct io_uring_params {
    uint32_t sq_entries, cq_entries, flags, sq_thread_cpu, sq_thread_idle,
        features, wq_fd, resv[3];
    struct io_sqring_offsets sq_off;
    struct io_cqring_offsets cq_off;
};

#define IORING_OFF_SQ_RING 0ULL
#define IORING_OFF_CQ_RING 0x8000000ULL
#define IORING_OFF_SQES 0x10000000ULL
#define IORING_ENTER_GETEVENTS (1u << 0)

#define OP_NOP 0
#define OP_READV 1
#define OP_WRITEV 2

static int failures;
static void check(const char *name, int ok) {
    printf("IOU_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int ring_fd = -1;
static int multishot_listener = -1; /* Case-5 l2, closed after Case-6 cancel */
static struct io_uring_params p;
static uint32_t *sq_ring, *cq_ring;
static struct io_uring_sqe *sqes;
static struct io_uring_cqe *cqes;
static uint32_t sq_mask, cq_mask;

static int ring_init(void) {
    ring_fd = syscall(__NR_io_uring_setup, 32, &p);
    if (ring_fd < 0)
        return -1;
    /* SINGLE_MMAP: one mapping covers SQ + CQ (cq_off rebased). */
    int map_sz = (int)((p.cq_off.cqes + p.cq_entries * 16 + 4095) & ~4095u);
    char *base = mmap(NULL, map_sz, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                      ring_fd, IORING_OFF_SQ_RING);
    if (base == MAP_FAILED)
        return -1;
    sq_ring = (uint32_t *)base;
    cq_ring = (uint32_t *)base;
    sqes = mmap(NULL, p.sq_entries * sizeof(struct io_uring_sqe),
                PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                ring_fd, IORING_OFF_SQES);
    if (sqes == MAP_FAILED)
        return -1;
    sq_mask = sq_ring[p.sq_off.ring_mask / 4];
    cq_mask = cq_ring[p.cq_off.ring_mask / 4];
    cqes = (struct io_uring_cqe *)(base + p.cq_off.cqes);
    return 0;
}

static struct io_uring_sqe *get_sqe(void) {
    uint32_t tail = *(uint32_t *)((char *)sq_ring + p.sq_off.tail);
    uint32_t head = *(uint32_t *)((char *)sq_ring + p.sq_off.head);
    uint32_t idx = tail & sq_mask;
    if (tail - head > sq_mask)
        return NULL;
    uint32_t *array = (uint32_t *)((char *)sq_ring + p.sq_off.array);
    array[idx] = idx;
    struct io_uring_sqe *sqe = &sqes[idx];
    memset(sqe, 0, sizeof(*sqe));
    *(uint32_t *)((char *)sq_ring + p.sq_off.tail) = tail + 1;
    return sqe;
}

static int enter_submit(uint32_t to_submit, uint32_t min_complete, uint32_t flags) {
    return syscall(__NR_io_uring_enter, ring_fd, to_submit, min_complete, flags, (void *)0);
}

static int wait_cqe(struct io_uring_cqe *out, int timeout_ms) {
    struct pollfd pfd = { .fd = ring_fd, .events = POLLIN };
    uint32_t head = *(uint32_t *)((char *)cq_ring + p.cq_off.head);
    uint32_t tail = *(uint32_t *)((char *)cq_ring + p.cq_off.tail);
    if (head == tail) {
        int r = poll(&pfd, 1, timeout_ms);
        if (r <= 0)
            return -1;
        tail = *(uint32_t *)((char *)cq_ring + p.cq_off.tail);
        if (head == tail)
            return -1;
    }
    *out = cqes[head & cq_mask];
    *(uint32_t *)((char *)cq_ring + p.cq_off.head) = head + 1;
    return 0;
}

/* Wait for a CQE with a specific user_data. Non-matching CQEs are
 * stashed (not discarded) so out-of-order completions — cancel vs
 * terminal CQE races in the multishot cases — survive. ~4.8s budget
 * in 300ms slices. */
static struct io_uring_cqe stash[16];
static int stash_n;
static int wait_ud(uint64_t ud, struct io_uring_cqe *out) {
    for (int i = 0; i < stash_n; i++) {
        if (stash[i].user_data == ud) {
            *out = stash[i];
            stash[i] = stash[stash_n - 1];
            stash_n--;
            return 0;
        }
    }
    for (int i = 0; i < 16; i++) {
        struct io_uring_cqe tmp;
        if (wait_cqe(&tmp, 300) == 0) {
            if (tmp.user_data == ud) {
                *out = tmp;
                return 0;
            }
            if (stash_n < 16)
                stash[stash_n++] = tmp;
        }
    }
    return -1;
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("IOU_START\n");
    fflush(stdout);

    check("SETUP", ring_init() == 0);
    if (failures)
        goto done;

    /* Case 1: NOP submit + complete (inline path). */
    {
        struct io_uring_sqe *sqe = get_sqe();
        sqe->opcode = OP_NOP;
        sqe->user_data = 42;
        int n = enter_submit(1, 0, 0);
        struct io_uring_cqe cqe;
        int ok = n == 1 && wait_cqe(&cqe, 2000) == 0 && cqe.user_data == 42 && cqe.res == 0;
        check("NOP", ok);
    }

    /* Case 2: WRITE then READ a temp file via workers. */
    {
        unlink("/tmp/iou_test.txt");
        int tfd = open("/tmp/iou_test.txt", O_CREAT | O_RDWR, 0644);
        printf("IOU_TFD=%d PID=%d\n", tfd, (int)getpid());
        fflush(stdout);
        check("FILE_OPEN", tfd >= 0);
        const char *msg = "hello-io-uring";
        struct io_uring_sqe *sqe = get_sqe();
        sqe->opcode = OP_WRITEV;
        sqe->fd = tfd;
        sqe->addr = (uint64_t)msg;
        sqe->len = strlen(msg);
        sqe->user_data = 100;
        int n = enter_submit(1, 0, 0);
        printf("IOU_ENTER1_DONE n=%d\n", n);
        fflush(stdout);
        struct io_uring_cqe cqe;
        int w = wait_cqe(&cqe, 5000);
        printf("IOU_WAIT1_DONE w=%d ud=%llu res=%d\n", w,
               (unsigned long long)cqe.user_data, cqe.res);
        fflush(stdout);
        int ok = n == 1 && w == 0 && cqe.user_data == 100 &&
                 cqe.res == (int)strlen(msg);
        check("WRITEV_WORKER", ok);

        char buf[64] = {0};
        /* READV is cursor-based (like readv): rewind after the write. */
        if (lseek(tfd, 0, SEEK_SET) != 0)
            check("LSEEK", 0);
        sqe = get_sqe();
        sqe->opcode = OP_READV;
        sqe->fd = tfd;
        sqe->addr = (uint64_t)buf;
        sqe->len = sizeof(buf) - 1;
        sqe->user_data = 101;
        n = enter_submit(1, 0, 0);
        ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.user_data == 101 &&
             cqe.res == (int)strlen(msg) && memcmp(buf, msg, strlen(msg)) == 0;
        check("READV_WORKER", ok);
        close(tfd);
    }

    /* Case 3: GETEVENTS blocks until min_complete CQEs available. */
    {
        struct io_uring_sqe *s1 = get_sqe();
        s1->opcode = OP_NOP;
        s1->user_data = 200;
        struct io_uring_sqe *s2 = get_sqe();
        s2->opcode = OP_NOP;
        s2->user_data = 201;
        struct timespec t0, t1;
        clock_gettime(CLOCK_MONOTONIC, &t0);
        int n = enter_submit(2, 2, IORING_ENTER_GETEVENTS);
        clock_gettime(CLOCK_MONOTONIC, &t1);
        long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
        struct io_uring_cqe c1, c2;
        int ok = n == 2 && wait_cqe(&c1, 2000) == 0 && wait_cqe(&c2, 2000) == 0 &&
                 ((c1.user_data == 200 && c2.user_data == 201) ||
                  (c1.user_data == 201 && c2.user_data == 200));
        (void)ms;
        check("GETEVENTS", ok);
    }

    /* Case 4 (Task 4): file group — REGISTER_BUFFERS, OPENAT,
     * WRITE_FIXED/READ_FIXED, FTRUNCATE, STATX, CLOSE, SYNC_FILE_RANGE. */
    {
        static char fixbuf[64];
        struct iovec iov = { .iov_base = fixbuf, .iov_len = sizeof(fixbuf) };
        long rg = syscall(__NR_io_uring_register, ring_fd, 0 /*BUFFERS*/, &iov, 1);
        check("REGISTER_BUFFERS", rg == 1);

        /* OPENAT: fd=AT_FDCWD(-100), addr=path, off=flags, len=mode */
        struct io_uring_sqe *sqe = get_sqe();
        sqe->opcode = 18; /* OPENAT */
        sqe->fd = -100;
        sqe->addr = (uint64_t)"/tmp/iou_fixed.txt";
        sqe->off = (uint64_t)(O_CREAT | O_RDWR | O_TRUNC);
        sqe->len = 0644;
        sqe->user_data = 300;
        int n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
        struct io_uring_cqe cqe;
        int fd2 = -1;
        int ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.user_data == 300 && cqe.res >= 0;
        if (ok)
            fd2 = cqe.res;
        check("OPENAT", fd2 >= 0);

        if (fd2 >= 0) {
            const char *msg = "fixed-data";
            memcpy(fixbuf, msg, strlen(msg));
            sqe = get_sqe();
            sqe->opcode = 5; /* WRITE_FIXED */
            sqe->fd = fd2;
            sqe->buf_index = 0;
            sqe->len = strlen(msg);
            sqe->off = 0;
            sqe->user_data = 301;
            n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.user_data == 301 &&
                 cqe.res == (int)strlen(msg);
            check("WRITE_FIXED", ok);

            memset(fixbuf, 0, sizeof(fixbuf));
            sqe = get_sqe();
            sqe->opcode = 4; /* READ_FIXED */
            sqe->fd = fd2;
            sqe->buf_index = 0;
            sqe->len = strlen(msg);
            sqe->off = 0;
            sqe->user_data = 302;
            n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.user_data == 302 &&
                 cqe.res == (int)strlen(msg) && memcmp(fixbuf, msg, strlen(msg)) == 0;
            check("READ_FIXED", ok);

            /* FTRUNCATE to 4, then STATX size==4 (statx size @40). */
            sqe = get_sqe();
            sqe->opcode = 55; /* FTRUNCATE */
            sqe->fd = fd2;
            sqe->off = 4;
            sqe->user_data = 303;
            n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.res == 0;
            check("FTRUNCATE", ok);

            static uint64_t stx[32];
            sqe = get_sqe();
            sqe->opcode = 21; /* STATX */
            sqe->fd = -100;
            sqe->addr = (uint64_t)"/tmp/iou_fixed.txt";
            sqe->off = 0;
            sqe->len = 0x800; /* STATX_BASIC_STATS */
            sqe->addr3 = (uint64_t)stx;
            sqe->user_data = 304;
            n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.res == 0 && stx[5] == 4;
            check("STATX", ok);

            /* SYNC_FILE_RANGE: no-op success. */
            sqe = get_sqe();
            sqe->opcode = 8; /* SYNC_FILE_RANGE */
            sqe->fd = fd2;
            sqe->off = 0;
            sqe->len = 0;
            sqe->user_data = 305;
            n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.res == 0;
            check("SYNC_FILE_RANGE", ok);

            /* CLOSE via io_uring, then STATX on the path still works. */
            sqe = get_sqe();
            sqe->opcode = 19; /* CLOSE */
            sqe->fd = fd2;
            sqe->user_data = 306;
            n = enter_submit(1, 0, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_cqe(&cqe, 5000) == 0 && cqe.res == 0;
            check("CLOSE_OP", ok);
        }
    }

    /* Case 5 (Task 5): network group over an AF_UNIX stream pair
     * (in-kernel loopback: this stack's smoltcp has no local delivery
     * to 127.0.0.1/own-IP, so inet connect-to-self never completes).
     * SOCKET/BIND/LISTEN via ops, CONNECT+ACCEPT racing, SEND/RECV
     * echo, SENDMSG/RECVMSG, SEND_ZC/RECV_ZC fallback, PIPE, SHUTDOWN,
     * multishot ACCEPT (F_MORE CQEs; cancelled in Task 6's case). */
    {
        struct sockaddr_un la;
        memset(&la, 0, sizeof(la));
        la.sun_family = AF_UNIX;
        strcpy(la.sun_path, "/tmp/iou.sock");
        socklen_t la_len = (socklen_t)(2 + strlen(la.sun_path) + 1);
        struct io_uring_sqe *sqe;
        struct io_uring_cqe cqe;

        sqe = get_sqe();
        sqe->opcode = 45; /* SOCKET: fd=domain off=type len=protocol */
        sqe->fd = AF_UNIX;
        sqe->off = SOCK_STREAM;
        sqe->len = 0;
        sqe->user_data = 400;
        int lsock = -1;
        int ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(400, &cqe) == 0 && cqe.res >= 0;
        if (ok)
            lsock = cqe.res;
        check("SOCKET", lsock >= 0);

        sqe = get_sqe();
        sqe->opcode = 56; /* BIND */
        sqe->fd = lsock;
        sqe->addr = (uint64_t)&la;
        sqe->len = la_len;
        sqe->user_data = 401;
        ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
             wait_ud(401, &cqe) == 0 && cqe.res == 0;
        check("BIND", ok);

        sqe = get_sqe();
        sqe->opcode = 57; /* LISTEN */
        sqe->fd = lsock;
        sqe->len = 4;
        sqe->user_data = 402;
        ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
             wait_ud(402, &cqe) == 0 && cqe.res == 0;
        check("LISTEN_OP", ok);

        sqe = get_sqe();
        sqe->opcode = 45; /* SOCKET (client) */
        sqe->fd = AF_UNIX;
        sqe->off = SOCK_STREAM;
        sqe->len = 0;
        sqe->user_data = 403;
        int csock = -1;
        ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
             wait_ud(403, &cqe) == 0 && cqe.res >= 0;
        if (ok)
            csock = cqe.res;
        check("SOCKET2", csock >= 0);

        /* CONNECT and ACCEPT in flight together. */
        sqe = get_sqe();
        sqe->opcode = 16; /* CONNECT */
        sqe->fd = csock;
        sqe->addr = (uint64_t)&la;
        sqe->len = la_len;
        sqe->user_data = 404;
        sqe = get_sqe();
        sqe->opcode = 13; /* ACCEPT */
        sqe->fd = lsock;
        sqe->addr = 0;
        sqe->addr3 = 0;
        sqe->user_data = 405;
        int asock = -1;
        int conn_res = -9999;
        ok = enter_submit(2, 0, 0) == 2;
        if (ok) {
            struct io_uring_cqe c1, c2;
            if (wait_ud(404, &c1) == 0 && wait_ud(405, &c2) == 0) {
                conn_res = c1.res;
                asock = c2.res;
                ok = conn_res == 0 && asock >= 0;
            } else {
                ok = 0;
            }
        }
        check("CONNECT", ok && conn_res == 0);
        check("ACCEPT", asock >= 0);

        if (csock >= 0 && asock >= 0) {
            /* SEND + RECV echo pair in flight together. */
            const char *msg = "ping-uring";
            char buf[32] = {0};
            sqe = get_sqe();
            sqe->opcode = 26; /* SEND */
            sqe->fd = csock;
            sqe->addr = (uint64_t)msg;
            sqe->len = strlen(msg);
            sqe->user_data = 406;
            sqe = get_sqe();
            sqe->opcode = 27; /* RECV */
            sqe->fd = asock;
            sqe->addr = (uint64_t)buf;
            sqe->len = sizeof(buf);
            sqe->user_data = 407;
            struct io_uring_cqe c1, c2;
            ok = enter_submit(2, 0, 0) == 2 && wait_ud(406, &c1) == 0 &&
                 wait_ud(407, &c2) == 0 && c1.res == (int)strlen(msg) &&
                 c2.res == (int)strlen(msg) && memcmp(buf, msg, strlen(msg)) == 0;
            check("SEND_RECV", ok);

            /* SENDMSG/RECVMSG with iovecs. */
            const char *m2 = "msg-tail";
            char buf2[32] = {0};
            struct iovec siov = { .iov_base = (void *)m2, .iov_len = strlen(m2) };
            struct iovec riov = { .iov_base = buf2, .iov_len = sizeof(buf2) };
            struct msghdr smsg = {0}, rmsg = {0};
            smsg.msg_iov = &siov;
            smsg.msg_iovlen = 1;
            rmsg.msg_iov = &riov;
            rmsg.msg_iovlen = 1;
            sqe = get_sqe();
            sqe->opcode = 9; /* SENDMSG */
            sqe->fd = csock;
            sqe->addr = (uint64_t)&smsg;
            sqe->user_data = 408;
            sqe = get_sqe();
            sqe->opcode = 10; /* RECVMSG */
            sqe->fd = asock;
            sqe->addr = (uint64_t)&rmsg;
            sqe->user_data = 409;
            ok = enter_submit(2, 0, 0) == 2 && wait_ud(408, &c1) == 0 &&
                 wait_ud(409, &c2) == 0 && c1.res == (int)strlen(m2) &&
                 c2.res == (int)strlen(m2) && memcmp(buf2, m2, strlen(m2)) == 0;
            check("SENDMSG_RECVMSG", ok);

            /* SEND_ZC/RECV_ZC: our fallback is plain send/recv. */
            const char *m3 = "zc-data";
            char buf3[32] = {0};
            sqe = get_sqe();
            sqe->opcode = 47; /* SEND_ZC */
            sqe->fd = asock;
            sqe->addr = (uint64_t)m3;
            sqe->len = strlen(m3);
            sqe->user_data = 410;
            sqe = get_sqe();
            sqe->opcode = 58; /* RECV_ZC */
            sqe->fd = csock;
            sqe->addr = (uint64_t)buf3;
            sqe->len = sizeof(buf3);
            sqe->user_data = 411;
            ok = enter_submit(2, 0, 0) == 2 && wait_ud(410, &c1) == 0 &&
                 wait_ud(411, &c2) == 0 && c1.res == (int)strlen(m3) &&
                 c2.res == (int)strlen(m3) && memcmp(buf3, m3, strlen(m3)) == 0;
            check("SEND_ZC_RECV_ZC", ok);

            /* SHUTDOWN (how in sqe->len). */
            sqe = get_sqe();
            sqe->opcode = 34; /* SHUTDOWN */
            sqe->fd = csock;
            sqe->len = SHUT_WR;
            sqe->user_data = 413;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(413, &cqe) == 0 && cqe.res == 0;
            check("SHUTDOWN_OP", ok);
        }

        /* PIPE op. */
        {
            int pfd[2] = {-1, -1};
            sqe = get_sqe();
            sqe->opcode = 62; /* PIPE */
            sqe->addr = (uint64_t)pfd;
            sqe->user_data = 412;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(412, &cqe) == 0 && cqe.res == 0 && pfd[0] >= 0 &&
                 pfd[1] >= 0 && write(pfd[1], "x", 1) == 1;
            char ch = 0;
            ok = ok && read(pfd[0], &ch, 1) == 1 && ch == 'x';
            check("PIPE_OP", ok);
            if (pfd[0] >= 0)
                close(pfd[0]);
            if (pfd[1] >= 0)
                close(pfd[1]);
        }

        /* Multishot ACCEPT: two connects -> two F_MORE CQEs on ud 420.
         * The stream stays open; Task 6 cancels it via ASYNC_CANCEL. */
        {
            int l2 = socket(AF_UNIX, SOCK_STREAM, 0);
            struct sockaddr_un la2;
            memset(&la2, 0, sizeof(la2));
            la2.sun_family = AF_UNIX;
            strcpy(la2.sun_path, "/tmp/iou2.sock");
            socklen_t la2_len = (socklen_t)(2 + strlen(la2.sun_path) + 1);
            int lok = l2 >= 0 && bind(l2, (struct sockaddr *)&la2, la2_len) == 0 &&
                      listen(l2, 4) == 0;
            check("MULTISHOT_SETUP", lok);
            if (lok) {
                sqe = get_sqe();
                sqe->opcode = 13; /* ACCEPT */
                sqe->fd = l2;
                sqe->addr = 0;
                sqe->addr3 = 0;
                sqe->ioprio = 1; /* IORING_ACCEPT_MULTISHOT */
                sqe->user_data = 420;
                if (enter_submit(1, 0, 0) == 1) {
                    int acc[2] = {-1, -1};
                    for (int i = 0; i < 2; i++) {
                        int c = socket(AF_UNIX, SOCK_STREAM, 0);
                        if (c >= 0 && connect(c, (struct sockaddr *)&la2, la2_len) == 0) {
                            struct io_uring_cqe mc;
                            if (wait_ud(420, &mc) == 0 && mc.res >= 0 &&
                                (mc.flags & 2) != 0) /* F_MORE */
                                acc[i] = mc.res;
                        }
                        if (c >= 0)
                            close(c);
                    }
                    check("ACCEPT_MULTI", acc[0] >= 0 && acc[1] >= 0);
                    if (acc[0] >= 0)
                        close(acc[0]);
                    if (acc[1] >= 0)
                        close(acc[1]);
                } else {
                    check("ACCEPT_MULTI", 0);
                }
            }
            /* Keep l2 open: closing it terminates the multishot
             * stream (ENOTSOCK) before Case 6 can cancel it. */
            multishot_listener = l2;
        }

        if (asock >= 0)
            close(asock);
        if (csock >= 0)
            close(csock);
        if (lsock >= 0)
            close(lsock);
    }

    /* Case 6 (Task 6): ASYNC_CANCEL of the Case-5 multishot accept,
     * TIMEOUT/TIMEOUT_REMOVE/LINK_TIMEOUT, POLL_ADD/POLL_REMOVE,
     * PROVIDE/REMOVE_BUFFERS + BUFFER_SELECT recv, READ_MULTISHOT,
     * RECV_MULTISHOT, MSG_RING (self), URING_CMD -> -EOPNOTSUPP. */
    {
        struct io_uring_sqe *sqe;
        struct io_uring_cqe cqe;

        /* Cancel the still-running multishot accept (ud 420). */
        sqe = get_sqe();
        sqe->opcode = 14; /* ASYNC_CANCEL */
        sqe->fd = -1;
        sqe->addr = 420;
        sqe->user_data = 600;
        int ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(600, &cqe) == 0 && cqe.res == 0;
        check("ASYNC_CANCEL", ok);
        ok = wait_ud(420, &cqe) == 0 && cqe.res == -125 && (cqe.flags & 2) == 0;
        check("ACCEPT_CANCELLED", ok);
        if (multishot_listener >= 0) {
            close(multishot_listener);
            multishot_listener = -1;
        }

        /* TIMEOUT 75ms relative, ETIME_SUCCESS -> res 0. */
        {
            struct { int64_t sec; int64_t nsec; } ts = {0, 75 * 1000 * 1000};
            sqe = get_sqe();
            sqe->opcode = 11; /* TIMEOUT */
            sqe->fd = -1;
            sqe->addr = (uint64_t)&ts;
            sqe->len = 1;
            sqe->off = 1;
            sqe->rw_flags = 1 << 5; /* IORING_TIMEOUT_ETIME_SUCCESS */
            sqe->user_data = 601;
            struct timespec t0, t1;
            clock_gettime(CLOCK_MONOTONIC, &t0);
            int n = enter_submit(1, 1, IORING_ENTER_GETEVENTS);
            ok = n == 1 && wait_ud(601, &cqe) == 0 && cqe.res == 0;
            clock_gettime(CLOCK_MONOTONIC, &t1);
            long ms = (t1.tv_sec - t0.tv_sec) * 1000 +
                      (t1.tv_nsec - t0.tv_nsec) / 1000000;
            check("TIMEOUT", ok && ms >= 50 && ms < 3000);
        }

        /* TIMEOUT_REMOVE of a 5s timeout: remove res 0, no CQE for ud. */
        {
            struct { int64_t sec; int64_t nsec; } ts = {5, 0};
            sqe = get_sqe();
            sqe->opcode = 11; /* TIMEOUT */
            sqe->fd = -1;
            sqe->addr = (uint64_t)&ts;
            sqe->len = 1;
            sqe->off = 1;
            sqe->rw_flags = 1 << 5;
            sqe->user_data = 602;
            ok = enter_submit(1, 0, 0) == 1;
            usleep(50000);
            sqe = get_sqe();
            sqe->opcode = 12; /* TIMEOUT_REMOVE */
            sqe->fd = -1;
            sqe->addr = 602;
            sqe->user_data = 603;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(603, &cqe) == 0 && cqe.res == 0;
            /* No CQE for 602 within ~600ms (stash-aware). */
            int seen602 = 0;
            for (int i = 0; i < stash_n; i++)
                if (stash[i].user_data == 602)
                    seen602 = 1;
            if (!seen602) {
                struct io_uring_cqe t;
                if (wait_cqe(&t, 300) == 0) {
                    if (t.user_data == 602)
                        seen602 = 1;
                    else if (stash_n < 16)
                        stash[stash_n++] = t;
                }
            }
            check("TIMEOUT_REMOVE", ok && !seen602);
        }

        /* LINK_TIMEOUT chained after a linked NOP: NOP res 0, link
         * timeout res -ETIME (no ETIME_SUCCESS). */
        {
            struct { int64_t sec; int64_t nsec; } ts = {0, 60 * 1000 * 1000};
            sqe = get_sqe();
            sqe->opcode = 0; /* NOP */
            sqe->flags = 4;  /* IOSQE_IO_LINK */
            sqe->user_data = 604;
            sqe = get_sqe();
            sqe->opcode = 15; /* LINK_TIMEOUT */
            sqe->fd = -1;
            sqe->addr = (uint64_t)&ts;
            sqe->len = 1;
            sqe->user_data = 605;
            struct io_uring_cqe c1, c2;
            ok = enter_submit(2, 0, 0) == 2 && wait_ud(604, &c1) == 0 &&
                 wait_ud(605, &c2) == 0 && c1.res == 0 && c2.res < 0;
            check("LINK_TIMEOUT", ok);
        }

        /* POLL_ADD fires when the pipe becomes readable. */
        int pf[2] = {-1, -1};
        ok = pipe(pf) == 0;
        if (ok) {
            sqe = get_sqe();
            sqe->opcode = 6; /* POLL_ADD */
            sqe->fd = pf[0];
            sqe->rw_flags = 1; /* POLLIN (poll32_events) */
            sqe->user_data = 606;
            ok = enter_submit(1, 0, 0) == 1 && write(pf[1], "z", 1) == 1 &&
                 wait_ud(606, &cqe) == 0 && cqe.res != 0 && (cqe.res & 1) != 0;
        }
        check("POLL_ADD", ok);

        /* POLL_REMOVE cancels a pending poll (-ECANCELED terminal). */
        int pf2[2] = {-1, -1};
        ok = pipe(pf2) == 0;
        if (ok) {
            sqe = get_sqe();
            sqe->opcode = 6; /* POLL_ADD */
            sqe->fd = pf2[0];
            sqe->rw_flags = 1;
            sqe->user_data = 607;
            ok = enter_submit(1, 0, 0) == 1;
            usleep(30000);
            sqe = get_sqe();
            sqe->opcode = 7; /* POLL_REMOVE */
            sqe->fd = -1;
            sqe->addr = 607;
            sqe->user_data = 608;
            struct io_uring_cqe c2;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(608, &cqe) == 0 && cqe.res == 0 &&
                 wait_ud(607, &c2) == 0 && c2.res == -125;
        }
        check("POLL_REMOVE", ok);
        if (pf[0] >= 0) { close(pf[0]); close(pf[1]); }
        if (pf2[0] >= 0) { close(pf2[0]); close(pf2[1]); }

        /* Buffer rings: provide 2x64 at bgid 3, buffered RECV takes
         * id 0; remove 1 (the tail, id 1); next buffered RECV gets
         * -ENOBUFS. */
        {
            static char pool[256];
            int sv[2] = {-1, -1};
            ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
            sqe = get_sqe();
            sqe->opcode = 31; /* PROVIDE_BUFFERS: fd=nr len off=bid */
            sqe->fd = 2;
            sqe->addr = (uint64_t)pool;
            sqe->len = 64;
            sqe->off = 0;
            sqe->buf_index = 3;
            sqe->user_data = 610;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(610, &cqe) == 0 && cqe.res == 0;
            check("PROVIDE_BUFFERS", ok);

            ok = ok && write(sv[1], "bufdata", 7) == 7;
            sqe = get_sqe();
            sqe->opcode = 27; /* RECV */
            sqe->flags = 32;  /* IOSQE_BUFFER_SELECT */
            sqe->fd = sv[0];
            sqe->buf_index = 3;
            sqe->len = 64;
            sqe->user_data = 611;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(611, &cqe) == 0 && cqe.res == 7 &&
                 (cqe.flags & 1) != 0 && (cqe.flags >> 16) == 0 &&
                 memcmp(pool, "bufdata", 7) == 0;
            check("BUFFER_SELECT_RECV", ok);

            sqe = get_sqe();
            sqe->opcode = 32; /* REMOVE_BUFFERS: fd=nr */
            sqe->fd = 1;
            sqe->buf_index = 3;
            sqe->user_data = 612;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(612, &cqe) == 0 && cqe.res >= 0;
            check("REMOVE_BUFFERS", ok);

            ok = ok && write(sv[1], "zz", 2) == 2;
            sqe = get_sqe();
            sqe->opcode = 27; /* RECV */
            sqe->flags = 32;
            sqe->fd = sv[0];
            sqe->buf_index = 3;
            sqe->len = 64;
            sqe->user_data = 613;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(613, &cqe) == 0 && cqe.res == -105; /* ENOBUFS */
            check("BUFFER_RECV_ENOBUFS", ok);
            if (sv[0] >= 0) { close(sv[0]); close(sv[1]); }
        }

        /* READ_MULTISHOT on a pipe: two chunks F_MORE, cancel, one
         * last chunk wakes the blocked read, terminal -ECANCELED. */
        {
            static char pool2[512];
            int pf3[2] = {-1, -1};
            ok = pipe(pf3) == 0;
            sqe = get_sqe();
            sqe->opcode = 31; /* PROVIDE_BUFFERS bgid 9, 4x64 */
            sqe->fd = 4;
            sqe->addr = (uint64_t)pool2;
            sqe->len = 64;
            sqe->off = 0;
            sqe->buf_index = 9;
            sqe->user_data = 620;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(620, &cqe) == 0 && cqe.res == 0;

            sqe = get_sqe();
            sqe->opcode = 49; /* READ_MULTISHOT */
            sqe->flags = 32;  /* IOSQE_BUFFER_SELECT */
            sqe->fd = pf3[0];
            sqe->len = 64;
            sqe->off = 0;
            sqe->buf_index = 9;
            sqe->user_data = 621;
            /* Pre-fill: first chunk must not depend on the worker's
             * blocking pipe read racing our write. */
            ok = ok && write(pf3[1], "AAAA", 4) == 4 && enter_submit(1, 0, 0) == 1;

            struct io_uring_cqe c1, c2, c3, c4, cc;
            ok = ok &&
                 wait_ud(621, &c1) == 0 && c1.res == 4 &&
                 (c1.flags & 3) == 3 && (c1.flags >> 16) == 0 &&
                 memcmp(pool2, "AAAA", 4) == 0;
            ok = ok && write(pf3[1], "BBBB", 4) == 4 &&
                 wait_ud(621, &c2) == 0 && c2.res == 4 &&
                 (c2.flags >> 16) == 1 && memcmp(pool2 + 64, "BBBB", 4) == 0;
            check("READ_MULTISHOT", ok);

            sqe = get_sqe();
            sqe->opcode = 14; /* ASYNC_CANCEL */
            sqe->fd = -1;
            sqe->addr = 621;
            sqe->user_data = 622;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(622, &cc) == 0 && cc.res == 0 &&
                 write(pf3[1], "CCCC", 4) == 4 &&
                 wait_ud(621, &c3) == 0 && c3.res == 4 &&
                 wait_ud(621, &c4) == 0 && c4.res == -125;
            check("READ_MULTISHOT_CANCEL", ok);
            if (pf3[0] >= 0) { close(pf3[0]); close(pf3[1]); }
        }

        /* RECV_MULTISHOT (ioprio bit1) on a socketpair. */
        {
            static char pool3[256];
            int sv2[2] = {-1, -1};
            ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv2) == 0;
            sqe = get_sqe();
            sqe->opcode = 31; /* PROVIDE_BUFFERS bgid 8, 2x64 */
            sqe->fd = 2;
            sqe->addr = (uint64_t)pool3;
            sqe->len = 64;
            sqe->off = 0;
            sqe->buf_index = 8;
            sqe->user_data = 630;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(630, &cqe) == 0 && cqe.res == 0;

            sqe = get_sqe();
            sqe->opcode = 27; /* RECV */
            sqe->flags = 32;  /* IOSQE_BUFFER_SELECT */
            sqe->ioprio = 2;  /* IORING_RECV_MULTISHOT */
            sqe->fd = sv2[0];
            sqe->len = 64;
            sqe->buf_index = 8;
            sqe->user_data = 631;
            ok = ok && enter_submit(1, 0, 0) == 1 &&
                 write(sv2[1], "hello", 5) == 5 &&
                 wait_ud(631, &cqe) == 0 && cqe.res == 5 &&
                 (cqe.flags & 3) == 3 && (cqe.flags >> 16) == 0 &&
                 memcmp(pool3, "hello", 5) == 0;

            sqe = get_sqe();
            sqe->opcode = 14; /* ASYNC_CANCEL */
            sqe->fd = -1;
            sqe->addr = 631;
            sqe->user_data = 632;
            struct io_uring_cqe ct;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(632, &cqe) == 0 && cqe.res == 0 &&
                 wait_ud(631, &ct) == 0 && ct.res == -125;
            check("RECV_MULTISHOT", ok);
            if (sv2[0] >= 0) { close(sv2[0]); close(sv2[1]); }
        }

        /* MSG_RING to self: source CQE res 0, target CQE off/res. */
        {
            sqe = get_sqe();
            sqe->opcode = 40; /* MSG_RING */
            sqe->fd = ring_fd;
            sqe->addr = 0;   /* IORING_MSG_DATA */
            sqe->len = 777;  /* value -> target res */
            sqe->off = 999;  /* target user_data */
            sqe->user_data = 640;
            struct io_uring_cqe ct;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(640, &cqe) == 0 && cqe.res == 0 &&
                 wait_ud(999, &ct) == 0 && ct.res == 777;
            check("MSG_RING", ok);
        }

        /* URING_CMD unsupported -> -EOPNOTSUPP. */
        {
            sqe = get_sqe();
            sqe->opcode = 46; /* URING_CMD */
            sqe->fd = pf[0];
            sqe->user_data = 641;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(641, &cqe) == 0 && cqe.res == -95;
            check("URING_CMD_EOPNOTSUPP", ok);
        }
    }

    /* Case 7 (Task 7): SINGLE_MMAP feature, register audit
     * (PROBE / FILES_UPDATE / EVENTFD / ENABLE_RINGS / RESTRICTIONS),
     * SQPOLL poller and CQE32 in forked children (own rings). */
    {
        struct io_uring_sqe *sqe;
        struct io_uring_cqe cqe;

        check("SINGLE_MMAP", (p.features & 1) != 0);

        /* REGISTER_PROBE (opcode 8): last_op 64, SOCKET+ACCEPT
         * supported, URING_CMD not. */
        {
            struct probe_op { uint8_t op; uint8_t resv; uint16_t flags; uint32_t resv2; };
            struct probe_st {
                uint8_t last_op; uint8_t ops_len; uint16_t resv; uint32_t resv2[3];
                struct probe_op ops[65];
            };
            static struct probe_st pr;
            long r = syscall(__NR_io_uring_register, ring_fd, 8, &pr, 65);
            int ok = r == 0 && pr.last_op == 64 && pr.ops_len >= 40 &&
                     pr.ops[45].op == 45 && (pr.ops[45].flags & 1) &&
                     pr.ops[13].op == 13 && (pr.ops[13].flags & 1) &&
                     pr.ops[46].op == 46 && !(pr.ops[46].flags & 1);
            check("REGISTER_PROBE", ok);
        }

        /* FILES_UPDATE (opcode 6): replace fixed slot 0 with sv[1],
         * then SEND via IOSQE_FIXED_FILE lands on sv[1]. */
        {
            int sv[2] = {-1, -1};
            int ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
            int files[1] = {sv[0]};
            long r = syscall(__NR_io_uring_register, ring_fd, 2, files, 1);
            int upd_fd[1] = {sv[1]};
            struct { uint32_t off; uint32_t resv; uint64_t fds; } fu;
            fu.off = 0;
            fu.resv = 0;
            fu.fds = (uint64_t)upd_fd;
            long r2 = syscall(__NR_io_uring_register, ring_fd, 6, &fu, 1);
            ok = ok && r == 1 && r2 == 1;
            sqe = get_sqe();
            sqe->opcode = 26; /* SEND */
            sqe->flags = 1;   /* IOSQE_FIXED_FILE */
            sqe->fd = 0;
            sqe->addr = (uint64_t)"fu!";
            sqe->len = 3;
            sqe->user_data = 700;
            char b[8] = {0};
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(700, &cqe) == 0 && cqe.res == 3 &&
                 read(sv[0], b, 3) == 3 && memcmp(b, "fu!", 3) == 0;
            check("FILES_UPDATE", ok);
            if (sv[0] >= 0) { close(sv[0]); close(sv[1]); }
        }

        /* EVENTFD (opcode 4): NOP completion signals the eventfd. */
        {
            int efd = eventfd(0, 0);
            int arg = efd;
            long r = syscall(__NR_io_uring_register, ring_fd, 4, &arg, 1);
            sqe = get_sqe();
            sqe->opcode = 0; /* NOP */
            sqe->user_data = 701;
            int ok = efd >= 0 && r == 0 &&
                     enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                     wait_ud(701, &cqe) == 0;
            uint64_t v = 0;
            ok = ok && read(efd, &v, 8) == 8 && v >= 1;
            check("REGISTER_EVENTFD", ok);
            long r2 = syscall(__NR_io_uring_register, ring_fd, 5, (void *)0, 0);
            (void)r2;
            if (efd >= 0)
                close(efd);
        }

        /* ENABLE_RINGS (opcode 12): disable -> enter -EBADF; enable
         * -> submissions flow again. */
        {
            int zero = 0, one = 1;
            long r1 = syscall(__NR_io_uring_register, ring_fd, 12, &zero, 1);
            errno = 0;
            long er = syscall(__NR_io_uring_enter, ring_fd, 0, 0, 0, (void *)0);
            int ebadf = (er == -1 && errno == EBADF);
            long r2 = syscall(__NR_io_uring_register, ring_fd, 12, &one, 1);
            sqe = get_sqe();
            sqe->opcode = 0; /* NOP */
            sqe->user_data = 702;
            int ok = r1 == 0 && ebadf && r2 == 0 &&
                     enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                     wait_ud(702, &cqe) == 0 && cqe.res == 0;
            check("ENABLE_RINGS", ok);
        }

        /* RESTRICTIONS (opcode 11): deny ACCEPT (sqe op 13) -> -EPERM. */
        {
            struct restr { uint16_t opcode; uint8_t action; uint8_t resv; uint32_t resv2[3]; };
            struct restr rr;
            memset(&rr, 0, sizeof(rr));
            rr.opcode = 13;
            rr.action = 1; /* IORING_RESTRICTION_SQE_OP */
            long r = syscall(__NR_io_uring_register, ring_fd, 11, &rr, 1);

            int l3 = socket(AF_UNIX, SOCK_STREAM, 0);
            struct sockaddr_un un;
            memset(&un, 0, sizeof(un));
            un.sun_family = AF_UNIX;
            strcpy(un.sun_path, "/tmp/iou3.sock");
            socklen_t unl = (socklen_t)(2 + strlen(un.sun_path) + 1);
            int ok = l3 >= 0 && bind(l3, (struct sockaddr *)&un, unl) == 0 &&
                     listen(l3, 4) == 0;
            int cl = socket(AF_UNIX, SOCK_STREAM, 0);
            ok = ok && cl >= 0 &&
                 connect(cl, (struct sockaddr *)&un, unl) == 0;
            sqe = get_sqe();
            sqe->opcode = 13; /* ACCEPT */
            sqe->fd = l3;
            sqe->user_data = 703;
            ok = ok && r == 0 && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(703, &cqe) == 0 && cqe.res == -1; /* EPERM */
            check("RESTRICTION_ACCEPT", ok);
            if (cl >= 0)
                close(cl);
            if (l3 >= 0)
                close(l3);
        }

        /* SQPOLL: child submits a NOP with NO enter; poller consumes. */
        {
            pid_t pid = fork();
            if (pid == 0) {
                struct io_uring_params p2;
                memset(&p2, 0, sizeof(p2));
                p2.flags = 2; /* IORING_SETUP_SQPOLL */
                p2.sq_thread_idle = 50;
                int fd2 = syscall(__NR_io_uring_setup, 8, &p2);
                int ok = fd2 >= 0;
                char *b2 = MAP_FAILED;
                struct io_uring_sqe *sq2 = MAP_FAILED;
                if (ok) {
                    int sz = (int)((p2.cq_off.cqes + p2.cq_entries * 16 + 4095) & ~4095u);
                    b2 = mmap(NULL, sz, PROT_READ | PROT_WRITE,
                              MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQ_RING);
                    sq2 = mmap(NULL, 8 * sizeof(*sq2), PROT_READ | PROT_WRITE,
                               MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQES);
                    ok = b2 != MAP_FAILED && sq2 != MAP_FAILED;
                }
                if (ok) {
                    uint32_t *arr = (uint32_t *)(b2 + p2.sq_off.array);
                    arr[0] = 0;
                    memset(&sq2[0], 0, sizeof(sq2[0]));
                    sq2[0].opcode = 0;
                    sq2[0].user_data = 777;
                    *(uint32_t *)(b2 + p2.sq_off.tail) = 1;
                    struct pollfd pfd = { .fd = fd2, .events = 1 };
                    int pr = poll(&pfd, 1, 3000);
                    uint32_t head = *(uint32_t *)(b2 + p2.cq_off.head);
                    uint32_t tail = *(uint32_t *)(b2 + p2.cq_off.tail);
                    ok = pr > 0 && head != tail;
                    if (ok) {
                        struct io_uring_cqe *cq = (void *)(b2 + p2.cq_off.cqes);
                        uint32_t m = *(uint32_t *)(b2 + p2.cq_off.ring_mask);
                        ok = cq[head & m].user_data == 777 && cq[head & m].res == 0;
                    }
                }
                printf("IOU_SQPOLL %s\n", ok ? "PASS" : "FAIL");
                fflush(stdout);
                _exit(ok ? 0 : 1);
            }
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {
            }
        }

        /* CQE32: child ring with 32-byte CQEs. */
        {
            pid_t pid = fork();
            if (pid == 0) {
                struct io_uring_params p2;
                memset(&p2, 0, sizeof(p2));
                p2.flags = 1 << 11; /* IORING_SETUP_CQE32 */
                int fd2 = syscall(__NR_io_uring_setup, 8, &p2);
                int ok = fd2 >= 0;
                char *b2 = MAP_FAILED;
                struct io_uring_sqe *sq2 = MAP_FAILED;
                if (ok) {
                    int sz = (int)((p2.cq_off.cqes + p2.cq_entries * 32 + 4095) & ~4095u);
                    b2 = mmap(NULL, sz, PROT_READ | PROT_WRITE,
                              MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQ_RING);
                    sq2 = mmap(NULL, 8 * sizeof(*sq2), PROT_READ | PROT_WRITE,
                               MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQES);
                    ok = b2 != MAP_FAILED && sq2 != MAP_FAILED;
                }
                if (ok) {
                    uint32_t *arr = (uint32_t *)(b2 + p2.sq_off.array);
                    arr[0] = 0;
                    memset(&sq2[0], 0, sizeof(sq2[0]));
                    sq2[0].opcode = 0;
                    sq2[0].user_data = 778;
                    *(uint32_t *)(b2 + p2.sq_off.tail) = 1;
                    long er = syscall(__NR_io_uring_enter, fd2, 1, 1,
                                      IORING_ENTER_GETEVENTS, (void *)0);
                    uint32_t head = *(uint32_t *)(b2 + p2.cq_off.head);
                    uint32_t tail = *(uint32_t *)(b2 + p2.cq_off.tail);
                    uint32_t m = *(uint32_t *)(b2 + p2.cq_off.ring_mask);
                    char *ent = b2 + p2.cq_off.cqes + (head & m) * 32;
                    ok = er == 1 && head != tail &&
                         *(uint64_t *)ent == 778 && *(int32_t *)(ent + 8) == 0;
                }
                printf("IOU_CQE32 %s\n", ok ? "PASS" : "FAIL");
                fflush(stdout);
                _exit(ok ? 0 : 1);
            }
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {
            }
        }
    }

    /* Case 8 (Task 8): SQE submission accounting, fork during an
     * in-flight blocking read, CQ overflow backpressure (child ring),
     * close(ring fd) cancelling queued work (child ring). */
    {
        struct io_uring_sqe *sqe;
        struct io_uring_cqe cqe;

        /* enter(to_submit=0) submits nothing; enter(to_submit=8)
         * with one SQE pending submits exactly 1. */
        sqe = get_sqe();
        sqe->opcode = 0; /* NOP */
        sqe->user_data = 830;
        int r0 = enter_submit(0, 0, 0);
        int r1 = enter_submit(8, 1, IORING_ENTER_GETEVENTS);
        int ok = r0 == 0 && r1 == 1 && wait_ud(830, &cqe) == 0 && cqe.res == 0;
        check("SQE_ACCOUNTING", ok);

        /* Fork while a READV on an empty pipe is in flight in a
         * worker: child exits immediately; parent's read completes
         * with data written after the fork. */
        {
            static char fbuf[32];
            int pf4[2] = {-1, -1};
            ok = pipe(pf4) == 0;
            sqe = get_sqe();
            sqe->opcode = 1; /* READV */
            sqe->fd = pf4[0];
            sqe->addr = (uint64_t)fbuf;
            sqe->len = sizeof(fbuf);
            sqe->user_data = 810;
            ok = ok && enter_submit(1, 0, 0) == 1;
            pid_t pid = fork();
            if (pid == 0)
                _exit(7);
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {
            }
            ok = ok && write(pf4[1], "forkdata", 8) == 8 &&
                 wait_ud(810, &cqe) == 0 && cqe.res == 8 &&
                 memcmp(fbuf, "forkdata", 8) == 0;
            check("FORK_INFLIGHT", ok);
            if (pf4[0] >= 0) { close(pf4[0]); close(pf4[1]); }
        }

        /* CQ overflow: 8-entry CQ, 8 NOPs. First enter posts what
         * fits (overflow counter bumps, nothing dropped); after
         * draining, the rest posts. Every ud arrives exactly once. */
        {
            pid_t pid = fork();
            if (pid == 0) {
                struct io_uring_params p2;
                memset(&p2, 0, sizeof(p2));
                p2.flags = 8; /* IORING_SETUP_CQSIZE */
                p2.cq_entries = 8;
                int fd2 = syscall(__NR_io_uring_setup, 8, &p2);
                int ok = fd2 >= 0;
                char *b2 = MAP_FAILED;
                struct io_uring_sqe *sq2 = MAP_FAILED;
                if (ok) {
                    int sz = (int)((p2.cq_off.cqes + p2.cq_entries * 16 + 4095) & ~4095u);
                    b2 = mmap(NULL, sz, PROT_READ | PROT_WRITE,
                              MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQ_RING);
                    sq2 = mmap(NULL, 8 * sizeof(*sq2), PROT_READ | PROT_WRITE,
                               MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQES);
                    ok = b2 != MAP_FAILED && sq2 != MAP_FAILED;
                }
                int seen[8] = {0};
                int nseen = 0;
                uint32_t overflow1 = 0;
                long er1 = -1, er2 = -1;
                if (ok) {
                    uint32_t *arr = (uint32_t *)(b2 + p2.sq_off.array);
                    for (int i = 0; i < 8; i++) {
                        arr[i] = i;
                        memset(&sq2[i], 0, sizeof(sq2[i]));
                        sq2[i].opcode = 0;
                        sq2[i].user_data = 800 + i;
                    }
                    *(uint32_t *)(b2 + p2.sq_off.tail) = 8;
                    er1 = syscall(__NR_io_uring_enter, fd2, 8, 0, 0, (void *)0);
                    overflow1 = *(uint32_t *)(b2 + p2.cq_off.overflow);
                    struct io_uring_cqe *cq = (void *)(b2 + p2.cq_off.cqes);
                    uint32_t cm = *(uint32_t *)(b2 + p2.cq_off.ring_mask);
                    uint32_t ch = 0;
                    for (int phase = 0; phase < 2; phase++) {
                        uint32_t tail = *(uint32_t *)(b2 + p2.cq_off.tail);
                        while (ch != tail) {
                            struct io_uring_cqe c = cq[ch & cm];
                            if (c.user_data >= 800 && c.user_data < 808 &&
                                !seen[c.user_data - 800]) {
                                seen[c.user_data - 800] = 1;
                                nseen++;
                            }
                            ch++;
                        }
                        *(uint32_t *)(b2 + p2.cq_off.head) = ch;
                        if (phase == 0)
                            er2 = syscall(__NR_io_uring_enter, fd2, 8, 0, 0, (void *)0);
                    }
                    ok = er1 >= 1 && er2 >= 1 && nseen == 8 && overflow1 > 0;
                }
                printf("IOU_CQ_OVERFLOW %s\n", ok ? "PASS" : "FAIL");
                fflush(stdout);
                _exit(ok ? 0 : 1);
            }
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {
            }
        }

        /* close(ring fd) with queued work: the still-queued third
         * READV completes -ECANCELED on the (still mapped) CQ. */
        {
            pid_t pid = fork();
            if (pid == 0) {
                static char cbuf[64];
                struct io_uring_params p2;
                memset(&p2, 0, sizeof(p2));
                int fd2 = syscall(__NR_io_uring_setup, 8, &p2);
                int ok = fd2 >= 0;
                char *b2 = MAP_FAILED;
                struct io_uring_sqe *sq2 = MAP_FAILED;
                int pf5[2] = {-1, -1};
                if (ok) {
                    int sz = (int)((p2.cq_off.cqes + p2.cq_entries * 16 + 4095) & ~4095u);
                    b2 = mmap(NULL, sz, PROT_READ | PROT_WRITE,
                              MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQ_RING);
                    sq2 = mmap(NULL, 8 * sizeof(*sq2), PROT_READ | PROT_WRITE,
                               MAP_SHARED | MAP_POPULATE, fd2, IORING_OFF_SQES);
                    ok = b2 != MAP_FAILED && sq2 != MAP_FAILED && pipe(pf5) == 0;
                }
                long er = -1;
                int found = 0;
                if (ok) {
                    uint32_t *arr = (uint32_t *)(b2 + p2.sq_off.array);
                    for (int i = 0; i < 3; i++) {
                        arr[i] = i;
                        memset(&sq2[i], 0, sizeof(sq2[i]));
                        sq2[i].opcode = 1; /* READV */
                        sq2[i].fd = pf5[0];
                        sq2[i].addr = (uint64_t)(cbuf + i * 16);
                        sq2[i].len = 16;
                        sq2[i].user_data = 820 + i;
                    }
                    *(uint32_t *)(b2 + p2.sq_off.tail) = 3;
                    er = syscall(__NR_io_uring_enter, fd2, 3, 0, 0, (void *)0);
                    usleep(100000);
                    close(fd2);
                    struct io_uring_cqe *cq = (void *)(b2 + p2.cq_off.cqes);
                    uint32_t cm = *(uint32_t *)(b2 + p2.cq_off.ring_mask);
                    uint32_t ch = 0;
                    for (int iter = 0; iter < 200 && !found; iter++) {
                        uint32_t tail = *(uint32_t *)(b2 + p2.cq_off.tail);
                        while (ch != tail) {
                            struct io_uring_cqe c = cq[ch & cm];
                            if (c.user_data == 822 && c.res == -125)
                                found = 1;
                            ch++;
                        }
                        if (!found)
                            usleep(10000);
                    }
                    ok = er == 3 && found;
                }
                printf("IOU_CLOSE_CANCEL %s\n", ok ? "PASS" : "FAIL");
                fflush(stdout);
                _exit(ok ? 0 : 1);
            }
            int st = 0;
            while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {
            }
        }
    }

    /* Case 9 (coverage): remaining 6.12 opcodes — FILES_UPDATE,
     * EPOLL_CTL/WAIT, SPLICE, TEE, RENAMEAT/UNLINKAT/MKDIRAT/
     * SYMLINKAT/LINKAT, xattr group (-EOPNOTSUPP on this fs), WAITID,
     * FUTEX_WAIT/WAKE/WAITV, FIXED_FD_INSTALL. */
    {
        struct io_uring_sqe *sqe;
        struct io_uring_cqe cqe;
        int ok;

        /* FILES_UPDATE (op 20): addr=fds len=nr off=offset. */
        {
            int sv[2] = {-1, -1};
            ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
            int files[1] = {sv[0]};
            long r = syscall(__NR_io_uring_register, ring_fd, 2, files, 1);
            int upd[1] = {sv[1]};
            sqe = get_sqe();
            sqe->opcode = 20;
            sqe->fd = -1;
            sqe->addr = (uint64_t)upd;
            sqe->len = 1;
            sqe->off = 0;
            sqe->user_data = 900;
            char b[8] = {0};
            ok = ok && r == 1 && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(900, &cqe) == 0 && cqe.res == 1;
            sqe = get_sqe();
            sqe->opcode = 26; /* SEND */
            sqe->flags = 1;
            sqe->fd = 0;
            sqe->addr = (uint64_t)"fu9";
            sqe->len = 3;
            sqe->user_data = 901;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(901, &cqe) == 0 && cqe.res == 3 &&
                 read(sv[0], b, 3) == 3 && memcmp(b, "fu9", 3) == 0;
            check("FILES_UPDATE_OP", ok);
            if (sv[0] >= 0) { close(sv[0]); close(sv[1]); }
        }

        /* EPOLL_CTL (29) + EPOLL_WAIT (59). */
        {
            int epfd = epoll_create1(0);
            int pf9[2] = {-1, -1};
            ok = epfd >= 0 && pipe(pf9) == 0;
            struct epoll_event ev = { .events = EPOLLIN, .data = { .u64 = 0x1234 } };
            sqe = get_sqe();
            sqe->opcode = 29; /* EPOLL_CTL */
            sqe->fd = epfd;
            sqe->addr = (uint64_t)&ev;
            sqe->len = 1; /* EPOLL_CTL_ADD */
            sqe->off = pf9[0];
            sqe->user_data = 902;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(902, &cqe) == 0 && cqe.res == 0;
            check("EPOLL_CTL", ok);

            static struct epoll_event evs[2];
            sqe = get_sqe();
            sqe->opcode = 59; /* EPOLL_WAIT */
            sqe->fd = epfd;
            sqe->addr = (uint64_t)evs;
            sqe->len = 2;
            sqe->user_data = 903;
            ok = enter_submit(1, 0, 0) == 1 && write(pf9[1], "e", 1) == 1 &&
                 wait_ud(903, &cqe) == 0 && cqe.res == 1 &&
                 evs[0].data.u64 == 0x1234;
            check("EPOLL_WAIT", ok);
            if (pf9[0] >= 0) { close(pf9[0]); close(pf9[1]); }
            if (epfd >= 0)
                close(epfd);
        }

        /* SPLICE (30): file -> pipe. fd=fd_out(file_index=fd_in). */
        {
            int pf9[2] = {-1, -1};
            int tfd = open("/tmp/iou_splice.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
            ok = tfd >= 0 && pipe(pf9) == 0 &&
                 write(tfd, "splice-data", 11) == 11 && lseek(tfd, 0, SEEK_SET) == 0;
            sqe = get_sqe();
            sqe->opcode = 30;
            sqe->fd = pf9[1];
            sqe->addr = 0; /* splice_off_in */
            sqe->len = 11;
            sqe->off = (uint64_t)-1; /* off_out ignored for pipe */
            sqe->file_index = tfd;   /* splice_fd_in */
            sqe->user_data = 904;
            char b[16] = {0};
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(904, &cqe) == 0 && cqe.res == 11 &&
                 read(pf9[0], b, 11) == 11 && memcmp(b, "splice-data", 11) == 0;
            check("SPLICE_OP", ok);
            if (tfd >= 0)
                close(tfd);
            if (pf9[0] >= 0) { close(pf9[0]); close(pf9[1]); }
        }

        /* TEE (33): pipe -> pipe, input preserved. */
        {
            int pin[2] = {-1, -1}, pout[2] = {-1, -1};
            ok = pipe(pin) == 0 && pipe(pout) == 0 &&
                 write(pin[1], "tee!", 4) == 4;
            sqe = get_sqe();
            sqe->opcode = 33;
            sqe->fd = pout[1];
            sqe->len = 4;
            sqe->file_index = pin[0];
            sqe->user_data = 905;
            char b1[8] = {0}, b2[8] = {0};
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(905, &cqe) == 0 && cqe.res == 4 &&
                 read(pin[0], b1, 4) == 4 && memcmp(b1, "tee!", 4) == 0 &&
                 read(pout[0], b2, 4) == 4 && memcmp(b2, "tee!", 4) == 0;
            check("TEE_OP", ok);
            if (pin[0] >= 0) { close(pin[0]); close(pin[1]); }
            if (pout[0] >= 0) { close(pout[0]); close(pout[1]); }
        }

        /* Pathname group: RENAMEAT/MKDIRAT/SYMLINKAT/LINKAT/UNLINKAT. */
        {
            int tfd = open("/tmp/iou_old.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
            ok = tfd >= 0;
            if (tfd >= 0)
                close(tfd);

            sqe = get_sqe();
            sqe->opcode = 35; /* RENAMEAT */
            sqe->fd = -100;
            sqe->addr = (uint64_t)"/tmp/iou_old.txt";
            sqe->len = (uint32_t)-100;
            sqe->off = (uint64_t)"/tmp/iou_new.txt";
            sqe->user_data = 906;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(906, &cqe) == 0 && cqe.res == 0 &&
                 access("/tmp/iou_new.txt", F_OK) == 0;
            check("RENAMEAT_OP", ok);

            sqe = get_sqe();
            sqe->opcode = 37; /* MKDIRAT */
            sqe->fd = -100;
            sqe->addr = (uint64_t)"/tmp/iou_dir";
            sqe->len = 0755;
            sqe->user_data = 907;
            struct stat st;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(907, &cqe) == 0 && cqe.res == 0 &&
                 stat("/tmp/iou_dir", &st) == 0 && S_ISDIR(st.st_mode);
            check("MKDIRAT_OP", ok);

            sqe = get_sqe();
            sqe->opcode = 38; /* SYMLINKAT: addr=target off=linkpath */
            sqe->fd = -100;
            sqe->addr = (uint64_t)"/tmp/iou_new.txt";
            sqe->off = (uint64_t)"/tmp/iou_link";
            sqe->user_data = 908;
            char lb[64] = {0};
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(908, &cqe) == 0 && cqe.res == 0 &&
                 readlink("/tmp/iou_link", lb, sizeof(lb) - 1) > 0 &&
                 strcmp(lb, "/tmp/iou_new.txt") == 0;
            check("SYMLINKAT_OP", ok);

            sqe = get_sqe();
            sqe->opcode = 39; /* LINKAT */
            sqe->fd = -100;
            sqe->addr = (uint64_t)"/tmp/iou_new.txt";
            sqe->len = (uint32_t)-100;
            sqe->off = (uint64_t)"/tmp/iou_hard";
            sqe->user_data = 909;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(909, &cqe) == 0 && cqe.res == 0 &&
                 access("/tmp/iou_hard", F_OK) == 0;
            check("LINKAT_OP", ok);

            sqe = get_sqe();
            sqe->opcode = 36; /* UNLINKAT */
            sqe->fd = -100;
            sqe->addr = (uint64_t)"/tmp/iou_new.txt";
            sqe->user_data = 910;
            errno = 0;
            ok = enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(910, &cqe) == 0 && cqe.res == 0 &&
                 access("/tmp/iou_new.txt", F_OK) != 0 && errno == ENOENT;
            check("UNLINKAT_OP", ok);
        }

        /* xattr group: no xattr support on this fs -> -EOPNOTSUPP. */
        {
            int xf = open("/tmp/iou_hard", O_RDWR);
            char vb[8] = {0};
            ok = xf >= 0;
            sqe = get_sqe();
            sqe->opcode = 41; /* FSETXATTR */
            sqe->fd = xf;
            sqe->addr = (uint64_t)"user.x";
            sqe->off = (uint64_t)"v";
            sqe->len = 1;
            sqe->user_data = 911;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(911, &cqe) == 0 && cqe.res == -95;
            sqe = get_sqe();
            sqe->opcode = 43; /* FGETXATTR */
            sqe->fd = xf;
            sqe->addr = (uint64_t)"user.x";
            sqe->off = (uint64_t)vb;
            sqe->len = sizeof(vb);
            sqe->user_data = 912;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(912, &cqe) == 0 && cqe.res == -95;
            sqe = get_sqe();
            sqe->opcode = 42; /* SETXATTR */
            sqe->fd = 0;
            sqe->addr = (uint64_t)"user.x";
            sqe->off = (uint64_t)"v";
            sqe->len = 1;
            sqe->addr3 = (uint64_t)"/tmp/iou_hard";
            sqe->user_data = 913;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(913, &cqe) == 0 && cqe.res == -95;
            sqe = get_sqe();
            sqe->opcode = 44; /* GETXATTR */
            sqe->fd = 0;
            sqe->addr = (uint64_t)"user.x";
            sqe->off = (uint64_t)vb;
            sqe->len = sizeof(vb);
            sqe->addr3 = (uint64_t)"/tmp/iou_hard";
            sqe->user_data = 914;
            ok = ok && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(914, &cqe) == 0 && cqe.res == -95;
            check("XATTR_OPS", ok);
            if (xf >= 0)
                close(xf);
        }

        /* WAITID (50): P_PID child exits 42. */
        {
            /* volatile: the kernel fills this via the sqe pointer;
             * without it the compiler may cache the zero-init. */
            static volatile uint8_t si[128];
            for (int i = 0; i < 128; i++)
                si[i] = 0xFF;
            pid_t c = fork();
            if (c == 0)
                _exit(42);
            sqe = get_sqe();
            sqe->opcode = 50;
            sqe->fd = (int32_t)c;
            sqe->len = 1; /* P_PID */
            sqe->off = (uint64_t)si;
            sqe->file_index = 4; /* WEXITED */
            sqe->user_data = 915;
            ok = c > 0 && enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(915, &cqe) == 0 && cqe.res == 0 &&
                 *(int32_t *)si == 17 && *(int32_t *)(si + 8) == 1 &&
                 *(int32_t *)(si + 16) == (int32_t)c &&
                 *(int32_t *)(si + 24) == 42;
            check("WAITID_OP", ok);
        }

        /* FUTEX_WAIT (51) woken by ring FUTEX_WAKE (52). Wakes are
         * edge-triggered: retry until the waiter CQE lands (a wake
         * that lands before the worker parks is legitimately lost). */
        {
            static uint32_t fw;
            sqe = get_sqe();
            sqe->opcode = 51;
            sqe->fd = 128; /* FUTEX_PRIVATE_FLAG */
            sqe->addr = (uint64_t)&fw;
            sqe->off = 0;
            sqe->addr3 = ~0ULL;
            sqe->user_data = 916;
            ok = enter_submit(1, 0, 0) == 1;
            int wok = 0, maxwake = 0;
            struct io_uring_cqe cw;
            for (int a = 0; a < 12 && !wok; a++) {
                struct io_uring_cqe t;
                if (wait_cqe(&t, 100) == 0) {
                    if (t.user_data == 916) {
                        wok = 1;
                        cqe = t;
                    } else if (stash_n < 16) {
                        stash[stash_n++] = t;
                    }
                }
                if (wok)
                    break;
                sqe = get_sqe();
                sqe->opcode = 52; /* FUTEX_WAKE */
                sqe->fd = 128;
                sqe->addr = (uint64_t)&fw;
                sqe->off = 1;
                sqe->addr3 = ~0ULL;
                sqe->user_data = 920 + a;
                if (enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                    wait_ud(920 + a, &cw) == 0 && cw.res > maxwake)
                    maxwake = cw.res;
            }
            if (!wok && wait_ud(916, &cqe) == 0 && cqe.res == 0)
                wok = 1;
            check("FUTEX_WAKE", ok && wok && maxwake == 1);
            check("FUTEX_WAIT", ok && wok && cqe.res == 0);
        }

        /* FUTEX_WAITV (53) woken by a plain futex(2) WAKE. */
        {
            static uint32_t fw2;
            struct { uint64_t val; uint64_t uaddr; uint32_t flags; uint32_t resv; } wv;
            memset(&wv, 0, sizeof(wv));
            wv.val = 0;
            wv.uaddr = (uint64_t)&fw2;
            wv.flags = 128;
            sqe = get_sqe();
            sqe->opcode = 53;
            sqe->addr = (uint64_t)&wv;
            sqe->len = 1;
            sqe->user_data = 918;
            ok = enter_submit(1, 0, 0) == 1;
            int wok2 = 0;
            for (int a = 0; a < 12 && !wok2; a++) {
                struct io_uring_cqe t;
                if (wait_cqe(&t, 100) == 0) {
                    if (t.user_data == 918) {
                        wok2 = 1;
                        cqe = t;
                    } else if (stash_n < 16) {
                        stash[stash_n++] = t;
                    }
                }
                if (wok2)
                    break;
                syscall(202, &fw2, 129, 1, (void *)0, (void *)0, 0);
            }
            if (!wok2 && wait_ud(918, &cqe) == 0 && cqe.res == 0)
                wok2 = 1;
            ok = ok && wok2 && cqe.res == 0;
            check("FUTEX_WAITV", ok);
        }

        /* FIXED_FD_INSTALL (54): install sv[1] (alloc slot), then
         * SEND through the fixed slot. */
        {
            int sv[2] = {-1, -1};
            ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
            sqe = get_sqe();
            sqe->opcode = 54;
            sqe->flags = 1; /* IOSQE_FIXED_FILE (liburing prep style) */
            sqe->fd = sv[1];
            sqe->file_index = ~0u;
            sqe->user_data = 919;
            int idx = -1;
            int er919 = enter_submit(1, 1, IORING_ENTER_GETEVENTS);
            int w919 = ok && er919 == 1 && wait_ud(919, &cqe) == 0;
            if (w919 && cqe.res >= 0)
                idx = cqe.res;
            ok = ok && w919 && idx >= 0;
            char b[8] = {0};
            sqe = get_sqe();
            sqe->opcode = 26; /* SEND */
            sqe->flags = 1;
            sqe->fd = idx;
            sqe->addr = (uint64_t)"ffi";
            sqe->len = 3;
            sqe->user_data = 920;
            ok = ok && idx >= 0 &&
                 enter_submit(1, 1, IORING_ENTER_GETEVENTS) == 1 &&
                 wait_ud(920, &cqe) == 0 && cqe.res == 3 &&
                 read(sv[0], b, 3) == 3 && memcmp(b, "ffi", 3) == 0;
            check("FIXED_FD_INSTALL_OP", ok);
            if (sv[0] >= 0) { close(sv[0]); close(sv[1]); }
        }
    }

done:
    printf("IOU_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
