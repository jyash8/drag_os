/* LTP-derived mmap probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (see artifacts/ltp-port/ltp-ref/ for the reference sources):
 *   mmap01  file shorter than a page: tail is zero, writes past EOF are
 *           not written back
 *   mmap02  PROT_READ mapping of a file opened O_RDONLY
 *   mmap06  EINVAL (length 0 / no MAP_SHARED|MAP_PRIVATE), EACCES
 *           (PROT_READ mapping of a write-only fd)
 *   mmap12  MAP_POPULATE prefaults the whole file mapping
 *   mmap13  access beyond EOF in a file mapping raises SIGBUS
 *   mmap15  MAP_FIXED into an impossible high address fails ENOMEM/EINVAL
 *   mmap17  MAP_FIXED_NOREPLACE over an existing mapping fails EEXIST
 * MAP_FIXED replacement semantics (man mmap(2); LTP has no dedicated test
 * -- mmap17 is the NOREPLACE contrast) are checked too.
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <signal.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/stat.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif
#ifndef MAP_POPULATE
#define MAP_POPULATE 0x8000
#endif

#define TMPFILE "/tmp/ltp_mmap_file"

static long ps;

static int make_file(const char *path, const void *data, size_t len)
{
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0666);

    if (fd < 0)
        return -1;
    if (len && write(fd, data, len) != (ssize_t)len) {
        close(fd);
        return -1;
    }
    return fd;
}

/* Run touch(arg) in a child and return the signal that killed it
 * (0 = the child returned normally). */
static int fault_signal(void (*touch)(void *), void *arg)
{
    pid_t pid = fork();
    int sig = 0;

    if (pid == 0) {
        touch(arg);
        _exit(0);
    }
    ltp_wait_child(pid, &sig);
    return sig;
}

static void touch_read(void *p)
{
    volatile char c = *(volatile char *)p;

    (void)c;
}

