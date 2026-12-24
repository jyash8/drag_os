/* coh_lifetime_probe.c - file-page lifetime / COW coherence stress probe.
 *
 * Targets the three suspects from docs/TODO.md (compositor corruption,
 * "Where to look next") against the current unified-PageMeta accounting:
 *
 *   (a) mark_cow() adding a COW-table count for a FILE_CACHE frame that is
 *       never decremented.  Exercised by P1 (fork + private file write:
 *       every COW break must put exactly one PTE reference) and P4
 *       (mprotect RW on a private read-only file page: the write must
 *       private-copy, never touch the shared cache frame).
 *   (b) retain_from_frame() being a no-op when the frame is absent from
 *       DSO_CACHE (fork leaves the child holding a mapping with no
 *       reference).  Exercised by P2: child exits, parent verifies its
 *       mapping under allocation pressure -- an under-counted fork ref
 *       makes the child's teardown put the parent's reference away, the
 *       frame becomes evictable/reusable, and the parent reads garbage.
 *   (c) fork sharing writable FILE_CACHE PTEs without COW.  Exercised by
 *       P1: the child writes through its inherited mapping; the parent
 *       must still read the original file page and the file on disk must
 *       never change.
 *
 * Plus two churn shapes that mirror the compositor crash (a process
 * exiting while another still maps the same DSO pages):
 *   P5 - parent unmaps while the sibling still maps, sibling verifies and
 *        then COW-breaks; file re-checked afterwards.
 *   P6 - repeated fork/touch/exit churn over one file while the parent
 *        keeps its mapping; parent content re-verified every round.
 *
 * Output goes to /dev/ttyS0 (AGENTS.md §0a: test assertions must reach
 * COM1; stdout alone is a TtyDevice write and does not).  Every child is
 * reaped, every wait is bounded by the SIGALRM watchdog, and the final
 * COHL_PROBE_PASS / COHL_DONE lines are what the harness should assert.
 *
 * WIRING (owned by other units - this file alone is not enough):
 *   1. scripts/build-fs.sh probe list (~line 1789) add
 *      `coh_lifetime_probe`; the generic loop builds it static with
 *      -D_GNU_SOURCE -pthread.  Also add it to the staging list (~line
 *      2630) if the image wants a /bin copy.
 *   2. crates/tools/src/test_runner.rs TestCase:
 *        name: "coh_lifetime_probe",
 *        command: "/usr/bin/coh_lifetime_probe; echo COHL_RC=$?",
 *        expected: &["COHL_FORK_PRIVATE_PASS", "COHL_FORK_EXIT_PASS",
 *                    "COHL_SHARED_WRITEBACK_PASS", "COHL_MPROTECT_PASS",
 *                    "COHL_UNMAP_SIBLING_PASS", "COHL_CHURN_PASS",
 *                    "COHL_PROBE_PASS", "COHL_RC=0"],
 *        timeout_secs: 120,
 *        gl_only: false,
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGE 4096

static int failures;

static void verdict(const char *name, int ok) {
    printf("COHL_%s_%s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static void watchdog(int sig) {
    (void)sig;
    printf("COHL_WATCHDOG timeout\n");
    fflush(stdout);
    _exit(3);
}

static int wait_child(pid_t pid) {
    int st = 0;
    for (;;) {
        pid_t r = waitpid(pid, &st, 0);
        if (r == pid)
            break;
        if (r < 0 && errno != EINTR)
            return 0;
    }
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

/* Deterministic per-(seed,page,offset) byte. */
static unsigned char pat(unsigned seed, unsigned page, unsigned off) {
    return (unsigned char)(seed * 131u + page * 31u + off * 7u);
}

static void fill_page(unsigned char *buf, unsigned seed, unsigned page) {
    for (unsigned j = 0; j < PAGE; j++)
        buf[j] = pat(seed, page, j);
}

static int make_file(const char *path, unsigned pages, unsigned seed) {
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (fd < 0)
        return -1;
    unsigned char buf[PAGE];
    for (unsigned i = 0; i < pages; i++) {
        fill_page(buf, seed, i);
        if (pwrite(fd, buf, PAGE, (off_t)i * PAGE) != (ssize_t)PAGE) {
            close(fd);
            return -1;
        }
    }
    return fd;
}

