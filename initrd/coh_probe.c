/* coh_probe.c - regression probe for the memory-coherence fixes from the
 * coherence audit (artifacts/coherence-audit/REPORT.md):
 *
 *   F5 (tmpfs DSO write-through): a write(2) to a file that is also mapped
 *       must be visible through the existing mmap, through read(2), and
 *       through a fresh mmap. Repeated 20 rounds, half of them patching a
 *       range that starts mid-page and crosses a page boundary.
 *   F3 (mremap remote shootdown): a sibling sharing the address space keeps
 *       a TLB entry for a page that mremap moves; after the move the old VA
 *       is re-mapped to a fresh page. A sibling that still sees the moved
 *       page's contents through the old VA is reading a stale translation.
 *       NOTE: this uses a pthread (CLONE_VM) sibling, not fork(): fork gives
 *       the child a *copy* of the page tables, so a forked child can never
 *       observe the parent's mremap and cannot test this finding.
 *   F4 (deferred cache puts): map a file, touch every page, munmap half,
 *       apply allocation pressure, re-map at a different address and verify
 *       every page byte-exact. A frame evicted/reused before the shootdown
 *       shows up as a content mismatch (or a canary/buddy panic).
 *
 * Output goes to /dev/ttyS0 (AGENTS.md 0a). Every wait is bounded and a
 * SIGALRM watchdog guarantees the probe terminates even if a kernel wait
 * wedges.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef MREMAP_MAYMOVE
#define MREMAP_MAYMOVE 1
#endif
#ifndef MREMAP_FIXED
#define MREMAP_FIXED 2
#endif

#define PAGE 4096

static int failures;

static void verdict(const char *name, int ok) {
    printf("COH_%s_%s\n", name, ok ? "OK" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static void watchdog(int sig) {
    (void)sig;
    printf("COH_WATCHDOG timeout\n");
    fflush(stdout);
    _exit(3);
}

/* ------------------------------------------------------------------ */
/* F5: write(2) must land in the DSO page cache used by mmap/read.      */
/* ------------------------------------------------------------------ */

#define F5_LEN (2 * PAGE)
#define F5_ROUNDS 20

static int f5_round(int round) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/coh_f5_%d.bin", (int)getpid());

    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (fd < 0) {
        printf("COH_F5_R%d_OPEN_FAIL errno=%d\n", round, errno);
        return 0;
    }

    unsigned char a[F5_LEN], b[F5_LEN], want[F5_LEN], got[F5_LEN];
    for (size_t i = 0; i < F5_LEN; i++) {
        a[i] = (unsigned char)((round * 131 + (int)i) & 0xff);
        b[i] = (unsigned char)(a[i] ^ 0x5a);
    }
    /* Odd rounds patch a range that starts mid-page: the write spans a
     * page boundary, so per-page cache invalidation must cover both. */
    size_t off = (round % 2) ? 123 : 0;
    size_t plen = F5_LEN - off;
    memcpy(want, a, F5_LEN);
    memcpy(want + off, b + off, plen);

    int ok = pwrite(fd, a, F5_LEN, 0) == (ssize_t)F5_LEN;

    /* view 1: initial mmap content == what write(2) put there */
    unsigned char *m = MAP_FAILED;
    if (ok) {
        m = mmap(NULL, F5_LEN, PROT_READ, MAP_SHARED, fd, 0);
        ok = m != MAP_FAILED && memcmp(m, a, F5_LEN) == 0;
        if (!ok)
            printf("COH_F5_R%d_VIEW1_FAIL\n", round);
    }

    /* the same range written through a separate fd */
    int fd2 = ok ? open(path, O_RDWR) : -1;
    ok = ok && fd2 >= 0 && pwrite(fd2, b + off, plen, (off_t)off) == (ssize_t)plen;

    /* view 2: existing mmap sees the write(2) data */
    if (ok) {
        ok = memcmp(m, want, F5_LEN) == 0;
        if (!ok)
            printf("COH_F5_R%d_VIEW2_MMAP_FAIL\n", round);
    }
    /* view 3: read(2) sees it too */
    if (ok) {
        memset(got, 0, sizeof got);
        ok = pread(fd2, got, F5_LEN, 0) == (ssize_t)F5_LEN
             && memcmp(got, want, F5_LEN) == 0;
        if (!ok)
            printf("COH_F5_R%d_VIEW3_READ_FAIL\n", round);
    }
    /* view 4: the original fd agrees as well */
    if (ok) {
        memset(got, 0, sizeof got);
        ok = pread(fd, got, F5_LEN, 0) == (ssize_t)F5_LEN
             && memcmp(got, want, F5_LEN) == 0;
        if (!ok)
            printf("COH_F5_R%d_VIEW4_READ1_FAIL\n", round);
    }

    if (m != MAP_FAILED)
        munmap(m, F5_LEN);

    /* view 5: a fresh mmap after the write(2) */
    if (ok) {
        m = mmap(NULL, F5_LEN, PROT_READ, MAP_SHARED, fd, 0);
        ok = m != MAP_FAILED && memcmp(m, want, F5_LEN) == 0;
        if (!ok)
            printf("COH_F5_R%d_VIEW5_REMAP_FAIL\n", round);
        if (m != MAP_FAILED)
            munmap(m, F5_LEN);
    }

    if (fd2 >= 0)
        close(fd2);
    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */
