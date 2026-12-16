/* mseal(2) probe: MAP, argument validation (EINVAL for unaligned addr or
 * non-zero flags, 0 for len 0), ENOMEM across a gap, mid-range sealing,
 * idempotence, EPERM on mprotect/munmap/mremap/mmap-MAP_FIXED, the
 * can_madvise_modify rule (writable anon allowed, read-only anon discarded
 * -> EPERM), fork inheritance and unsealed munmap.
 * Output to /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>

#ifndef SYS_mseal
#define SYS_mseal 462
#endif

#define PAGE 4096

static int failures;

static void check(const char *name, int ok) {
    printf("MSEAL_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int mseal_sys(void *addr, size_t len, unsigned long flags) {
    return (int)syscall(SYS_mseal, addr, len, flags);
}

int main(void) {
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        if (sfd > 2)
            close(sfd);
    }
    printf("MSEAL_START\n");
    fflush(stdout);

    /* Eight pages; the upper four become a hole so GAP_ENOMEM has an
     * unmapped target at p + 4 pages. */
    char *p = mmap(NULL, 8 * PAGE, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) {
        check("MAP", 0);
        printf("MSEAL_DONE failures=%d\n", failures);
        printf("MSEAL_RC=1\n");
        fflush(stdout);
        return 1;
    }
    check("MAP", 1);
    (void)munmap(p + 4 * PAGE, 4 * PAGE);

    errno = 0;
    check("UNALIGNED_EINVAL", mseal_sys(p + 1, PAGE, 0) == -1 && errno == EINVAL);
    errno = 0;
    check("FLAGS_EINVAL", mseal_sys(p, PAGE, 1) == -1 && errno == EINVAL);
    check("LEN0_OK", mseal_sys(p, 0, 0) == 0);
    errno = 0;
    check("GAP_ENOMEM", mseal_sys(p + 4 * PAGE, PAGE, 0) == -1 && errno == ENOMEM);
    check("SEAL_MID_OK", mseal_sys(p + PAGE, 2 * PAGE, 0) == 0);
    check("IDEMPOTENT", mseal_sys(p + PAGE, 2 * PAGE, 0) == 0);

    errno = 0;
    check("MPROTECT_EPERM", mprotect(p + PAGE, PAGE, PROT_READ) == -1 && errno == EPERM);
    errno = 0;
    check("MUNMAP_EPERM", munmap(p + PAGE, PAGE) == -1 && errno == EPERM);
    errno = 0;
    check("MREMAP_SHRINK_EPERM",
          mremap(p + PAGE, 2 * PAGE, PAGE, 0) == MAP_FAILED && errno == EPERM);
    errno = 0;
    check("MREMAP_MOVE_EPERM",
          mremap(p + PAGE, 2 * PAGE, 4 * PAGE, MREMAP_MAYMOVE) == MAP_FAILED &&
              errno == EPERM);
    errno = 0;
    check("MMAP_FIXED_EPERM",
          mmap(p + PAGE, PAGE, PROT_READ | PROT_WRITE,
               MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED &&
              errno == EPERM);

    /* Sealed but writable anon: DONTNEED is allowed. */
    check("MADV_DONTNEED_RW_OK", madvise(p + PAGE, PAGE, MADV_DONTNEED) == 0);

    /* The first page was never sealed: munmap must still succeed. */
    check("UNSEALED_MUNMAP_OK", munmap(p, PAGE) == 0);

    /* Sealed read-only anon: DONTNEED is a discard -> EPERM. */
    char *ro = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int ro_mapped = ro != MAP_FAILED;
    check("SEAL_RO_OK", ro_mapped && mseal_sys(ro, PAGE, 0) == 0);
    errno = 0;
    check("MADV_DONTNEED_RO_EPERM",
          ro_mapped && madvise(ro, PAGE, MADV_DONTNEED) == -1 && errno == EPERM);

    /* The seal is inherited across fork: the child cannot munmap it. */
    pid_t pid = fork();
    if (pid == 0)
        _exit(munmap(p + PAGE, PAGE) == -1 && errno == EPERM ? 0 : 7);
    int st = 0;
    check("FORK_INHERITS",
          pid > 0 && waitpid(pid, &st, 0) == pid && WIFEXITED(st) &&
              WEXITSTATUS(st) == 0);

    printf("MSEAL_DONE failures=%d\n", failures);
    int rc = failures ? 1 : 0;
    printf("MSEAL_RC=%d\n", rc);
    fflush(stdout);
    return rc;
}
