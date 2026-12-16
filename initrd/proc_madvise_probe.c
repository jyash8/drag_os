/* process_madvise(2) probe: self pidfd delegation (DONTNEED), argument
 * validation (EINVAL/EBADF/EFAULT), remote WILLNEED/COLD success, remote
 * DONTNEED EINVAL, ESRCH after reap and EPERM from an unprivileged child.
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
#include <sys/uio.h>
#include <sys/wait.h>

#ifndef SYS_process_madvise
#define SYS_process_madvise 440
#endif
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
#ifndef MADV_COLD
#define MADV_COLD 20
#endif

#define PAGE 4096

static int failures;

static void check(const char *name, int ok) {
    printf("PM_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static void skip(const char *name) {
    printf("PM_%s SKIP\n", name);
    fflush(stdout);
}

static int pidfd_open_sys(pid_t pid) {
    return (int)syscall(SYS_pidfd_open, pid, 0);
}

static ssize_t pm_sys(int pidfd, const struct iovec *iov, size_t vlen,
                      int advice, unsigned int flags) {
    return (ssize_t)syscall(SYS_process_madvise, pidfd, iov, vlen, advice, flags);
}

int main(void) {
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        if (sfd > 2)
            close(sfd);
    }
    printf("PM_START\n");
    fflush(stdout);

    int self_fd = pidfd_open_sys(getpid());
    check("PIDFD_SELF", self_fd >= 0);

    char *p = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int mapped = p != MAP_FAILED;
    if (mapped)
        strcpy(p, "hello");
    struct iovec iov = {.iov_base = p, .iov_len = 2 * PAGE};

    ssize_t sr = self_fd >= 0 ? pm_sys(self_fd, &iov, 1, MADV_DONTNEED, 0) : -1;
    check("SELF_DONTNEED", sr == 2 * PAGE && mapped && p[0] == 0);

    errno = 0;
    check("FLAGS_EINVAL", pm_sys(self_fd, &iov, 1, MADV_COLD, 1) == -1 && errno == EINVAL);
    errno = 0;
    check("BAD_FD_EBADF", pm_sys(0, &iov, 1, MADV_COLD, 0) == -1 && errno == EBADF);
    errno = 0;
    check("BAD_IOVEC_EFAULT",
          pm_sys(self_fd, (const struct iovec *)0xdead0000, 1, MADV_COLD, 0) == -1 &&
              errno == EFAULT);
    errno = 0;
    check("VLEN_TOO_BIG", pm_sys(self_fd, &iov, 1025, MADV_COLD, 0) == -1 && errno == EINVAL);

    /* Remote target: child maps 32 KiB anon, sends the address and
     * blocks until we release it. */
    int apipe[2] = {-1, -1};
    int cpipe[2] = {-1, -1};
    pid_t child = -1;
    uintptr_t raddr = 0;
    int cfd = -1;
    int pipes_ok = pipe(apipe) == 0;
    if (pipes_ok)
        pipes_ok = pipe(cpipe) == 0;
    if (pipes_ok) {
        child = fork();
        if (child == 0) {
            close(apipe[0]);
            close(cpipe[1]);
            char *m = mmap(NULL, 32768, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (m == MAP_FAILED)
                _exit(9);
            memset(m, 0x5a, 32768);
            uintptr_t a = (uintptr_t)m;
            if (write(apipe[1], &a, sizeof(a)) != (ssize_t)sizeof(a))
                _exit(9);
            close(apipe[1]);
            char b;
            ssize_t rr;
            do {
                rr = read(cpipe[0], &b, 1);
            } while (rr < 0 && errno == EINTR);
            (void)rr;
            _exit(0);
        }
        close(apipe[1]);
        apipe[1] = -1;
        close(cpipe[0]);
        cpipe[0] = -1;
        if (child > 0 && read(apipe[0], &raddr, sizeof(raddr)) == (ssize_t)sizeof(raddr))
            cfd = pidfd_open_sys(child);
        close(apipe[0]);
        apipe[0] = -1;
    }

    struct iovec riov = {.iov_base = (void *)raddr, .iov_len = 32768};
    errno = 0;
    ssize_t rw = cfd >= 0 ? pm_sys(cfd, &riov, 1, MADV_WILLNEED, 0) : -1;
    check("REMOTE_WILLNEED", rw == 32768);
    errno = 0;
    ssize_t rd = cfd >= 0 ? pm_sys(cfd, &riov, 1, MADV_DONTNEED, 0) : -1;
    int ed = errno;
    check("REMOTE_DONTNEED_EINVAL", rd == -1 && ed == EINVAL);
    errno = 0;
    ssize_t rcold = cfd >= 0 ? pm_sys(cfd, &riov, 1, MADV_COLD, 0) : -1;
    check("REMOTE_COLD", rcold == 32768);

    /* Release and reap the child; the pidfd target is now gone. */
    if (cpipe[1] >= 0) {
        char b = 'x';
        ssize_t w = write(cpipe[1], &b, 1);
        (void)w;
        close(cpipe[1]);
        cpipe[1] = -1;
    }
    if (child > 0) {
        int st = 0;
        waitpid(child, &st, 0);
    }

    errno = 0;
    ssize_t re = cfd >= 0 ? pm_sys(cfd, &riov, 1, MADV_WILLNEED, 0) : -1;
    int ee = errno;
    check("REMOTE_ESRCH", re == -1 && ee == ESRCH);
    if (cfd >= 0)
        close(cfd);

    /* An unprivileged child may not advise the root parent. */
    if (geteuid() != 0) {
        skip("REMOTE_EPERM");
    } else {
        int epipe[2] = {-1, -1};
        void *ep = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        pid_t ec = -1;
        if (ep != MAP_FAILED && pipe(epipe) == 0)
            ec = fork();
        if (ec == 0) {
            close(epipe[1]);
            uintptr_t a = 0;
            if (read(epipe[0], &a, sizeof(a)) != (ssize_t)sizeof(a))
                _exit(79);
            close(epipe[0]);
            if (setuid(1000) != 0)
                _exit(77); /* cannot drop privileges: SKIP */
            int pfd = pidfd_open_sys(getppid());
            if (pfd < 0)
                _exit(78);
            struct iovec eio = {.iov_base = (void *)a, .iov_len = PAGE};
            errno = 0;
            ssize_t erc = pm_sys(pfd, &eio, 1, MADV_COLD, 0);
            int eerr = errno;
            _exit(erc == -1 && eerr == EPERM ? 0 : 1);
        }
        if (ec > 0) {
            close(epipe[0]);
            uintptr_t a = (uintptr_t)ep;
            ssize_t w = write(epipe[1], &a, sizeof(a));
            (void)w;
            close(epipe[1]);
            int est = 0;
            waitpid(ec, &est, 0);
            if (WIFEXITED(est) && WEXITSTATUS(est) == 77)
                skip("REMOTE_EPERM");
            else
                check("REMOTE_EPERM", WIFEXITED(est) && WEXITSTATUS(est) == 0);
        } else if (ec < 0) {
            if (epipe[0] >= 0)
                close(epipe[0]);
            if (epipe[1] >= 0)
                close(epipe[1]);
            check("REMOTE_EPERM", 0);
        }
        if (ep != MAP_FAILED)
            munmap(ep, PAGE);
    }

    if (mapped)
        munmap(p, 2 * PAGE);
    if (self_fd >= 0)
        close(self_fd);

    printf("PM_DONE failures=%d\n", failures);
    int rc = failures ? 1 : 0;
    printf("PM_RC=%d\n", rc);
    fflush(stdout);
    return rc;
}
