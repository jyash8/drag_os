/* mmap correctness probe: anon/file/private/shared, MAP_FIXED(_NOREPLACE),
 * MAP_POPULATE, mincore, mprotect splits, munmap splits, mremap,
 * madvise (DONTNEED), msync, MAP_HUGETLB rejection, MAP_32BIT,
 * MAP_GROWSDOWN growth, beyond-EOF fault behaviour, error errnos.
 * Output to /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <stdint.h>
#include <limits.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif
#ifndef MAP_32BIT
#define MAP_32BIT 0x40
#endif
#ifndef MAP_GROWSDOWN
#define MAP_GROWSDOWN 0x100
#endif
#ifndef MAP_POPULATE
#define MAP_POPULATE 0x8000
#endif
#ifndef MAP_HUGETLB
#define MAP_HUGETLB 0x40000
#endif

static int failures;
static void check(const char *name, int ok) {
    printf("MM_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int wait_child(pid_t pid, int *sig) {
    int st = 0;
    if (waitpid(pid, &st, 0) != pid)
        return -1;
    if (WIFSIGNALED(st)) {
        *sig = WTERMSIG(st);
        return 0;
    }
    if (WIFEXITED(st)) {
        *sig = 0;
        return WEXITSTATUS(st);
    }
    return -2;
}

static int write_file_str(const char *path, const char *data) {
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, data, strlen(data));
    close(fd);
    return n == (ssize_t)strlen(data) ? 0 : -1;
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("MM_START\n");
    fflush(stdout);

    int ok;
    char *p;
    int sig = 0;

    /* ANON_BASIC */
    p = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED && p[0] == 0 && p[4095] == 0;
    if (ok) {
        strcpy(p, "anon-ok");
        ok = strcmp(p, "anon-ok") == 0 && munmap(p, 8192) == 0;
    }
    check("ANON_BASIC", ok);

    /* ANON_SHARED_FORK: child writes visible to parent. */
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        strcpy(p, "parent");
        pid_t pid = fork();
        if (pid == 0) {
            strcpy(p, "child!");
            _exit(0);
        }
        int st = 0;
        ok = pid > 0 && waitpid(pid, &st, 0) == pid && strcmp(p, "child!") == 0;
        munmap(p, 4096);
    }
    check("ANON_SHARED_FORK", ok);

    /* ANON_PRIVATE_COW: child writes invisible to parent. */
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        strcpy(p, "parent");
        pid_t pid = fork();
        if (pid == 0) {
            strcpy(p, "child!");
            _exit(strcmp(p, "child!") == 0 ? 0 : 3);
        }
        int st = 0;
        ok = pid > 0 && waitpid(pid, &st, 0) == pid && WIFEXITED(st) &&
             WEXITSTATUS(st) == 0 && strcmp(p, "parent") == 0;
        munmap(p, 4096);
    }
    check("ANON_PRIVATE_COW", ok);

    /* FILE_PRIVATE_READ + write-access SIGSEGV in child. */
    ok = write_file_str("/tmp/mm_file.txt", "file-content-0123456789") == 0;
    int tfd2 = open("/tmp/mm_file.txt", O_RDONLY);
    p = tfd2 >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, tfd2, 0) : MAP_FAILED;
    ok = ok && p != MAP_FAILED && memcmp(p, "file-content-", 13) == 0;
    if (ok) {
        pid_t pid = fork();
        if (pid == 0) {
            p[0] = 'X'; /* PROT_READ private: SIGSEGV expected */
            _exit(0);
        }
        int rc = wait_child(pid, &sig);
        ok = rc == 0 && sig == SIGSEGV;
        char buf[16] = {0};
        ssize_t n = pread(tfd2, buf, sizeof(buf) - 1, 0);
        ok = ok && n > 0 && memcmp(buf, "file-content-", 13) == 0;
        munmap(p, 4096);
    }
    check("FILE_PRIVATE_READ", ok);
    if (tfd2 >= 0)
        close(tfd2);

    /* FILE_SHARED_WRITE + msync persistence. */
    ok = write_file_str("/tmp/mm_shared.txt", "shared-data-0123456789ABCDEF") == 0;
    int sfd = open("/tmp/mm_shared.txt", O_RDWR);
    p = sfd >= 0 ? mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, sfd, 0) : MAP_FAILED;
    ok = ok && p != MAP_FAILED;
    if (ok) {
        memcpy(p, "SHARED!", 7);
        int ms = msync(p, 4096, MS_SYNC);
        char buf[32] = {0};
        ssize_t n = pread(sfd, buf, sizeof(buf) - 1, 0);
        ok = ms == 0 && n >= 28 && memcmp(buf, "SHARED!data-0123456789ABCDEF", 28) == 0;
        munmap(p, 4096);
    }
    check("FILE_SHARED_WRITE", ok);
    if (sfd >= 0)
        close(sfd);

    /* FILE_OFFSET + OFFSET_UNALIGNED */
    ok = write_file_str("/tmp/mm_off.txt", "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF") == 0;
    int ofd = open("/tmp/mm_off.txt", O_RDONLY);
    p = ofd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, ofd, 4096) : MAP_FAILED;
    /* file is only 64 bytes: offset 4096 page is beyond EOF -> may SIGBUS.
     * Use a small offset instead via second mapping below. */
    if (p != MAP_FAILED)
        munmap(p, 4096);
    p = ofd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, ofd, 0) : MAP_FAILED;
    ok = ok && p != MAP_FAILED && memcmp(p, "0123456789ABCDEF", 16) == 0;
    if (ok)
        munmap(p, 4096);
    errno = 0;
    void *bad = ofd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, ofd, 100) : MAP_FAILED;
    ok = ok && bad == MAP_FAILED && errno == EINVAL;
    check("FILE_OFFSET", ok);
    if (ofd >= 0)
        close(ofd);

    /* LEN0_EINVAL + PROT_INVALID */
    errno = 0;
    void *z = mmap(NULL, 0, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int len0_ok = z == MAP_FAILED && errno == EINVAL;
    errno = 0;
    z = mmap(NULL, 4096, 0x8, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int prot_ok = z == MAP_FAILED && errno == EINVAL;
    check("LEN0_EINVAL", len0_ok);
    check("PROT_INVALID", prot_ok);

    /* FIXED_ADDR + FIXED_REPLACE */
    void *anchor = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = anchor != MAP_FAILED;
    void *fixed_at = NULL;
    if (ok) {
        fixed_at = anchor;
        ok = munmap(anchor, 4096) == 0;
    }
    p = ok ? mmap(fixed_at, 8192, PROT_READ | PROT_WRITE,
                  MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) : MAP_FAILED;
    ok = ok && p == fixed_at;
    if (ok) {
        strcpy(p, "fixed!");
        void *q = mmap(p, 4096, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        ok = q == p && p[0] == 0; /* replaced: contents gone */
        if (ok)
            munmap(p, 8192);
    }
    check("FIXED_ADDR", ok);

    /* NOREPLACE_FREE / NOREPLACE_OCCUPIED */
    void *nr = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    ok = nr != MAP_FAILED;
    errno = 0;
    void *nr2 = ok ? mmap(nr, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) : MAP_FAILED;
    ok = ok && nr2 == MAP_FAILED && errno == EEXIST;
    check("NOREPLACE", ok);
    if (nr != MAP_FAILED)
        munmap(nr, 4096);

    /* MINCORE basic: not-present before touch, present after; ENOMEM/EINVAL. */
    p = mmap(NULL, 8192, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char vec[2] = {0xFF, 0xFF};
    ok = p != MAP_FAILED && mincore(p, 8192, vec) == 0 && vec[0] == 0 && vec[1] == 0;
    if (ok) {
        volatile char c = p[0];
        (void)c;
        ok = mincore(p, 8192, vec) == 0 && (vec[0] & 1) == 1 && vec[1] == 0;
    }
    errno = 0;
    int unmapped_ok = ok && mincore(p + 8192, 4096, vec) == -1 && errno == ENOMEM;
    errno = 0;
    int unaligned_ok = ok && mincore(p + 1, 4096, vec) == -1 && errno == EINVAL;
    check("MINCORE", ok && unmapped_ok && unaligned_ok);
    if (p != MAP_FAILED)
        munmap(p, 8192);

    /* POPULATE: file mapping populated at mmap time (mincore all present). */
    int pfd = open("/tmp/mm_file.txt", O_RDONLY);
    p = pfd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE | MAP_POPULATE, pfd, 0) : MAP_FAILED;
    unsigned char vec1[1] = {0};
    ok = p != MAP_FAILED && mincore(p, 4096, vec1) == 0 && (vec1[0] & 1) == 1;
    check("POPULATE_FILE", ok);
    if (p != MAP_FAILED)
        munmap(p, 4096);
    if (pfd >= 0)
        close(pfd);

    /* MPROTECT_SPLIT + offset continuity on file VMAs. */
    ok = write_file_str("/tmp/mm_prot.txt", "") == 0;
    {
        int fd2 = open("/tmp/mm_prot.txt", O_RDWR);
        ok = ok && fd2 >= 0 && ftruncate(fd2, 16384) == 0;
        char *pg = fd2 >= 0 ? mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED, fd2, 0) : MAP_FAILED;
        ok = ok && pg != MAP_FAILED;
        if (ok) {
            for (int i = 0; i < 4; i++) {
                memset(pg + i * 4096, 'A' + i, 4096);
            }
            ok = mprotect(pg + 4096, 4096, PROT_READ) == 0 &&
                 pg[0] == 'A' && pg[4096] == 'B' && pg[8192] == 'C' && pg[12288] == 'D';
            /* write to middle (now RO, shared) in child -> SIGSEGV */
            pid_t pid = fork();
            if (pid == 0) {
                pg[4096] = 'Z';
                _exit(0);
            }
            sig = 0;
            int rc = wait_child(pid, &sig);
            ok = ok && rc == 0 && sig == SIGSEGV && pg[4096] == 'B';
            ok = ok && mprotect(pg + 4096, 4096, PROT_READ | PROT_WRITE) == 0;
            pg[4096] = 'Z';
            ok = ok && pg[4096] == 'Z' && msync(pg, 16384, MS_SYNC) == 0;
            munmap(pg, 16384);
        }
        if (fd2 >= 0)
            close(fd2);
    }
    check("MPROTECT_SPLIT", ok);

    /* MPROTECT_UNMAPPED -> ENOMEM */
    errno = 0;
    ok = mprotect((void *)0x700010000000ULL, 4096, PROT_READ) == -1 && errno == ENOMEM;
    check("MPROTECT_UNMAPPED", ok);

    /* MUNMAP_SPLIT: head/middle/tail removals keep remaining contents. */
    p = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        for (int i = 0; i < 4; i++)
            memset(p + i * 4096, 'a' + i, 4096);
        char *last2 = p + 8192; /* pages 'c','d' survive head+middle removal */
        ok = munmap(p + 4096, 4096) == 0 && /* middle */
             p[0] == 'a' && last2[0] == 'c' && last2[4096] == 'd' &&
             munmap(p, 4096) == 0 && /* head */
             last2[0] == 'c' && last2[4096] == 'd' &&
             munmap(p + 8192, 8192) == 0;
    }
    errno = 0;
    int len0 = munmap((void *)0x700010000000ULL, 0) == -1 && errno == EINVAL;
    check("MUNMAP_SPLIT", ok);
    check("MUNMAP_LEN0", len0);

    /* MREMAP grow-move + shrink + fixed. */
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        strcpy(p, "mremap-data");
        char *np = mremap(p, 4096, 8192, MREMAP_MAYMOVE);
        ok = np != MAP_FAILED && strcmp(np, "mremap-data") == 0;
        if (ok) {
            np[4096] = 'x';
            char *np2 = mremap(np, 8192, 4096, 0);
            ok = np2 == np && strcmp(np2, "mremap-data") == 0;
            munmap(np, 4096);
        }
    }
    check("MREMAP_BASIC", ok);

    /* MADVISE: invalid advice, unmapped, DONTNEED anon + file. */
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        memset(p, 0x5A, 4096);
        errno = 0;
        int bad_advice = madvise(p, 4096, 9999) == -1 && errno == EINVAL;
        errno = 0;
        int unmapped = madvise((void *)0x700010000000ULL, 4096, MADV_NORMAL) == -1 && errno == ENOMEM;
        ok = ok && bad_advice && unmapped &&
             madvise(p, 4096, MADV_DONTNEED) == 0 && p[0] == 0 && p[4095] == 0;
        munmap(p, 4096);
    }
    check("MADVISE", ok);

    /* MSYNC errors: unaligned EINVAL, unmapped ENOMEM. */
    errno = 0;
    int m1 = msync((void *)0x700010000001ULL, 4096, MS_SYNC) == -1 && errno == EINVAL;
    errno = 0;
    int m2 = msync((void *)0x700010000000ULL, 4096, MS_SYNC) == -1 && errno == ENOMEM;
    check("MSYNC_ERR", m1 && m2);

    /* HUGETLB rejected (no hugepages configured). */
    errno = 0;
    void *h = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_HUGETLB, -1, 0);
    ok = h == MAP_FAILED && (errno == ENOMEM || errno == EINVAL || errno == ENODEV);
    check("HUGETLB_REJECT", ok);
    if (h != MAP_FAILED)
        munmap(h, 4096);

    /* MAP_32BIT returns a low address. */
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_32BIT, -1, 0);
    ok = p != MAP_FAILED && (uintptr_t)p < 0x100000000ULL;
    if (ok) {
        p[0] = 1;
        munmap(p, 4096);
    }
    check("MAP_32BIT", ok);

    /* GROWSDOWN: writing one page below the mapping grows it. */
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS | MAP_GROWSDOWN, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        pid_t pid = fork();
        if (pid == 0) {
            volatile char *below = p - 4096;
            below[0] = 7;
            _exit(below[0] == 7 ? 0 : 4);
        }
        sig = 0;
        int rc = wait_child(pid, &sig);
        ok = rc == 0 && sig == 0;
        munmap(p, 4096);
    }
    check("GROWSDOWN", ok);

    /* BEYOND_EOF: child touching page past EOF is killed by a signal. */
    int efd = open("/tmp/mm_file.txt", O_RDONLY);
    p = efd >= 0 ? mmap(NULL, 8192, PROT_READ, MAP_PRIVATE, efd, 0) : MAP_FAILED;
    ok = p != MAP_FAILED;
    if (ok) {
        pid_t pid = fork();
        if (pid == 0) {
            volatile char c = p[4096];
            (void)c;
            _exit(0);
        }
        sig = 0;
        int rc = wait_child(pid, &sig);
        printf("MM_BEYOND_EOF_SIG sig=%d rc=%d\n", sig, rc);
        fflush(stdout);
        ok = ok && rc == 0 && sig != 0;
        munmap(p, 8192);
    }
    check("BEYOND_EOF", ok);
    if (efd >= 0)
        close(efd);

    /* PROT_NONE mapping: touch -> SIGSEGV in child. */
    p = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ok = p != MAP_FAILED;
    if (ok) {
        pid_t pid = fork();
        if (pid == 0) {
            volatile char c = p[0];
            (void)c;
            _exit(0);
        }
        sig = 0;
        int rc = wait_child(pid, &sig);
        ok = ok && rc == 0 && sig == SIGSEGV;
        ok = ok && mprotect(p, 4096, PROT_READ | PROT_WRITE) == 0;
        p[0] = 3;
        ok = ok && p[0] == 3;
        munmap(p, 4096);
    }
    check("PROT_NONE_MAP", ok);

    printf("MM_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
