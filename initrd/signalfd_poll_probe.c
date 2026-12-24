// Does a signal deposit wake a poller on a signalfd?
#define _GNU_SOURCE
#include <stdio.h>
#include <signal.h>
#include <unistd.h>
#include <sys/signalfd.h>
#include <sys/wait.h>
#include <poll.h>

int main(void) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &mask, NULL)) { printf("SFD_BLOCK_FAIL\n"); return 1; }
    int sfd = signalfd(-1, &mask, SFD_NONBLOCK);
    if (sfd < 0) { printf("SFD_CREATE_FAIL\n"); return 2; }
    pid_t me = getpid();
    pid_t c = fork();
    if (c == 0) {
        usleep(50000);
        kill(me, SIGUSR1);
        _exit(0);
    }
    struct pollfd pf = { .fd = sfd, .events = POLLIN, .revents = 0 };
    int r = poll(&pf, 1, 5000);
    int st = 0;
    waitpid(c, &st, 0);
    if (r == 1 && (pf.revents & POLLIN)) {
        struct signalfd_siginfo si;
        ssize_t n = read(sfd, &si, sizeof si);
        if (n == (ssize_t)sizeof si && si.ssi_signo == SIGUSR1) { printf("SIGNALFD_POLL_OK\n"); return 0; }
        printf("SIGNALFD_READ_BAD n=%zd sig=%u\n", n, si.ssi_signo); return 4;
    }
    printf("SIGNALFD_POLL_FAIL r=%d rev=%x\n", r, (unsigned)pf.revents);
    return 3;
}
