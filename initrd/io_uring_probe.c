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
#include <sys/socket.h>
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
    sq_ring = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                   ring_fd, IORING_OFF_SQ_RING);
    cq_ring = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                   ring_fd, IORING_OFF_CQ_RING);
    sqes = mmap(NULL, p.sq_entries * sizeof(struct io_uring_sqe),
                PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE,
                ring_fd, IORING_OFF_SQES);
    if (sq_ring == MAP_FAILED || cq_ring == MAP_FAILED || sqes == MAP_FAILED)
        return -1;
    sq_mask = *sq_ring; /* ring_mask at +8 -> read via offsets below */
    sq_mask = sq_ring[p.sq_off.ring_mask / 4];
    cq_mask = cq_ring[p.cq_off.ring_mask / 4];
    cqes = (struct io_uring_cqe *)((char *)cq_ring + p.cq_off.cqes);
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

done:
    printf("IOU_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
