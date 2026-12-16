/* cachestat(2) probe: empty range, after-touch counts, mincore
 * cross-check, exact single-page and mid ranges, len==0 (EOF)
 * equivalence and errno cases (EINVAL/EBADF/EFAULT).
 * Output to /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/mman.h>
#include <sys/syscall.h>

#ifndef SYS_cachestat
#define SYS_cachestat 451
#endif

#define PAGE 4096
#define NPAGES 64
#define FILE_SIZE (NPAGES * PAGE)

struct cachestat_range {
    uint64_t off;
    uint64_t len;
};

struct cachestat {
    uint64_t nr_cache;
    uint64_t nr_dirty;
    uint64_t nr_writeback;
    uint64_t nr_evicted;
    uint64_t nr_recently_evicted;
};

static int failures;

static void check(const char *name, int ok) {
    printf("CS_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int cachestat_sys(int fd, const struct cachestat_range *range,
                         struct cachestat *cstat, unsigned int flags) {
    return (int)syscall(SYS_cachestat, fd, range, cstat, flags);
}

static uint64_t nr_cache_q(int fd, uint64_t off, uint64_t len) {
    struct cachestat_range range = {off, len};
    struct cachestat cstat;
    memset(&cstat, 0, sizeof(cstat));
    if (cachestat_sys(fd, &range, &cstat, 0) != 0)
        return UINT64_MAX;
    return cstat.nr_cache;
}

int main(void) {
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        if (sfd > 2)
            close(sfd);
    }
    printf("CS_START\n");
    fflush(stdout);

    int fd = open("/tmp/cs.bin", O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (fd < 0) {
        printf("CS_OPEN_FAIL errno=%d\n", errno);
        printf("CS_DONE failures=1\n");
        printf("CS_RC=1\n");
        fflush(stdout);
        return 1;
    }

    /* 256 KiB of patterned data: 64 pages. */
    char buf[PAGE];
    int ok = 1;
    for (int i = 0; i < NPAGES && ok; i++) {
        memset(buf, 'A' + (i % 26), sizeof(buf));
        if (write(fd, buf, sizeof(buf)) != (ssize_t)sizeof(buf))
            ok = 0;
    }
    if (!ok) {
        printf("CS_WRITE_FAIL errno=%d\n", errno);
        printf("CS_DONE failures=1\n");
        printf("CS_RC=1\n");
        fflush(stdout);
        return 1;
    }

    check("EMPTY", nr_cache_q(fd, 0, 0) == 0);

    char *m = mmap(NULL, FILE_SIZE, PROT_READ, MAP_PRIVATE, fd, 0);
    int mapped = m != MAP_FAILED;
    if (mapped) {
        volatile char c = m[0];
        (void)c;
    }
    uint64_t after = nr_cache_q(fd, 0, 0);
    check("AFTER_TOUCH", mapped && after > 0 && after <= (uint64_t)NPAGES);

    if (mapped) {
        for (int i = 0; i < NPAGES; i++) {
            volatile char c = m[i * PAGE];
            (void)c;
        }
    }
    unsigned char vec[NPAGES];
    memset(vec, 0, sizeof(vec));
    int mc = mapped ? mincore(m, FILE_SIZE, vec) : -1;
    int present = 0;
    for (int i = 0; i < NPAGES; i++)
        present += vec[i] & 1;
    uint64_t all = nr_cache_q(fd, 0, 0);
    check("GE_MINCORE", mc == 0 && present == NPAGES && all >= (uint64_t)present);

    check("RANGE_PAGE0", nr_cache_q(fd, 0, PAGE) == 1);
    check("RANGE_MID", nr_cache_q(fd, 65536, 65536) == 16);

    uint64_t eof_zero = nr_cache_q(fd, 0, 0);
    uint64_t eof_size = nr_cache_q(fd, 0, FILE_SIZE);
    check("EOF_RANGE", eof_zero != UINT64_MAX && eof_zero == eof_size);

    struct cachestat_range r0 = {0, 0};
    struct cachestat c0;
    memset(&c0, 0, sizeof(c0));
    errno = 0;
    check("FLAGS_EINVAL", cachestat_sys(fd, &r0, &c0, 1) == -1 && errno == EINVAL);
    errno = 0;
    check("BAD_FD_EBADF", cachestat_sys(-1, &r0, &c0, 0) == -1 && errno == EBADF);
    errno = 0;
    check("BAD_RANGE_EFAULT",
          cachestat_sys(fd, (const struct cachestat_range *)0xdead0000, &c0, 0) == -1 &&
              errno == EFAULT);
    errno = 0;
    check("BAD_CSTAT_EFAULT",
          cachestat_sys(fd, &r0, (struct cachestat *)0xdead0000, 0) == -1 &&
              errno == EFAULT);

    if (mapped)
        munmap(m, FILE_SIZE);
    close(fd);

    printf("CS_DONE failures=%d\n", failures);
    int rc = failures ? 1 : 0;
    printf("CS_RC=%d\n", rc);
    fflush(stdout);
    return rc;
}