int main(void)
{
    ps = sysconf(_SC_PAGESIZE);
    ltp_serial();

    const char *str = "hello world\n"; /* 12 bytes: not a page multiple */
    int fd = make_file(TMPFILE, str, strlen(str));
    int ok;

    /* ---- mmap01: mapping a file shorter than one page ---- */
    char *p = fd >= 0 ? mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
                      : MAP_FAILED;
    ok = p != MAP_FAILED && memcmp(p, str, strlen(str)) == 0;
    if (ok) {
        size_t i;

        for (i = strlen(str); i < (size_t)ps; i++) {
            if (p[i] != 0) {
                ok = 0;
                break;
            }
        }
    }
    ltp_check("MMAP_FILE_TAIL_ZERO", ok);

    /* ---- mmap01: writes past EOF are not written back ---- */
    ok = p != MAP_FAILED;
    if (ok) {
        struct stat st;
        char buf[16] = {0};

        p[strlen(str)] = 'X';
        p[strlen(str) + 1] = 'Y';
        p[strlen(str) + 2] = 'Z';
        ok = msync(p, ps, MS_SYNC) == 0 && fstat(fd, &st) == 0 &&
             st.st_size == (off_t)strlen(str) &&
             pread(fd, buf, sizeof(buf), 0) == (ssize_t)strlen(str) &&
             memcmp(buf, str, strlen(str)) == 0;
        ltp_check("MMAP_BEYOND_EOF_NO_WRITEBACK", ok);
    } else {
        ltp_check("MMAP_BEYOND_EOF_NO_WRITEBACK", 0);
    }
    if (p != MAP_FAILED)
        munmap(p, ps);

    /* ---- mmap02: PROT_READ mapping of an O_RDONLY fd ---- */
    int rofd = open(TMPFILE, O_RDONLY);

    p = rofd >= 0 ? mmap(NULL, ps, PROT_READ, MAP_SHARED, rofd, 0) : MAP_FAILED;
    ltp_check("MMAP_FILE_RO", p != MAP_FAILED && memcmp(p, str, strlen(str)) == 0);
    if (p != MAP_FAILED)
        munmap(p, ps);
    if (rofd >= 0)
        close(rofd);

    /* ---- mmap06: length 0 -> EINVAL ---- */
    errno = 0;
    p = mmap(NULL, 0, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ltp_check("MMAP_LEN_ZERO_EINVAL", p == MAP_FAILED && errno == EINVAL);

    /* ---- mmap06: no MAP_SHARED/MAP_PRIVATE -> EINVAL (valid fd) ---- */
    errno = 0;
    p = fd >= 0 ? mmap(NULL, ps, PROT_READ, 0, fd, 0) : MAP_FAILED;
    ltp_check("MMAP_NO_SHARING_EINVAL", p == MAP_FAILED && errno == EINVAL);

    /* ---- mmap06: PROT_READ on a write-only fd -> EACCES ---- */
    int wofd = open(TMPFILE, O_WRONLY);

    errno = 0;
    p = wofd >= 0 ? mmap(NULL, ps, PROT_READ, MAP_PRIVATE, wofd, 0) : MAP_FAILED;
    ltp_check("MMAP_WRONLY_FD_EACCES", p == MAP_FAILED && errno == EACCES);
    if (p != MAP_FAILED)
        munmap(p, ps);
    if (wofd >= 0)
        close(wofd);

    /* ---- MAP_FIXED replaces an existing mapping ---- */
    char *anchor = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

    ok = anchor != MAP_FAILED;
    if (ok) {
        anchor[0] = 'A';
        anchor[ps] = 'B';
        p = mmap(anchor, 2 * ps, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        ok = p == anchor && p[0] == 0 && p[ps] == 0;
        if (p != MAP_FAILED)
            munmap(p, 2 * ps);
    }
    ltp_check("MMAP_FIXED_REPLACE", ok);

    /* ---- MAP_FIXED over one page keeps the neighbours ---- */
    p = mmap(NULL, 3 * ps, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        p[0] = 'a';
        p[ps] = 'b';
        p[2 * ps] = 'c';
        char *q = mmap(p + ps, ps, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        ok = q == p + ps && p[0] == 'a' && p[ps] == 0 && p[2 * ps] == 'c';
        munmap(p, 3 * ps);
    }
    ltp_check("MMAP_FIXED_PARTIAL_KEEP", ok);

    /* ---- mmap17: MAP_FIXED_NOREPLACE over a live mapping -> EEXIST ---- */
    p = mmap(NULL, ps, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        void *q = mmap(p, ps, PROT_READ,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
        ok = q == MAP_FAILED && errno == EEXIST;
        munmap(p, ps);
    }
    ltp_check("MMAP_FIXED_NOREPLACE_EEXIST", ok);

    /* ---- mmap15: MAP_FIXED at an impossible address -> ENOMEM/EINVAL ---- */
    errno = 0;
    p = fd >= 0 ? mmap((void *)(-(long)ps), ps, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 0)
                : MAP_FAILED;
    ok = p == MAP_FAILED && (errno == ENOMEM || errno == EINVAL);
    if (p != MAP_FAILED)
        munmap(p, ps);
    ltp_check("MMAP_FIXED_HIGH_ENOMEM", ok);

    /* ---- mmap13: touching beyond EOF of a file mapping -> SIGBUS ---- */
    int hfd = make_file(TMPFILE, str, strlen(str));

    ok = hfd >= 0 && ftruncate(hfd, ps / 2) == 0;
    p = ok ? mmap(NULL, 2 * ps, PROT_READ, MAP_PRIVATE, hfd, 0) : MAP_FAILED;
    ok = ok && p != MAP_FAILED;
    if (ok)
        ok = fault_signal(touch_read, p + ps) == SIGBUS;
    ltp_check("MMAP_BEYOND_EOF_SIGBUS", ok);
    if (p != MAP_FAILED)
        munmap(p, 2 * ps);
    if (hfd >= 0)
        close(hfd);

    /* ---- mmap12: MAP_POPULATE prefaults the mapped file ---- */
    ok = fd >= 0 && ftruncate(fd, 4 * ps) == 0;
    p = ok ? mmap(NULL, 4 * ps, PROT_READ, MAP_PRIVATE | MAP_POPULATE, fd, 0)
           : MAP_FAILED;
    ok = ok && p != MAP_FAILED;
    if (ok) {
        unsigned char vec[4] = {0};

        ok = mincore(p, 4 * ps, vec) == 0 && vec[0] == 1 && vec[1] == 1 &&
             vec[2] == 1 && vec[3] == 1;
    }
    ltp_check("MMAP_POPULATE_FILE", ok);
    if (p != MAP_FAILED)
        munmap(p, 4 * ps);

    if (fd >= 0)
        close(fd);
    unlink(TMPFILE);
    return ltp_done();
}
