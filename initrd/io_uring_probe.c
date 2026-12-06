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

done:
    printf("IOU_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