static int check_map(const unsigned char *m, unsigned pages, unsigned seed,
                     const char *tag) {
    unsigned char want[PAGE];
    for (unsigned i = 0; i < pages; i++) {
        fill_page(want, seed, i);
        if (memcmp(m + (size_t)i * PAGE, want, PAGE) != 0) {
            unsigned j = 0;
            while (j < PAGE && m[(size_t)i * PAGE + j] == want[j])
                j++;
            printf("COHL_MISMATCH tag=%s page=%u off=%u got=%02x want=%02x\n",
                   tag, i, j, m[(size_t)i * PAGE + j], want[j]);
            fflush(stdout);
            return 0;
        }
    }
    return 1;
}

static int check_fd(int fd, unsigned pages, unsigned seed, const char *tag) {
    unsigned char got[PAGE], want[PAGE];
    for (unsigned i = 0; i < pages; i++) {
        if (pread(fd, got, PAGE, (off_t)i * PAGE) != (ssize_t)PAGE) {
            printf("COHL_READ_FAIL tag=%s page=%u errno=%d\n", tag, i, errno);
            fflush(stdout);
            return 0;
        }
        fill_page(want, seed, i);
        if (memcmp(got, want, PAGE) != 0) {
            printf("COHL_FILE_MISMATCH tag=%s page=%u\n", tag, i);
            fflush(stdout);
            return 0;
        }
    }
    return 1;
}

/* Touch every page so the kernel installs a PTE for each. */
static void touch_all(unsigned char *m, unsigned pages, int write) {
    for (unsigned i = 0; i < pages; i++) {
        if (write)
            m[(size_t)i * PAGE] ^= 0x5a;
        else
            (void)m[(size_t)i * PAGE];
    }
}

/* Allocate, fault and free `bytes` of anonymous memory: churns the frame
 * allocator so a prematurely freed file frame is likely handed out and
 * overwritten here. */
static void pressure(size_t bytes) {
    unsigned char *p = mmap(NULL, bytes, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED)
        return;
    for (size_t i = 0; i < bytes; i += PAGE)
        p[i] = (unsigned char)(0xC0 | ((i >> 12) & 0x3f));
    munmap(p, bytes);
}

/* ------------------------------------------------------------------ */
/* P1: fork + private writable file mapping.                            */
/*   - child writes must stay private (parent still reads the file page) */
/*   - parent writes must stay private (file on disk unchanged)         */
/*   - each COW break must put exactly one PTE reference                 */
/* ------------------------------------------------------------------ */

#define P1_PAGES 8
#define P1_ROUNDS 5

static int p1_round(int round) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/cohl_p1_%d.bin", (int)getpid());
    unsigned seed = (unsigned)(0x100 + round);
    int fd = make_file(path, P1_PAGES, seed);
    if (fd < 0)
        return 0;
    size_t len = (size_t)P1_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    int ok = m != MAP_FAILED;
    if (ok) {
        touch_all(m, P1_PAGES, 0); /* install RO+COW cache leaves */
        pid_t pid = fork();
        if (pid == 0) {
            int cok = check_map(m, P1_PAGES, seed, "p1-child-before");
            for (unsigned i = 0; i < P1_PAGES; i++)
                m[(size_t)i * PAGE] ^= 0xff;
            for (unsigned i = 0; i < P1_PAGES; i++)
                cok &= m[(size_t)i * PAGE] == (unsigned char)(pat(seed, i, 0) ^ 0xff);
            _exit(cok ? 0 : 1);
        }
        ok = pid > 0 && wait_child(pid);
        ok &= check_map(m, P1_PAGES, seed, "p1-parent-after-child");
        for (unsigned i = 0; i < P1_PAGES; i++)
            m[(size_t)i * PAGE] = 0xAA;
        for (unsigned i = 0; i < P1_PAGES && ok; i++)
            ok &= m[(size_t)i * PAGE] == 0xAA;
        ok &= check_fd(fd, P1_PAGES, seed, "p1-file-after-writes");
        munmap(m, len);
    }
    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */
/* P2: fork a read-only mapping, let the child exit, then verify under  */
/* pressure.  The child's teardown puts its PTE references; if fork did */
/* not take a reference per child PTE, it puts the parent's away.       */
/* ------------------------------------------------------------------ */

#define P2_PAGES 256
#define P2_ROUNDS 4

