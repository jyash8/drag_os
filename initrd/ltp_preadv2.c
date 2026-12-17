/* LTP-derived preadv2/pwritev2 probe -- ORIGINAL code modelling LTP
 * semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   preadv201   offset != -1 reads at that offset and leaves the file
 *               position alone; offset == -1 uses and advances it;
 *               iovcnt 2 with a zero-length second iovec; unaligned offset
 *   preadv202   EINVAL for a negative iov_len and iovcnt, EOPNOTSUPP for
 *               an unknown RWF_ flag, EFAULT, EBADF, EISDIR, ESPIPE
 *   pwritev201  same offset shapes for pwritev2
 *   pwritev202  errno shapes for pwritev2 (plus RWF_APPEND of
 *               pwritev2(2): write at EOF, cursor untouched)
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>

#ifndef RWF_APPEND
#define RWF_APPEND 0x10
#endif

#define TMPFILE "/tmp/ltp_preadv2_file"
#define CHUNK 64

static int make_data_file(void)
{
    int fd = open(TMPFILE, O_RDWR | O_CREAT | O_TRUNC, 0666);
    char buf[2 * CHUNK];

    if (fd < 0)
        return -1;
    memset(buf, 'a', CHUNK);
    memset(buf + CHUNK, 'b', CHUNK);
    if (write(fd, buf, sizeof(buf)) != (ssize_t)sizeof(buf)) {
        close(fd);
        return -1;
    }
    return fd;
}

static int all_char(const char *p, int n, char c)
{
    int i;

    for (i = 0; i < n; i++)
        if (p[i] != c)
            return 0;
    return 1;
}

int main(void)
{
    ltp_serial();

    long ps = sysconf(_SC_PAGESIZE);
    int fd = make_data_file();
    int ok = fd >= 0, n;
    char buf[2 * CHUNK];
    struct iovec iov[2];

    /* ---- preadv201: offset read leaves the file position alone ---- */
    memset(buf, 0, sizeof(buf));
    iov[0].iov_base = buf;
    iov[0].iov_len = CHUNK;
    lseek(fd, 0, SEEK_SET);
    n = preadv2(fd, iov, 1, 0, 0);
    ok = ok && n == CHUNK && all_char(buf, CHUNK, 'a') &&
         lseek(fd, 0, SEEK_CUR) == 0;
    ltp_check("PREADV2_OFFSET", ok);

    /* ---- preadv201: iovcnt 2, second iovec empty ---- */
    memset(buf, 0, sizeof(buf));
    iov[1].iov_base = NULL;
    iov[1].iov_len = 0;
    n = preadv2(fd, iov, 2, 0, 0);
    ltp_check("PREADV2_IOVCNT2", n == CHUNK && all_char(buf, CHUNK, 'a'));

    /* ---- preadv201: unaligned offset ---- */
    memset(buf, 0, sizeof(buf));
    n = preadv2(fd, iov, 1, CHUNK * 3 / 2, 0);
    ltp_check("PREADV2_UNALIGNED_OFF",
              n == CHUNK / 2 && all_char(buf, CHUNK / 2, 'b'));

    /* ---- preadv201: offset -1 uses and advances the cursor ---- */
    memset(buf, 0, sizeof(buf));
    lseek(fd, 0, SEEK_SET);
    n = preadv2(fd, iov, 1, -1, 0);
    ok = n == CHUNK && all_char(buf, CHUNK, 'a') && lseek(fd, 0, SEEK_CUR) == CHUNK;
    memset(buf, 0, sizeof(buf));
    n = preadv2(fd, iov, 1, -1, 0);
    ok = ok && n == CHUNK && all_char(buf, CHUNK, 'b') &&
         lseek(fd, 0, SEEK_CUR) == 2 * CHUNK;
    ltp_check("PREADV2_CURSOR", ok);

    /* ---- preadv202: argument errnos ---- */
    char *guard = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

    ok = guard != MAP_FAILED && mprotect(guard + ps, ps, PROT_NONE) == 0;
    struct iovec badlen = {guard + ps - CHUNK, (size_t)-1};

    errno = 0;
    ok = ok && preadv2(fd, &badlen, 1, 0, 0) == -1 && errno == EINVAL;
    ltp_check("PREADV2_EINVAL_IOVLEN", ok);
    if (guard != MAP_FAILED)
        munmap(guard, 2 * ps);

    iov[0].iov_base = buf;
    iov[0].iov_len = CHUNK;
    errno = 0;
    ok = preadv2(fd, iov, -1, 0, 0) == -1 && errno == EINVAL;
    ltp_check("PREADV2_EINVAL_IOVCNT", ok);

    errno = 0;
    ok = preadv2(fd, iov, 1, 0, -1) == -1 && errno == EOPNOTSUPP;
    ltp_check("PREADV2_EOPNOTSUPP_FLAG", ok);

    errno = 0;
    ok = preadv2(-1, iov, 1, 0, 0) == -1 && errno == EBADF;
    ltp_check("PREADV2_EBADF_BADFD", ok);

    int wfd = open(TMPFILE, O_WRONLY);

    errno = 0;
    ok = wfd >= 0 && preadv2(wfd, iov, 1, 0, 0) == -1 && errno == EBADF;
    ltp_check("PREADV2_EBADF_WRONLY", ok);
    if (wfd >= 0)
        close(wfd);

    int dfd = open("/", O_RDONLY);

    errno = 0;
    ok = dfd >= 0 && preadv2(dfd, iov, 1, 0, 0) == -1 && errno == EISDIR;
    ltp_check("PREADV2_EISDIR", ok);
    if (dfd >= 0)
        close(dfd);

    int pp[2] = {-1, -1};

    ok = pipe(pp) == 0;
    errno = 0;
    ok = ok && preadv2(pp[0], iov, 1, 0, 0) == -1 && errno == ESPIPE;
    ltp_check("PREADV2_ESPIPE", ok);

    errno = 0;
    iov[0].iov_base = (void *)0xdead0000UL;
    ok = preadv2(fd, iov, 1, 0, 0) == -1 && errno == EFAULT;
    ltp_check("PREADV2_EFAULT", ok);
    iov[0].iov_base = buf;

    /* ---- pwritev201: offset write leaves the file position alone ---- */
    lseek(fd, CHUNK, SEEK_SET);
    iov[0].iov_len = 2;
    memcpy(buf, "ZZ", 2);
    n = pwritev2(fd, iov, 1, 0, 0);
    char rb[4] = {0};
    ok = n == 2 && lseek(fd, 0, SEEK_CUR) == CHUNK && pread(fd, rb, 2, 0) == 2 &&
         memcmp(rb, "ZZ", 2) == 0;
    ltp_check("PWRITEV2_OFFSET", ok);

    /* ---- pwritev201: offset -1 writes at and advances the cursor ---- */
    lseek(fd, 0, SEEK_SET);
    memcpy(buf, "QQ", 2);
    n = pwritev2(fd, iov, 1, -1, 0);
    memset(rb, 0, sizeof(rb));
    ok = n == 2 && lseek(fd, 0, SEEK_CUR) == 2 && pread(fd, rb, 2, 0) == 2 &&
         memcmp(rb, "QQ", 2) == 0;
    ltp_check("PWRITEV2_CURSOR", ok);

    /* ---- pwritev2: RWF_APPEND writes at EOF, cursor untouched ---- */
    struct stat st;

    lseek(fd, 0, SEEK_SET);
    stat(TMPFILE, &st);
    memcpy(buf, "TAIL", 4);
    iov[0].iov_len = 4;
    n = pwritev2(fd, iov, 1, 0, RWF_APPEND);
    memset(rb, 0, sizeof(rb));
    ok = n == 4 && lseek(fd, 0, SEEK_CUR) == 0 &&
         pread(fd, rb, 4, st.st_size) == 4 && memcmp(rb, "TAIL", 4) == 0;
    ltp_check("PWRITEV2_APPEND", ok);

    /* ---- pwritev202: argument errnos ---- */
    char *wguard = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

    ok = wguard != MAP_FAILED && mprotect(wguard + ps, ps, PROT_NONE) == 0;
    struct iovec wbadlen = {wguard + ps - CHUNK, (size_t)-1};

    errno = 0;
    ok = ok && pwritev2(fd, &wbadlen, 1, 0, 0) == -1 && errno == EINVAL;
    ltp_check("PWRITEV2_EINVAL_IOVLEN", ok);
    if (wguard != MAP_FAILED)
        munmap(wguard, 2 * ps);

    int rfd = open(TMPFILE, O_RDONLY);

    errno = 0;
    ok = rfd >= 0 && pwritev2(rfd, iov, 1, 0, 0) == -1 && errno == EBADF;
    ltp_check("PWRITEV2_EBADF_RDONLY", ok);
    if (rfd >= 0)
        close(rfd);

    errno = 0;
    ok = pp[1] >= 0 && pwritev2(pp[1], iov, 1, 0, 0) == -1 && errno == ESPIPE;
    ltp_check("PWRITEV2_ESPIPE", ok);
    if (pp[0] >= 0)
        close(pp[0]);
    if (pp[1] >= 0)
        close(pp[1]);

    if (fd >= 0)
        close(fd);
    unlink(TMPFILE);
    return ltp_done();
}
