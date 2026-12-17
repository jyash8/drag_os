/* LTP-derived mprotect probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   mprotect01  errno cases: unmapped -> ENOMEM, unaligned -> EINVAL,
 *               PROT_WRITE on a MAP_SHARED file opened read-only -> EACCES
 *   mprotect02  a PROT_NONE / read-only range faults on access; after
 *               mprotect(2) grants the access it succeeds and the data is
 *               intact
 *   mprotect03  write to a MAP_SHARED file region downgraded to read-only
 *               raises SIGSEGV; restoring PROT_WRITE makes the write stick
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <signal.h>
#include <sys/mman.h>

#define TMPFILE "/tmp/ltp_mprotect_file"

static long ps;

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

static void touch_write(void *p)
{
    *(volatile char *)p = 'W';
}

int main(void)
{
    ps = sysconf(_SC_PAGESIZE);
    ltp_serial();

    int ok;
    char *p;

    /* ---- mprotect01 #1: address unmapped -> ENOMEM ---- */
    errno = 0;
    ok = mprotect(NULL, ps + 1, PROT_READ) == -1 && errno == ENOMEM;
    ltp_check("MPROTECT_UNMAPPED_ENOMEM", ok);

    /* ---- mprotect01 #2: unaligned address -> EINVAL ---- */
    p = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        ok = mprotect(p + 1, ps, PROT_READ) == -1 && errno == EINVAL;
        munmap(p, 2 * ps);
    }
    ltp_check("MPROTECT_UNALIGNED_EINVAL", ok);

    /* ---- mprotect01 #3: MAP_SHARED r/o file -> PROT_WRITE EACCES ---- */
    int fd = open(TMPFILE, O_RDWR | O_CREAT | O_TRUNC, 0666);

    ok = fd >= 0 && ftruncate(fd, ps) == 0;
    if (ok) {
        close(fd);
        fd = open(TMPFILE, O_RDONLY);
        ok = fd >= 0;
    }
    p = ok ? mmap(NULL, ps, PROT_READ, MAP_SHARED, fd, 0) : MAP_FAILED;
    ok = ok && p != MAP_FAILED;
    if (ok) {
        errno = 0;
        ok = mprotect(p, ps, PROT_WRITE) == -1 && errno == EACCES;
        munmap(p, ps);
    }
    ltp_check("MPROTECT_RO_FILE_EACCES", ok);
    if (fd >= 0)
        close(fd);

    /* ---- mprotect02: PROT_NONE faults, restore keeps the data ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        strcpy(p, "prot-none-data");
        ok = mprotect(p, ps, PROT_NONE) == 0 &&
             fault_signal(touch_read, p) == SIGSEGV &&
             mprotect(p, ps, PROT_READ | PROT_WRITE) == 0 &&
             strcmp(p, "prot-none-data") == 0;
        munmap(p, ps);
    }
    ltp_check("MPROTECT_NONE_FAULT_RESTORE", ok);

    /* ---- mprotect02: read-only mapping faults on write; granting
     * PROT_WRITE through mprotect makes the same write succeed ---- */
    fd = open(TMPFILE, O_RDWR);
    p = fd >= 0 ? mmap(NULL, ps, PROT_READ, MAP_PRIVATE, fd, 0) : MAP_FAILED;
    ok = p != MAP_FAILED;
    if (ok) {
        ok = fault_signal(touch_write, p) == SIGSEGV &&
             mprotect(p, ps, PROT_READ | PROT_WRITE) == 0 &&
             fault_signal(touch_write, p) == 0;
        munmap(p, ps);
    }
    if (fd >= 0)
        close(fd);
    ltp_check("MPROTECT_RW_GRANT", ok);

    /* ---- mprotect03: shared write downgraded to read -> SIGSEGV;
     * restoring PROT_WRITE lets the write reach the file ---- */
    fd = open(TMPFILE, O_RDWR);
    p = fd >= 0 ? mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
                : MAP_FAILED;
    ok = p != MAP_FAILED;
    if (ok) {
        char got = 0;

        p[0] = 'A';
        ok = mprotect(p, ps, PROT_READ) == 0 &&
             fault_signal(touch_write, p) == SIGSEGV &&
             mprotect(p, ps, PROT_READ | PROT_WRITE) == 0;
        if (ok) {
            p[0] = 'B';
            ok = msync(p, ps, MS_SYNC) == 0 && pread(fd, &got, 1, 0) == 1 &&
                 got == 'B';
        }
        munmap(p, ps);
    }
    if (fd >= 0)
        close(fd);
    ltp_check("MPROTECT_RO_SHARED_SIGSEGV", ok);

    /* ---- length 0 is a successful no-op ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        ok = mprotect(p, 0, PROT_NONE) == 0 && p[0] == 0;
        munmap(p, ps);
    }
    ltp_check("MPROTECT_LEN_ZERO_OK", ok);

    unlink(TMPFILE);
    return ltp_done();
}