static int p2_round(int round) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/cohl_p2_%d.bin", (int)getpid());
    unsigned seed = (unsigned)(0x200 + round);
    int fd = make_file(path, P2_PAGES, seed);
    if (fd < 0)
        return 0;
    size_t len = (size_t)P2_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    int ok = m != MAP_FAILED;
    if (ok) {
        touch_all(m, P2_PAGES, 0);
        pid_t pid = fork();
        if (pid == 0)
            _exit(0); /* teardown puts every FILE_CACHE PTE */
        ok = pid > 0 && wait_child(pid);
        /* Give a deferred address-space destroy time to drain. */
        usleep(200000);
        for (int k = 0; k < 3; k++) {
            pressure((size_t)48 << 20);
            ok &= check_map(m, P2_PAGES, seed, "p2-after-child-exit");
        }
        munmap(m, len);
    }
    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */
/* P3: MAP_SHARED fork.  The child's writes must be visible in the      */
/* parent (same frame) and must reach the file on writeback.            */
/* ------------------------------------------------------------------ */

#define P3_PAGES 16

static int p3_round(void) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/cohl_p3_%d.bin", (int)getpid());
    unsigned seed = 0x300, seed2 = 0x301;
    int fd = make_file(path, P3_PAGES, seed);
    if (fd < 0)
        return 0;
    size_t len = (size_t)P3_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    int ok = m != MAP_FAILED;
    if (ok) {
        touch_all(m, P3_PAGES, 0);
        pid_t pid = fork();
        if (pid == 0) {
            int cok = check_map(m, P3_PAGES, seed, "p3-child-before");
            unsigned char buf[PAGE];
            for (unsigned i = 0; i < P3_PAGES; i++) {
                fill_page(buf, seed2, i);
                memcpy(m + (size_t)i * PAGE, buf, PAGE);
            }
            _exit(cok ? 0 : 1);
        }
        ok = pid > 0 && wait_child(pid);
        ok &= check_map(m, P3_PAGES, seed2, "p3-parent-sees-child");
        if (msync(m, len, MS_SYNC) != 0)
            printf("COHL_MSYNC_FAIL errno=%d\n", errno);
        munmap(m, len);
        m = NULL;
        ok &= check_fd(fd, P3_PAGES, seed2, "p3-file-writeback");
    }
    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */
/* P4: mprotect(RW) on a private read-only file mapping must not turn   */
/* the shared cache frame writable.  The file and a second mapping must */
/* still read the original bytes after the write.                       */
/* ------------------------------------------------------------------ */

#define P4_PAGES 8
#define P4_ROUNDS 3

static int p4_round(int round) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/cohl_p4_%d.bin", (int)getpid());
    unsigned seed = (unsigned)(0x400 + round);
    int fd = make_file(path, P4_PAGES, seed);
    if (fd < 0)
        return 0;
    size_t len = (size_t)P4_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    int ok = m != MAP_FAILED;
    if (ok) {
        touch_all(m, P4_PAGES, 0); /* RO FILE_CACHE leaves, no COW */
        ok = mprotect(m, len, PROT_READ | PROT_WRITE) == 0;
        for (unsigned i = 0; i < P4_PAGES && ok; i++)
            m[(size_t)i * PAGE] = 0x77;
        unsigned char *m2 = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
        ok &= m2 != MAP_FAILED;
        if (m2 != MAP_FAILED) {
            ok &= check_map(m2, P4_PAGES, seed, "p4-second-mapping");
            munmap(m2, len);
        }
        ok &= check_fd(fd, P4_PAGES, seed, "p4-file");
        munmap(m, len);
    }
    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */
/* P5: one process unmaps while its fork sibling still maps.  The      */
/* sibling must keep reading the file page, then COW-write privately.  */
/* ------------------------------------------------------------------ */

#define P5_PAGES 64
#define P5_ROUNDS 3

