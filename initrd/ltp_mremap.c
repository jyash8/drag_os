/* LTP-derived mremap probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   mremap01  grow a MAP_SHARED file mapping after extending the file;
 *             the whole grown range is usable and msyncs to the file
 *   mremap02  unaligned old_address -> EINVAL
 *   mremap03  unmapped old_address -> EFAULT
 *   mremap04  grow in place with no MREMAP_MAYMOVE and the next page
 *             already mapped -> ENOMEM
 *   mremap05  MREMAP_FIXED validation: needs MAYMOVE, page-aligned
 *             new_address, no old/new overlap -> EINVAL
 * plus the basic grow/shrink/move contracts of mremap(2).
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <signal.h>
#include <sys/mman.h>
#include <sys/stat.h>

#ifndef MREMAP_FIXED
#define MREMAP_FIXED 2
#endif
#ifndef MREMAP_MAYMOVE
#define MREMAP_MAYMOVE 1
#endif

#define TMPFILE "/tmp/ltp_mremap_file"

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

int main(void)
{
    ps = sysconf(_SC_PAGESIZE);
    ltp_serial();

    int ok;

    /* ---- basic: grow with MREMAP_MAYMOVE keeps the contents ---- */
    char *p = mmap(NULL, ps, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

    ok = p != MAP_FAILED;
    if (ok) {
        strcpy(p, "mremap-grow");
        char *np = mremap(p, ps, 2 * ps, MREMAP_MAYMOVE);

        ok = np != MAP_FAILED && strcmp(np, "mremap-grow") == 0;
        if (ok) {
            np[ps] = 'x';
            ok = np[ps] == 'x';
            munmap(np, 2 * ps);
        } else if (np != MAP_FAILED) {
            munmap(np, 2 * ps);
        } else {
            munmap(p, ps);
        }
    }
    ltp_check("MREMAP_GROW_MAYMOVE", ok);

    /* ---- basic: shrink keeps the head, the tail is unmapped ---- */
    p = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        strcpy(p, "mremap-shrink");
        char *np = mremap(p, 2 * ps, ps, 0);

        ok = np != MAP_FAILED && strcmp(np, "mremap-shrink") == 0 &&
             fault_signal(touch_read, np + ps) == SIGSEGV;
        if (np != MAP_FAILED)
            munmap(np, ps);
    }
    ltp_check("MREMAP_SHRINK_KEEP", ok);

    /* ---- MREMAP_FIXED moves onto (and replaces) the target range ---- */
    char *src = mmap(NULL, ps, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    char *dst = mmap(NULL, ps, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = src != MAP_FAILED && dst != MAP_FAILED;
    if (ok) {
        strcpy(src, "moved-data");
        memset(dst, 0x77, ps);
        char *np = mremap(src, ps, ps, MREMAP_MAYMOVE | MREMAP_FIXED, dst);

        ok = np == dst && strcmp(np, "moved-data") == 0 &&
             fault_signal(touch_read, src) == SIGSEGV;
        if (np != MAP_FAILED)
            munmap(np, ps);
    } else {
        if (src != MAP_FAILED)
            munmap(src, ps);
        if (dst != MAP_FAILED)
            munmap(dst, ps);
    }
    ltp_check("MREMAP_MOVE_FIXED", ok);

    /* ---- mremap05: MREMAP_FIXED without MREMAP_MAYMOVE -> EINVAL ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    char *t = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED && t != MAP_FAILED;
    if (ok) {
        errno = 0;
        void *np = mremap(p, ps, ps, MREMAP_FIXED, t);
        ok = np == MAP_FAILED && errno == EINVAL;
    }
    ltp_check("MREMAP_FIXED_NEEDS_MAYMOVE_EINVAL", ok);
    if (p != MAP_FAILED)
        munmap(p, ps);
    if (t != MAP_FAILED)
        munmap(t, ps);

    /* ---- mremap05: unaligned new_address -> EINVAL ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    t = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED && t != MAP_FAILED;
    if (ok) {
        errno = 0;
        void *np = mremap(p, ps, ps, MREMAP_MAYMOVE | MREMAP_FIXED, t + 1);
        ok = np == MAP_FAILED && errno == EINVAL;
    }
    ltp_check("MREMAP_FIXED_UNALIGNED_EINVAL", ok);
    if (p != MAP_FAILED)
        munmap(p, ps);
    if (t != MAP_FAILED)
        munmap(t, 2 * ps);

    /* ---- mremap05: old and new ranges overlap -> EINVAL ---- */
    p = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        void *np = mremap(p, 2 * ps, ps, MREMAP_MAYMOVE | MREMAP_FIXED, p);
        ok = np == MAP_FAILED && errno == EINVAL;
        munmap(p, 2 * ps);
    }
    ltp_check("MREMAP_FIXED_OVERLAP_EINVAL", ok);

    /* ---- mremap03: unmapped old_address -> EFAULT ---- */
    errno = 0;
    void *np = mremap((void *)0x7000dead0000UL, ps, 2 * ps, MREMAP_MAYMOVE);
    ltp_check("MREMAP_BAD_ADDR_EFAULT", np == MAP_FAILED && errno == EFAULT);

    /* ---- mremap02: unaligned old_address -> EINVAL ---- */
    p = mmap(NULL, ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        np = mremap(p + 1, ps, 2 * ps, MREMAP_MAYMOVE);
        ok = np == MAP_FAILED && errno == EINVAL;
        munmap(p, ps);
    }
    ltp_check("MREMAP_UNALIGNED_OLD_EINVAL", ok);

    /* ---- mremap04: no room to grow in place and no MAYMOVE -> ENOMEM ---- */
    p = mmap(NULL, 2 * ps, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        errno = 0;
        np = mremap(p, ps, 2 * ps, 0);
        ok = np == MAP_FAILED && errno == ENOMEM;
        munmap(p, 2 * ps);
    }
    ltp_check("MREMAP_NO_SPACE_ENOMEM", ok);

    /* ---- mremap01: grow a MAP_SHARED file mapping, msync, read back ---- */
    size_t memsize = 8 * ps;
    size_t newsize = 2 * memsize;
    int fd = open(TMPFILE, O_RDWR | O_CREAT | O_TRUNC, 0666);

    ok = fd >= 0 && ftruncate(fd, memsize) == 0;
    p = ok ? mmap(NULL, memsize, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
           : MAP_FAILED;
    ok = ok && p != MAP_FAILED && ftruncate(fd, newsize) == 0;
    if (ok) {
        np = mremap(p, memsize, newsize, MREMAP_MAYMOVE);
        ok = np != MAP_FAILED;
        if (ok) {
            char *grown = np;
            size_t i;

            for (i = 0; i < newsize; i++)
                grown[i] = (char)i;
            ok = msync(np, newsize, MS_SYNC) == 0;
            size_t offs[3] = {0, newsize / 2, newsize - 1};
            for (i = 0; ok && i < 3; i++) {
                char got = 0;

                ok = pread(fd, &got, 1, (off_t)offs[i]) == 1 &&
                     got == (char)offs[i];
            }
            munmap(np, newsize);
        } else {
            munmap(p, memsize);
        }
    }
    ltp_check("MREMAP_FILE_GROW_SYNC", ok);
    if (fd >= 0)
        close(fd);
    unlink(TMPFILE);

    return ltp_done();
}
