// Linux ABI conformance probe for the P0 dispatch batch (handoff.md §2).
//
// Every case goes through the glibc wrapper or `syscall(SYS_...)`, never a
// hard-coded number, because the point of the batch is that the numbers the
// C library sends must reach the right handler.
#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <linux/fanotify.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/signalfd.h>
#include <sys/wait.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/types.h>
#include <unistd.h>

static volatile sig_atomic_t winch_count;
static void winch_handler(int sig) { (void)sig; winch_count++; }

/* ptsname/unlockpt prototypes (header guards vary; the guest glibc has both). */
extern char *ptsname(int fd);
extern int unlockpt(int fd);

static int fail(const char *case_name)
{
    printf("ABI_FAIL:%s errno=%d (%s)\n", case_name, errno, strerror(errno));
    return 1;
}

int main(void)
{
    int failures = 0;

    // timerfd_gettime must report the timer armed by timerfd_settime.
    {
        int fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
        if (fd < 0) {
            failures += fail("timerfd_create");
        } else {
            struct itimerspec set;
            memset(&set, 0, sizeof(set));
            set.it_value.tv_sec = 100;
            set.it_interval.tv_sec = 5;
            if (timerfd_settime(fd, 0, &set, NULL) < 0) {
                failures += fail("timerfd_settime");
            } else {
                struct itimerspec got;
                memset(&got, 0xAA, sizeof(got));
                if (timerfd_gettime(fd, &got) < 0) {
                    failures += fail("timerfd_gettime");
                } else if (got.it_interval.tv_sec != 5 ||
                           got.it_value.tv_sec <= 0) {
                    printf("ABI_FAIL:timerfd_gettime values interval=%ld value=%ld\n",
                           (long)got.it_interval.tv_sec, (long)got.it_value.tv_sec);
                    failures++;
                }
            }
            close(fd);
        }
    }

    // signalfd is 282/289; glibc sends 289 on x86-64.
    {
        sigset_t mask;
        sigemptyset(&mask);
        sigaddset(&mask, SIGUSR1);
        int fd = signalfd(-1, &mask, SFD_CLOEXEC);
        if (fd < 0) {
            failures += fail("signalfd");
        } else {
            close(fd);
        }
    }

    // seccomp is 317 (172 is iopl and must not install a filter).
    {
        struct sock_filter allow_all[] = {
            BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        };
        struct sock_fprog prog;
        prog.len = (unsigned short)(sizeof(allow_all) / sizeof(allow_all[0]));
        prog.filter = allow_all;
        long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
        if (r != 0) {
            failures += fail("seccomp");
        }
    }

    // 173 is ioperm and must return ENOSYS (it was misrouted to getpgrp,
    // which wrongly reported the process group id).
    {
        errno = 0;
        long r = syscall(SYS_ioperm, 0, 0, 0);
        if (r != -1 || errno != ENOSYS) {
            failures += fail("ioperm");
        }
    }

    // capget is 125 (178 is query_module).
    {
        struct __user_cap_header_struct hdr;
        struct __user_cap_data_struct data[2];
        memset(&hdr, 0, sizeof(hdr));
        memset(data, 0xAA, sizeof(data));
        hdr.version = _LINUX_CAPABILITY_VERSION_3;
        long r = syscall(SYS_capget, &hdr, data);
        if (r != 0) {
            failures += fail("capget");
        } else if (data[0].permitted == 0 && data[0].effective == 0 &&
                   data[0].inheritable == 0) {
            // root in this kernel has caps; all-zero is still a valid answer,
            // so only the syscall result is asserted here.
        }
    }

    // getpgrp (111) must report the process group, not the pid.
    {
        pid_t pid = getpid();
        if (setpgid(0, 0) != 0) {
            failures += fail("setpgid");
        } else if (getpgrp() != getpid()) {
            printf("ABI_FAIL:getpgrp pid=%ld pgrp=%ld\n", (long)pid,
                   (long)getpgrp());
            failures++;
        }
    }

    // lstat (6) must report the link, not its target.
    {
        const char *target = "/tmp/abi_lstat_target";
        const char *link = "/tmp/abi_lstat_link";
        int fd = open(target, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (fd >= 0) {
            close(fd);
        }
        unlink(link);
        if (symlink(target, link) != 0) {
            failures += fail("symlink");
        } else {
            struct stat st;
            memset(&st, 0, sizeof(st));
            if (lstat(link, &st) != 0) {
                failures += fail("lstat");
            } else if (!S_ISLNK(st.st_mode)) {
                printf("ABI_FAIL:lstat mode=%#o\n", (unsigned)st.st_mode);
                failures++;
            }
            memset(&st, 0, sizeof(st));
            if (stat(link, &st) != 0) {
                failures += fail("stat");
            } else if (!S_ISREG(st.st_mode)) {
                printf("ABI_FAIL:stat-follows mode=%#o\n", (unsigned)st.st_mode);
                failures++;
            }
        }
        unlink(link);
        unlink(target);
    }

    // renameat2 (316) must honour RENAME_NOREPLACE.
    {
        const char *a = "/tmp/abi_rn_a";
        const char *b = "/tmp/abi_rn_b";
        int fd = open(a, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (fd >= 0) {
            close(fd);
        }
        fd = open(b, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (fd >= 0) {
            close(fd);
        }
        errno = 0;
        if (renameat2(AT_FDCWD, a, AT_FDCWD, b, RENAME_NOREPLACE) == 0) {
            printf("ABI_FAIL:renameat2-noreplace returned success\n");
            failures++;
        } else if (errno != EEXIST) {
            failures += fail("renameat2-noreplace");
        }
        unlink(a);
        unlink(b);
    }

    // 150/151/152 must be munlock/mlockall/munlockall, in that order.
    {
        if (mlockall(MCL_CURRENT | MCL_FUTURE) != 0) {
            failures += fail("mlockall");
        }
        if (munlockall() != 0) {
            failures += fail("munlockall");
        }
    }

    // fanotify_init (300) is not implemented: ENOSYS, not a bogus success.
    {
        errno = 0;
        long r = syscall(SYS_fanotify_init, FAN_CLASS_NOTIF, O_RDONLY | O_CLOEXEC);
        if (r >= 0) {
            printf("ABI_FAIL:fanotify_init fd=%ld\n", r);
            failures++;
            close((int)r);
        } else if (errno != ENOSYS) {
            failures += fail("fanotify_init");
        }
    }

    // 333 is io_pgetevents, not a private call; it must be ENOSYS.
    {
        errno = 0;
        long r = syscall(333, 0, 0, 0, 0, 0, 0);
        if (r != -1 || errno != ENOSYS) {
            printf("ABI_FAIL:io_pgetevents ret=%ld errno=%d\n", r, errno);
            failures++;
        }
    }

    // epoll_pwait(281) with a NULL mask must behave exactly like epoll_wait,
    // including when sigsetsize is 0 (rustix/calloop passes NULL+0). Linux
    // validates sigsetsize only when sigmask is non-NULL. epoll_pwait2(441)
    // must likewise accept a NULL mask and a zero timespec timeout.
    {
        int efd = epoll_create1(EPOLL_CLOEXEC);
        if (efd < 0) {
            failures += fail("epoll_create1");
        } else {
            struct epoll_event ev;
            errno = 0;
            long r = syscall(SYS_epoll_pwait, efd, &ev, 1, 0, NULL, 0);
            if (r != 0) {
                printf("ABI_FAIL:epoll_pwait-nullmask ret=%ld errno=%d\n", r, errno);
                failures++;
            }
            struct timespec ts = {0, 0};
            errno = 0;
            r = syscall(SYS_epoll_pwait2, efd, &ev, 1, &ts, NULL, 0);
            if (r != 0) {
                printf("ABI_FAIL:epoll_pwait2-nullmask ret=%ld errno=%d\n", r, errno);
                failures++;
            }
            // Non-NULL mask with a wrong sigsetsize is EINVAL on Linux.
            sigset_t mask;
            sigemptyset(&mask);
            errno = 0;
            r = syscall(SYS_epoll_pwait, efd, &ev, 1, 0, &mask, 0);
            if (r != -1 || errno != EINVAL) {
                printf("ABI_FAIL:epoll_pwait-badsetsize ret=%ld errno=%d\n", r, errno);
                failures++;
            }
            close(efd);
        }
    }

    // SIGWINCH delivery on a TIOCSWINSZ ioctl must not corrupt the
    // interrupted frame (bash segfaulted at `leave` after this ioctl when the
    // foreground pgrp was finally correct). The child installs a handler,
    // makes itself the slave's foreground group, and loops winsize ioctls
    // with live locals across each call.
    {
        pid_t pid = fork();
        if (pid == 0) {
            struct sigaction sa;
            memset(&sa, 0, sizeof(sa));
            sa.sa_handler = winch_handler;
            sigemptyset(&sa.sa_mask);
            sa.sa_flags = 0;
            if (sigaction(SIGWINCH, &sa, NULL) < 0) _exit(21);
            if (setsid() < 0) _exit(22);
            int m = open("/dev/ptmx", O_RDWR);
            if (m < 0 || unlockpt(m) < 0) _exit(23);
            char *slave_name = ptsname(m);
            if (!slave_name) _exit(24);
            int s = open(slave_name, O_RDWR);
            if (s < 0) _exit(25);
            pid_t me = getpgrp();
            if (ioctl(s, TIOCSPGRP, &me) < 0) _exit(26);
            volatile long checksum = 0;
            for (int i = 0; i < 200; i++) {
                struct winsize ws;
                memset(&ws, 0, sizeof(ws));
                ws.ws_row = 24; ws.ws_col = 80 + (i & 1);
                if (ioctl(s, TIOCSWINSZ, &ws) < 0) _exit(27);
                checksum += i;
                // Force a user-mode boundary so the pending SIGWINCH is
                // delivered on an interrupt frame, then re-enter.
                struct timespec ts = {0, 1000000};
                nanosleep(&ts, NULL);
            }
            if (checksum != 19900) _exit(28);
            if (winch_count == 0) _exit(29);
            _exit(0);
        } else if (pid > 0) {
            int st = 0;
            waitpid(pid, &st, 0);
            if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
                printf("ABI_FAIL:sigwinch-delivery st=%d\n", st);
                failures++;
            }
        }
    }

    if (failures == 0) {
        printf("ABI_PASS\n");
        return 0;
    }
    printf("ABI_FAILURES=%d\n", failures);
    return 1;
}
