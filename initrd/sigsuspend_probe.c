// rt_sigsuspend(2) probe: EINTR on a delivered signal, and the caller's mask
// restored on return.
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t got_usr1;

static void on_usr1(int sig)
{
    (void)sig;
    got_usr1 = 1;
}

int main(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_usr1;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL) != 0) {
        printf("SUSPEND_FAIL:sigaction errno=%d\n", errno);
        return 1;
    }

    // Block SIGUSR1 so a delivered one stays pending until we allow it.
    sigset_t block, current, suspend;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &block, &current) != 0) {
        printf("SUSPEND_FAIL:sigprocmask errno=%d\n", errno);
        return 1;
    }

    pid_t child = fork();
    if (child == 0) {
        struct timespec ts = {0, 200 * 1000 * 1000};
        nanosleep(&ts, NULL);
        kill(getppid(), SIGUSR1);
        _exit(0);
    }

    // Suspend with SIGUSR1 unblocked; every other signal keeps the caller's
    // mask. The parent must wake with EINTR.
    suspend = current;
    sigdelset(&suspend, SIGUSR1);

    errno = 0;
    // The kernel syscall takes the raw 8-byte mask, not the 128-byte glibc
    // sigset_t (this is what glibc's own sigsuspend() wrapper sends).
    long r = syscall(SYS_rt_sigsuspend, &suspend, 8);
    if (r != -1 || errno != EINTR) {
        printf("SUSPEND_FAIL:ret=%ld errno=%d\n", r, errno);
        return 1;
    }

    // The old mask (SIGUSR1 blocked) must be back.
    sigset_t after;
    if (sigprocmask(SIG_BLOCK, NULL, &after) != 0) {
        printf("SUSPEND_FAIL:query errno=%d\n", errno);
        return 1;
    }
    if (!sigismember(&after, SIGUSR1)) {
        printf("SUSPEND_FAIL:mask not restored\n");
        return 1;
    }

    int st = 0;
    waitpid(child, &st, 0);

    // Unblock and let the signal be delivered on the next user-mode frame.
    sigset_t unblock;
    sigemptyset(&unblock);
    sigaddset(&unblock, SIGUSR1);
    sigprocmask(SIG_UNBLOCK, &unblock, NULL);

    for (volatile unsigned long spin = 0; spin < 400000000UL && !got_usr1; spin++) {
        if ((spin & 0xFFFFF) == 0)
            syscall(SYS_sched_yield);
    }
    if (!got_usr1) {
        printf("SUSPEND_FAIL:handler not run\n");
        return 1;
    }

    printf("SUSPEND_PASS\n");
    return 0;
}
