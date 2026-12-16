#define _GNU_SOURCE
/* signalfd_probe: discriminate a real signalfd from a fake fd.
 * Linux: signalfd4 delivers blocked signals as signalfd_siginfo;
 *        empty nonblock read is EAGAIN; poll wakes on delivery;
 *        a blocking read wakes when a signal arrives.
 * Fake (EventFd never fed): reads stay empty / poll never readable.
 * Every wait is poll-bounded (~2-3s) plus a 9s alarm() backstop, so a
 * broken kernel fails fast with FAIL markers instead of hanging. */
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_signalfd4
#define SYS_signalfd4 283 /* x86_64 */
#endif
static int signalfd4_raw(int fd, const sigset_t *mask, int flags)
{
    /* kernel sigset is 8 bytes (sizeof(sigset_t) in kernel uapi) */
    return (int)syscall(SYS_signalfd4, fd, mask, 8, flags);
}

static int check_read(int fd, const char *tag, int expect_pid)
{
    struct signalfd_siginfo info;
    memset(&info, 0, sizeof(info));
    errno = 0;
    ssize_t n = read(fd, &info, sizeof(info));
    int e = errno;
    int ok = (n == (ssize_t)sizeof(info) && info.ssi_signo == SIGUSR1 &&
              (int)info.ssi_pid == expect_pid);
    printf("%s %s n=%zd signo=%u pid=%d code=%d errno=%d\n",
           ok ? "OK" : "FAIL", tag, n, info.ssi_signo, (int)info.ssi_pid,
           info.ssi_code, e);
    fflush(stdout);
    return ok ? 0 : 1;
}


/* Poll bounded, then read one record and check signo. Returns 0 ok. */
static int check_read_signo(int fd, const char *tag, int signo)
{
    struct pollfd p = {.fd = fd, .events = POLLIN};
    struct timespec t0;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    int pr = 0;
    for (;;) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        long elapsed_ms = (now.tv_sec - t0.tv_sec) * 1000 +
                          (now.tv_nsec - t0.tv_nsec) / 1000000;
        long remain_ms = 3000 - elapsed_ms;
        if (remain_ms <= 0) { pr = 0; break; }
        errno = 0;
        pr = poll(&p, 1, (int)remain_ms);
        if (pr < 0 && errno == EINTR) continue; /* signal raced the poll */
        break;
    }
    if (!(pr > 0 && (p.revents & POLLIN))) {
        printf("FAIL %s poll pr=%d revents=0x%x errno=%d\n", tag, pr, p.revents, errno);
        fflush(stdout);
        return 1;
    }
    struct signalfd_siginfo info;
    memset(&info, 0, sizeof(info));
    errno = 0;
    ssize_t n = read(fd, &info, sizeof(info));
    int ok = (n == (ssize_t)sizeof(info) && (int)info.ssi_signo == signo);
    printf("%s %s n=%zd signo=%u code=%d errno=%d\n",
           ok ? "OK" : "FAIL", tag, n, info.ssi_signo, info.ssi_code, errno);
    fflush(stdout);
    return ok ? 0 : 1;
}

static void dummy_handler(int sig) { (void)sig; }

