/* LTP-derived msync/mincore/madvise probe -- ORIGINAL code modelling LTP
 * semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   msync01  msync of part of a shared mapping writes the data to the file
 *   msync02  MS_INVALIDATE succeeds on a shared mapping
 *   mincore01 errno cases: unaligned address EINVAL, bad vector EFAULT,
 *            unmapped address ENOMEM
 *   mincore02 residency bits: a page is not resident before its first
 *            touch and is resident after it
 *   madvise01 accepted advice values return 0
 *   madvise02 MADV_DONTNEED: anon content is discarded (zero again);
 *            a private file mapping re-reads the file content; invalid
 *            advice EINVAL, unmapped range ENOMEM
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <sys/mman.h>
#include <sys/stat.h>

#define TMPFILE "/tmp/ltp_memadv_file"

static int make_file(size_t len, char fill)
{
    int fd = open(TMPFILE, O_RDWR | O_CREAT | O_TRUNC, 0666);
    char buf[4096];
    size_t done = 0;

    if (fd < 0)
        return -1;
    memset(buf, fill, sizeof(buf));
    while (done < len) {
        size_t chunk = len - done < sizeof(buf) ? len - done : sizeof(buf);

        if (write(fd, buf, chunk) != (ssize_t)chunk) {
            close(fd);
            return -1;
        }
        done += chunk;
    }
    return fd;
}

int main(void)
{
    long ps = sysconf(_SC_PAGESIZE);
    ltp_serial();

    int ok;
    char *p;

    /* ---- msync01: write through a shared mapping, sync, read file ---- */
    int fd = make_file(2 * ps, 'A');
    p = fd >= 0 ? mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
                : MAP_FAILED;
    ok = p != MAP_FAILED;
    if (ok) {
        char got[8] = {0};

        memcpy(p + ps, "SYNCED", 6);
        ok = msync(p + ps, 6, MS_SYNC) == 0 &&
             pread(fd, got, 6, ps) == 6 && memcmp(got, "SYNCED", 6) == 0;
        munmap(p, 2 * ps);
    }
    ltp_check("MSYNC_WRITEBACK", ok);

    /* ---- msync02: MS_INVALIDATE (and MS_ASYNC) succeed ---- */
    p = fd >= 0 ? mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
                : MAP_FAILED;
    ok = p != MAP_FAILED && msync(p, 2 * ps, MS_INVALIDATE) == 0 &&
         msync(p, 2 * ps, MS_ASYNC) == 0;
    if (p != MAP_FAILED)
        munmap(p, 2 * ps);
    ltp_check("MSYNC_INVALIDATE", ok);

    /* ---- msync errno cases ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        ok = msync(p + 1, ps, MS_SYNC) == -1 && errno == EINVAL;
        errno = 0;
        ok = ok && msync((void *)0x7000dead0000UL, ps, MS_SYNC) == -1 &&
             errno == ENOMEM;
        errno = 0;
        ok = ok && msync(p, ps, MS_ASYNC | MS_SYNC) == -1 && errno == EINVAL;
        munmap(p, ps);
    }
    ltp_check("MSYNC_ERRNOS", ok);

    /* ---- mincore02: residency bits follow the first touch ---- */
    p = mmap(NULL, 2 * ps, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        unsigned char vec[2] = {0xff, 0xff};

        ok = mincore(p, 2 * ps, vec) == 0 && (vec[0] & 1) == 0 &&
             (vec[1] & 1) == 0;
        volatile char c = p[0];

        (void)c;
        ok = ok && mincore(p, 2 * ps, vec) == 0 && (vec[0] & 1) == 1 &&
             (vec[1] & 1) == 0;
        munmap(p, 2 * ps);
    }
    ltp_check("MINCORE_BITS", ok);

    /* ---- mincore01: errno cases ---- */
    p = mmap(NULL, ps, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        unsigned char vec[1];

        errno = 0;
        ok = mincore(p + 1, ps, vec) == -1 && errno == EINVAL;
        errno = 0;
        ok = ok && mincore(p, ps, (unsigned char *)0xdead0000UL) == -1 &&
             errno == EFAULT;
        errno = 0;
        ok = ok && mincore((void *)0x7000dead0000UL, ps, vec) == -1 &&
             errno == ENOMEM;
        munmap(p, ps);
    }
    ltp_check("MINCORE_ERRNOS", ok);

    /* ---- madvise01: accepted advice values return 0 ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED && madvise(p, ps, MADV_NORMAL) == 0 &&
         madvise(p, ps, MADV_RANDOM) == 0 &&
         madvise(p, ps, MADV_SEQUENTIAL) == 0 &&
         madvise(p, ps, MADV_WILLNEED) == 0;
    if (p != MAP_FAILED)
        munmap(p, ps);
    ltp_check("MADV_ADVICE_OK", ok);

    /* ---- madvise02: DONTNEED on anon discards the content ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        memset(p, 0x5a, ps);
        ok = madvise(p, ps, MADV_DONTNEED) == 0 && p[0] == 0 && p[ps - 1] == 0;
        p[0] = 7; /* the mapping is still usable */
        ok = ok && p[0] == 7;
        munmap(p, ps);
    }
    ltp_check("MADV_DONTNEED_ANON", ok);

    /* ---- madvise02: DONTNEED on a private file mapping re-reads the
     * file (a private dirty page is discarded, not kept) ---- */
    fd = make_file(ps, 'A');
    p = fd >= 0 ? mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0)
                : MAP_FAILED;
    ok = p != MAP_FAILED;
    if (ok) {
        p[0] = 'B';
        ok = p[0] == 'B' && madvise(p, ps, MADV_DONTNEED) == 0 && p[0] == 'A';
        munmap(p, ps);
    }
    ltp_check("MADV_DONTNEED_FILE", ok);
    if (fd >= 0)
        close(fd);

    /* ---- madvise02: errno cases ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        ok = madvise(p, ps, 9999) == -1 && errno == EINVAL;
        errno = 0;
        ok = ok && madvise((void *)0x7000dead0000UL, ps, MADV_NORMAL) == -1 &&
             errno == ENOMEM;
        munmap(p, ps);
    }
    ltp_check("MADV_ERRNOS", ok);

    unlink(TMPFILE);
    return ltp_done();
}