static int p5_round(int round) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/cohl_p5_%d.bin", (int)getpid());
    unsigned seed = (unsigned)(0x500 + round);
    int fd = make_file(path, P5_PAGES, seed);
    if (fd < 0)
        return 0;
    size_t len = (size_t)P5_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    int ok = m != MAP_FAILED;
    int pfd[2] = {-1, -1};
    if (ok && pipe(pfd) != 0)
        ok = 0;
    if (ok) {
        touch_all(m, P5_PAGES, 0);
        pid_t pid = fork();
        if (pid == 0) {
            char b;
            int cok = read(pfd[0], &b, 1) == 1;
            pressure((size_t)32 << 20);
            cok &= check_map(m, P5_PAGES, seed, "p5-sibling-after-parent-unmap");
            for (unsigned i = 0; i < P5_PAGES; i++)
                m[(size_t)i * PAGE] ^= 0x33;
            for (unsigned i = 0; i < P5_PAGES; i++)
                cok &= m[(size_t)i * PAGE] == (unsigned char)(pat(seed, i, 0) ^ 0x33);
            _exit(cok ? 0 : 1);
        }
        ok = pid > 0;
        if (ok) {
            munmap(m, len); /* parent's PTE refs (deferred puts) go away */
            m = NULL;
            char b = 'x';
            ok = write(pfd[1], &b, 1) == 1;
            ok &= wait_child(pid);
        }
    }
    if (pfd[0] >= 0) close(pfd[0]);
    if (pfd[1] >= 0) close(pfd[1]);
    if (m)
        munmap(m, len);
    unsigned char *m2 = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    ok &= m2 != MAP_FAILED;
    if (m2 != MAP_FAILED) {
        ok &= check_map(m2, P5_PAGES, seed, "p5-file-after-sibling-writes");
        munmap(m2, len);
    }
    close(fd);
    unlink(path);
    return ok;
}

/* ------------------------------------------------------------------ */
/* P6: fork/touch/exit churn over one file while the parent keeps its  */
/* mapping.  Every round adds and removes a full set of child PTE      */
/* references; a drifting count shows up as parent content corruption  */
/* under the pressure between rounds.                                   */
/* ------------------------------------------------------------------ */

#define P6_PAGES 64
#define P6_ROUNDS 12

static int p6_round(void) {
    char path[64];
    snprintf(path, sizeof path, "/tmp/cohl_p6_%d.bin", (int)getpid());
    unsigned seed = 0x600;
    int fd = make_file(path, P6_PAGES, seed);
    if (fd < 0)
        return 0;
    size_t len = (size_t)P6_PAGES * PAGE;
    unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    int ok = m != MAP_FAILED;
    if (ok) {
        touch_all(m, P6_PAGES, 0);
        for (int r = 0; r < P6_ROUNDS && ok; r++) {
            pid_t pid = fork();
            if (pid == 0) {
                unsigned char *c = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                       MAP_PRIVATE, fd, 0);
                int cok = c != MAP_FAILED;
                if (cok) {
                    touch_all(c, P6_PAGES, 0); /* install RO+COW leaves */
                    cok &= check_map(c, P6_PAGES, seed, "p6-child-read");
                    touch_all(c, P6_PAGES, 1); /* COW-break every page */
                    for (unsigned i = 0; i < P6_PAGES; i++)
                        cok &= c[(size_t)i * PAGE]
                               == (unsigned char)(pat(seed, i, 0) ^ 0x5a);
                }
                /* No munmap: the exit teardown owns the puts. */
                _exit(cok ? 0 : 1);
            }
            ok = pid > 0 && wait_child(pid);
            pressure((size_t)16 << 20);
            ok &= check_map(m, P6_PAGES, seed, "p6-parent");
        }
        ok &= check_fd(fd, P6_PAGES, seed, "p6-file");
        munmap(m, len);
    }
    close(fd);
    unlink(path);
    return ok;
}

int main(void) {
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        if (sfd > 2)
            close(sfd);
    }
    signal(SIGALRM, watchdog);
    alarm(110);

    printf("COHL_START pid=%d\n", (int)getpid());
    fflush(stdout);

    int ok = 1;
    for (int r = 0; r < P1_ROUNDS; r++)
        ok &= p1_round(r);
    verdict("FORK_PRIVATE", ok);

    ok = 1;
    for (int r = 0; r < P2_ROUNDS; r++)
        ok &= p2_round(r);
    verdict("FORK_EXIT", ok);

    verdict("SHARED_WRITEBACK", p3_round());

    ok = 1;
    for (int r = 0; r < P4_ROUNDS; r++)
        ok &= p4_round(r);
    verdict("MPROTECT", ok);

    ok = 1;
    for (int r = 0; r < P5_ROUNDS; r++)
        ok &= p5_round(r);
    verdict("UNMAP_SIBLING", ok);

    verdict("CHURN", p6_round());

    printf("COHL_PROBE_%s\n", failures == 0 ? "PASS" : "FAIL");
    printf("COHL_DONE failures=%d\n", failures);
    fflush(stdout);
    alarm(0);
    return failures ? 1 : 0;
}