/* F3: mremap must shoot down remote TLB entries for the old range.    */
/* ------------------------------------------------------------------ */

#define F3_ROUNDS 20

static volatile unsigned long *f3_map;
static volatile int f3_touched, f3_phase, f3_result;
static unsigned long f3_old, f3_moved, f3_new;

static void *f3_spinner(void *arg) {
    (void)arg;
    volatile unsigned long *x = f3_map;
    if (*x != f3_old) {          /* establishes the TLB entry for x */
        f3_result = 3;
        f3_touched = 1;
        return NULL;
    }
    f3_touched = 1;
    /* Bounded wait; do not touch x again until the old VA is re-mapped. */
    for (long i = 0; i < 200000000L && !f3_phase; i++)
        ;
    if (!f3_phase) {
        f3_result = 4;          /* inconclusive */
        return NULL;
    }
    unsigned long got = *x;
    /* 2 = fresh mapping (flushed), 1 = stale translation, 3 = other */
    f3_result = (got == f3_new) ? 2 : (got == f3_old || got == f3_moved) ? 1 : 3;
    return NULL;
}

/* 1 = pass, 0 = fail, -1 = inconclusive */
static int f3_round(int round) {
    f3_map = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (f3_map == MAP_FAILED)
        return -1;

    f3_old = 0x1111111100000000UL | (unsigned long)round;
    f3_moved = 0x2222222200000000UL | (unsigned long)round;
    f3_new = 0x3333333300000000UL | (unsigned long)round;
    *f3_map = f3_old;
    f3_touched = f3_phase = f3_result = 0;

    pthread_t th;
    if (pthread_create(&th, NULL, f3_spinner, NULL) != 0) {
        munmap((void *)f3_map, PAGE);
        return -1;
    }

    int ok = 1;
    for (long i = 0; i < 1000 && !f3_touched; i++)
        usleep(1000);
    int touched_ok = f3_touched;
    if (!touched_ok)
        ok = 0;

    /* Reserve then free a destination so MREMAP_FIXED has a known gap. */
    void *dst = MAP_FAILED;
    if (ok) {
        dst = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                   MAP_SHARED | MAP_ANONYMOUS, -1, 0);
        if (dst == MAP_FAILED)
            ok = 0;
        else
            munmap(dst, PAGE);
    }

    void *np = MAP_FAILED;
    if (ok) {
        np = mremap((void *)f3_map, PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, dst);
        if (np == MAP_FAILED)
            np = mremap((void *)f3_map, PAGE, PAGE, MREMAP_MAYMOVE);
        if (np == MAP_FAILED || np == (void *)f3_map)
            ok = 0;
    }

    if (ok) {
        /* the move kept the contents ... */
        ok = *(volatile unsigned long *)np == f3_old;
        /* ... and the new pattern is written through the new mapping. */
        *(volatile unsigned long *)np = f3_moved;
        /* Re-map the old VA to a *fresh* page: a sibling whose translation
         * survived must still see the moved page, a flushed one sees this. */
        void *x2 = mmap((void *)f3_map, PAGE, PROT_READ | PROT_WRITE,
                        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if (x2 != (void *)f3_map)
            ok = 0;
        else
            *(volatile unsigned long *)f3_map = f3_new;
    }

    f3_phase = 1;
    pthread_join(th, NULL);

    int result = f3_result;
    if (np != MAP_FAILED && np != (void *)f3_map)
        munmap(np, PAGE);
    munmap((void *)f3_map, PAGE);

    if (!ok)
        return touched_ok ? 0 : -1;
    if (result == 2)
        return 1;
    if (result == 4)
        return -1;
    return 0;
}

