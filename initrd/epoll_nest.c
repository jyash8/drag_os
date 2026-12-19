// epoll_nest: the two readiness shapes libinput's fd depends on.
// 1) epoll watching another epoll instance (libinput exposes its internal
//    epoll fd; the compositor's calloop watches it).
// 2) an fd that is ALREADY readable when added must report on the next wait
//    (level-triggered semantics).
#include <stdio.h>
#include <unistd.h>
#include <stdint.h>
#include <string.h>
#include <sys/epoll.h>

static int wait_ready(int ep, int want_fd, int timeout_ms) {
    struct epoll_event ev;
    int n = epoll_wait(ep, &ev, 1, timeout_ms);
    if (n != 1) return 0;
    return (int)ev.data.fd == want_fd && (ev.events & EPOLLIN);
}

int main(void) {
    int p[2];
    if (pipe(p) != 0) { printf("EPOLLNEST_FAIL pipe\n"); return 1; }

    // case 1: epoll-in-epoll, event after both levels are registered
    int e1 = epoll_create1(0);
    struct epoll_event a = { .events = EPOLLIN, .data.fd = p[0] };
    epoll_ctl(e1, EPOLL_CTL_ADD, p[0], &a);
    int e2 = epoll_create1(0);
    struct epoll_event b = { .events = EPOLLIN, .data.fd = e1 };
    epoll_ctl(e2, EPOLL_CTL_ADD, e1, &b);
    if (write(p[1], "x", 1) != 1) { printf("EPOLLNEST_FAIL write\n"); return 1; }
    int nested_ok = wait_ready(e2, e1, 200);
    printf("EPOLLNEST nested=%d\n", nested_ok);

    // case 2: fd already readable when added
    int p2[2];
    if (pipe(p2) != 0) { printf("EPOLLNEST_FAIL pipe2\n"); return 1; }
    if (write(p2[1], "y", 1) != 1) { printf("EPOLLNEST_FAIL write2\n"); return 1; }
    int e3 = epoll_create1(0);
    struct epoll_event c = { .events = EPOLLIN, .data.fd = p2[0] };
    epoll_ctl(e3, EPOLL_CTL_ADD, p2[0], &c);
    int prpread_ok = wait_ready(e3, p2[0], 200);
    printf("EPOLLNEST pre_ready=%d\n", prpread_ok);

    printf("EPOLLNEST_DONE nested=%d pre_ready=%d\n", nested_ok, prpread_ok);
    return 0;
}