/* Bounded waitpid: 0 ok (status filled), 1 timeout (child KILLed+reaped). */
static int wait_bounded(pid_t child, int *status)
{
    for (int i = 0; i < 300; i++) {
        pid_t r = waitpid(child, status, WNOHANG);
        if (r == child) return 0;
        if (r < 0 && errno != EINTR) return 1;
        struct timespec ts = {0, 10 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
    kill(child, SIGKILL);
    waitpid(child, status, 0);
    return 1;
}

int main(void)
{
    int fails = 0;
    alarm(25); /* backstop: SIGALRM default-kills a hung probe */

    /* Block SIGUSR1 (and SIGPIPE) in this thread so signalfd can dequeue
     * them instead of the default action firing. Done before any fork. */
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    sigaddset(&mask, SIGPIPE);
    if (pthread_sigmask(SIG_BLOCK, &mask, NULL) != 0) {
        printf("FAIL SFD_BLOCKMASK errno=%d\n", errno);
        fflush(stdout);
        return 1;
    }
    printf("OK SFD_BLOCKMASK\n");
    fflush(stdout);

    int fd = signalfd4_raw(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    if (fd < 0) {
        printf("FAIL SFD_FD errno=%d\n", errno);
        printf("SIGNALFD_FAIL\n");
        fflush(stdout);
        return 1;
    }
    printf("OK SFD_FD fd=%d\n", fd);
    fflush(stdout);

    /* Nothing pending: nonblocking read must be EAGAIN. */
    {
        char buf[128];
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        int ok = (n == -1 && errno == EAGAIN);
        printf("%s SFD_EMPTY_EAGAIN n=%zd errno=%d\n",
               ok ? "OK" : "FAIL", n, errno);
        fflush(stdout);
        if (!ok)
            fails++;
    }

    /* Raise SIGUSR1 at ourselves: poll must report readable, then the
     * read must dequeue signo/pid of the sender (us). */
    kill(getpid(), SIGUSR1);
    {
        struct pollfd p = {.fd = fd, .events = POLLIN};
        errno = 0;
        int pr = poll(&p, 1, 2000);
        int ok = (pr > 0 && (p.revents & POLLIN));
        printf("%s SFD_POLL_RDY pr=%d revents=0x%x errno=%d\n",
               ok ? "OK" : "FAIL", pr, p.revents, errno);
        fflush(stdout);
        if (!ok)
            fails++;
    }
    fails += check_read(fd, "SFD_GOT_USR1", (int)getpid());

    /* The single raised signal was consumed: empty again. */
    {
        char buf[128];
        errno = 0;
        ssize_t n = read(fd, buf, sizeof(buf));
        int ok = (n == -1 && errno == EAGAIN);
        printf("%s SFD_DRAINED_EAGAIN n=%zd errno=%d\n",
               ok ? "OK" : "FAIL", n, errno);
        fflush(stdout);
        if (!ok)
            fails++;
    }

    /* Blocking read wakeup: separate blocking signalfd; a forked child
     * raises our SIGUSR1 after 200ms. The read is poll-guarded so a
     * fake signalfd times out with a FAIL instead of hanging. */
    {
        int fd2 = signalfd4_raw(-1, &mask, SFD_CLOEXEC);
        if (fd2 < 0) {
            printf("FAIL SFD_BLOCK_FD errno=%d\n", errno);
            fflush(stdout);
            fails++;
        } else {
            pid_t child = fork();
            if (child == 0) {
                struct timespec ts = {0, 200 * 1000 * 1000};
                nanosleep(&ts, NULL);
                kill(getppid(), SIGUSR1);
                _exit(0);
            }
            struct pollfd p = {.fd = fd2, .events = POLLIN};
            errno = 0;
            int pr = poll(&p, 1, 3000);
            int ok = (pr > 0 && (p.revents & POLLIN));
            printf("%s SFD_BLOCK_POLL_RDY pr=%d revents=0x%x errno=%d\n",
                   ok ? "OK" : "FAIL", pr, p.revents, errno);
            fflush(stdout);
            if (!ok) {
                fails++;
            } else {
                /* Readable already: the blocking read returns at once. */
                fails += check_read(fd2, "SFD_BLOCK_GOT_USR1", (int)child);
            }
            if (child > 0) {
                int st = 0;
                waitpid(child, &st, 0);
            }
            close(fd2);
        }
    }

    /* Residual site 1 (syscalls/mod.rs handle_sigpipe): write to a
     * broken pipe with SIGPIPE blocked + a dummy handler installed
     * deposits a SIGPIPE record (and write returns EPIPE). */
    {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = dummy_handler;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGPIPE, &sa, NULL) != 0) {
            printf("FAIL SFD_PIPE_HANDLER errno=%d\n", errno);
            fails++;
        } else {
            sigset_t mp;
            sigemptyset(&mp);
            sigaddset(&mp, SIGPIPE);
            int pfd = signalfd4_raw(-1, &mp, SFD_NONBLOCK | SFD_CLOEXEC);
            int pp[2];
            if (pfd < 0 || pipe(pp) != 0) {
                printf("FAIL SFD_PIPE_SETUP errno=%d\n", errno);
                fails++;
                if (pfd >= 0) close(pfd);
            } else {
                close(pp[0]);
                errno = 0;
                ssize_t w = write(pp[1], "x", 1);
                int we = errno;
                close(pp[1]);
                if (!(w == -1 && we == EPIPE)) {
                    printf("FAIL SFD_PIPE_WRITE w=%zd errno=%d\n", w, we);
                    fails++;
                } else {
                    fails += check_read_signo(pfd, "SFD_GOT_PIPE", SIGPIPE);
                }
                close(pfd);
            }
        }
    }

    /* Residual site 2 (proc.rs SIGCONT-resume arm): a child blocked on
     * SIGCONT, stopped, then kill(SIGCONT) resumes it and deposits a
     * SIGCONT record into the child's signalfd. */
    {
        int syncpipe[2];
        if (pipe(syncpipe) != 0) {
            printf("FAIL SFD_CONT_PIPE errno=%d\n", errno);
            fails++;
        } else {
            pid_t c = fork();
            if (c == 0) {
                sigset_t mc;
                sigemptyset(&mc);
                sigaddset(&mc, SIGCONT);
                pthread_sigmask(SIG_BLOCK, &mc, NULL);
                int cfd = signalfd4_raw(-1, &mc, SFD_NONBLOCK | SFD_CLOEXEC);
                if (cfd < 0) _exit(3);
                if (write(syncpipe[1], "r", 1) != 1) _exit(4);
                kill(getpid(), SIGSTOP);
                _exit(check_read_signo(cfd, "SFD_GOT_CONT", SIGCONT) ? 2 : 0);
            }
            close(syncpipe[1]);
            char b = 0;
            struct pollfd sp = {.fd = syncpipe[0], .events = POLLIN};
            int pr = poll(&sp, 1, 3000);
            ssize_t rd = (pr > 0) ? read(syncpipe[0], &b, 1) : -1;
            close(syncpipe[0]);
            if (!(pr > 0 && rd == 1)) {
                printf("FAIL SFD_CONT_SYNC pr=%d rd=%zd errno=%d\n", pr, rd, errno);
                fails++;
                int st;
                kill(c, SIGKILL);
                waitpid(c, &st, 0);
            } else {
                int st = 0;
                /* Bounded: reap the SIGSTOP stop report. */
                int stopped = 0;
                for (int i = 0; i < 300 && !stopped; i++) {
                    pid_t r = waitpid(c, &st, WUNTRACED | WNOHANG);
                    if (r == c && WIFSTOPPED(st)) stopped = 1;
                    else if (r == c) break;
                    else {
                        struct timespec ts = {0, 10 * 1000 * 1000};
                        nanosleep(&ts, NULL);
                    }
                }
                if (!stopped) {
                    printf("FAIL SFD_CONT_NOTSTOPPED st=0x%x\n", st);
                    fails++;
                    kill(c, SIGKILL);
                    waitpid(c, &st, 0);
                } else if (kill(c, SIGCONT) != 0) {
                    printf("FAIL SFD_CONT_KILL errno=%d\n", errno);
                    fails++;
                    kill(c, SIGKILL);
                    waitpid(c, &st, 0);
                } else if (wait_bounded(c, &st) != 0) {
                    printf("FAIL SFD_CONT_TIMEOUT\n");
                    fails++;
                } else if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) {
                    printf("FAIL SFD_CONT_CHILD st=0x%x\n", st);
                    fails++;
                } else {
                    printf("OK SFD_CONT\n");
                    fflush(stdout);
                }
            }
        }
    }

    close(fd);
    if (fails == 0) {
        printf("SIGNALFD_OK\n");
        fflush(stdout);
        return 0;
    }
    printf("SIGNALFD_FAIL fails=%d\n", fails);
    fflush(stdout);
    return 1;
}