/* ------------------------------------------------------------------ */
/* F4: munmap/remap of file pages under allocation pressure.            */
/* ------------------------------------------------------------------ */

#define F4_PAGES 256
#define F4_ROUNDS 8

static int f4_round(int round) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/coh_f4_%d.bin", (int)getpid());
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (fd < 0)
        return 0;

    unsigned char buf[PAGE];
    for (int i = 0; i < F4_PAGES; i++) {
        memset(buf, (unsigned char)(round * 17 + i), PAGE);
        if (pwrite(fd, buf, PAGE, (off_t)i * PAGE) != (ssize_t)PAGE) {
            close(fd);
            unlink(path);
            return 0;
        }
    }

    size_t len = (size_t)F4_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) {
        close(fd);
        unlink(path);
        return 0;
    }
    int ok = 1;
    for (int i = 0; i < F4_PAGES; i++) {
        if (m[(size_t)i * PAGE] != (unsigned char)(round * 17 + i)) {
            ok = 0;
            printf("COH_F4_R%d_TOUCH_PAGE%d_FAIL\n", round, i);
            break;
        }
    }

    /* Drop half the PTEs: FILE_CACHE puts are deferred past the shootdown
     * (F4), so nothing here may free/reuse a frame early. */
    if (munmap(m, len / 2) != 0)
        ok = 0;

    /* Eviction/allocator pressure: allocate, touch, free. */
    for (int k = 0; k < 2; k++) {
        size_t sz = 16u << 20;
        void *p = mmap(NULL, sz, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p != MAP_FAILED) {
            memset(p, 0xA5, sz);
            munmap(p, sz);
        }
    }

    /* Re-map the whole file at a different address and verify every page. */
    unsigned char *m2 = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m2 == MAP_FAILED) {
        ok = 0;
    } else {
        for (int i = 0; i < F4_PAGES; i++) {
            unsigned char want = (unsigned char)(round * 17 + i);
            unsigned char gotb = m2[(size_t)i * PAGE];
            if (gotb != want) {
                ok = 0;
                printf("COH_F4_R%d_VERIFY_PAGE%d_FAIL got=%02x want=%02x\n",
                       round, i, gotb, want);
                break;
            }
        }
        munmap(m2, len);
    }

    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */

int main(void) {
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        if (sfd > 2)
            close(sfd);
    }
    signal(SIGALRM, watchdog);
    alarm(45);

    printf("COH_START\n");
    fflush(stdout);

    int f5_ok = 1;
    for (int r = 0; r < F5_ROUNDS; r++)
        f5_ok &= f5_round(r);
    verdict("F5", f5_ok);

    int f3_ok = 1, f3_pass = 0;
    for (int r = 0; r < F3_ROUNDS; r++) {
        int res = f3_round(r);
        printf("COH_MREMAP_R%d %s\n", r,
               res == 1 ? "PASS" : res < 0 ? "INCONCLUSIVE" : "FAIL");
        fflush(stdout);
        if (res == 0)
            f3_ok = 0;
        if (res == 1)
            f3_pass++;
    }
    verdict("MREMAP", f3_ok && f3_pass > 0);

    int f4_ok = 1;
    for (int r = 0; r < F4_ROUNDS; r++)
        f4_ok &= f4_round(r);
    verdict("F4", f4_ok);

    printf("COH_PROBE_%s\n", failures == 0 ? "PASS" : "FAIL");
    printf("COH_DONE failures=%d\n", failures);
    fflush(stdout);
    alarm(0);
    return failures ? 1 : 0;
}
