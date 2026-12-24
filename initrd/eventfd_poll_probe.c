// Does a userspace write() to an eventfd wake a poller? The kernel-internal
// raise (eventfd_signal_fd) wakes, but the write(2) path may not.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <unistd.h>
#include <sys/eventfd.h>
#include <sys/wait.h>
#include <poll.h>

int main(void) {
    int efd = eventfd(0, EFD_NONBLOCK);
    if (efd < 0) { printf("EVF_CREATE_FAIL\n"); return 1; }
    pid_t c = fork();
    if (c == 0) {
        usleep(50000);
        uint64_t one = 1;
        if (write(efd, &one, 8) != 8) { printf("EVF_CHILD_WRITE_FAIL\n"); _exit(2); }
        _exit(0);
    }
    struct pollfd pf = { .fd = efd, .events = POLLIN, .revents = 0 };
    int r = poll(&pf, 1, 5000); // 5s bound
    int st = 0;
    waitpid(c, &st, 0);
    if (r == 1 && (pf.revents & POLLIN)) { printf("EVENTFD_POLL_OK\n"); return 0; }
    printf("EVENTFD_POLL_FAIL r=%d rev=%x child=%d\n", r, (unsigned)pf.revents, WEXITSTATUS(st));
    return 3;
}
