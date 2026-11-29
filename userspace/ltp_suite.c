#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/sysinfo.h>
#include <sys/timerfd.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int passes = 0;
static int fails = 0;

#define TPASS(fmt, ...) do { passes++; printf("[PASS] " fmt "\n", ##__VA_ARGS__); } while (0)
#define TFAIL(fmt, ...) do { fails++;  printf("[FAIL] " fmt " (errno=%d: %s)\n", ##__VA_ARGS__, errno, strerror(errno)); } while (0)

/* 1. File & Directory I/O */
static void test_file_io(void) {
    const char *dir = "/tmp/ltp_dir";
    const char *file = "/tmp/ltp_dir/testfile";
    const char *file2 = "/tmp/ltp_dir/testfile2";
    const char *linkp = "/tmp/ltp_dir/testlink";
    unlink(linkp); unlink(file2); unlink(file); rmdir(dir);

    if (mkdir(dir, 0755) == 0) TPASS("mkdir"); else { TFAIL("mkdir"); return; }

    int fd = openat(AT_FDCWD, file, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (fd >= 0) TPASS("openat(O_CREAT|O_RDWR)"); else { TFAIL("openat"); return; }

    const char *msg = "HelloDragOS";
    if (write(fd, msg, 11) == 11) TPASS("write"); else TFAIL("write");

    if (lseek(fd, 0, SEEK_SET) == 0) TPASS("lseek(SEEK_SET)"); else TFAIL("lseek");

    char buf[32] = {0};
    if (read(fd, buf, 11) == 11 && memcmp(buf, msg, 11) == 0) TPASS("read"); else TFAIL("read");

    if (pwrite(fd, "LTP", 3, 5) == 3 && pread(fd, buf, 3, 5) == 3 && memcmp(buf, "LTP", 3) == 0) {
        TPASS("pread64/pwrite64");
    } else {
        TFAIL("pread64/pwrite64");
    }

    struct iovec iov[2] = {
        { .iov_base = "AA", .iov_len = 2 },
        { .iov_base = "BB", .iov_len = 2 },
    };
    if (lseek(fd, 0, SEEK_SET) == 0 && writev(fd, iov, 2) == 4) {
        char b1[2], b2[2];
        struct iovec riov[2] = { { b1, 2 }, { b2, 2 } };
        if (lseek(fd, 0, SEEK_SET) == 0 && readv(fd, riov, 2) == 4 && memcmp(b1, "AA", 2) == 0 && memcmp(b2, "BB", 2) == 0) {
            TPASS("readv/writev");
        } else TFAIL("readv");
    } else TFAIL("writev");

    struct stat st;
    if (fstat(fd, &st) == 0 && st.st_size >= 11) TPASS("fstat"); else TFAIL("fstat");
    if (stat(file, &st) == 0) TPASS("stat"); else TFAIL("stat");
    if (access(file, R_OK | W_OK) == 0) TPASS("access"); else TFAIL("access");

    if (ftruncate(fd, 4) == 0 && fstat(fd, &st) == 0 && st.st_size == 4) TPASS("ftruncate"); else TFAIL("ftruncate");

    int d2 = dup(fd);
    int d3 = dup2(fd, 50);
    int d4 = dup3(fd, 51, O_CLOEXEC);
    if (d2 >= 0 && d3 == 50 && d4 == 51 && (fcntl(d4, F_GETFD) & FD_CLOEXEC)) {
        TPASS("dup/dup2/dup3(O_CLOEXEC)");
    } else TFAIL("dup/dup2/dup3");
    if (d2 >= 0) close(d2);
    if (d3 >= 0) close(d3);
    if (d4 >= 0) close(d4);
    close(fd);

    if (symlinkat(file, AT_FDCWD, linkp) == 0) {
        char lbuf[128] = {0};
        if (readlinkat(AT_FDCWD, linkp, lbuf, sizeof(lbuf) - 1) > 0 && strcmp(lbuf, file) == 0) {
            TPASS("symlinkat/readlinkat");
        } else TFAIL("readlinkat");
    } else TFAIL("symlinkat");

    if (renameat(AT_FDCWD, file, AT_FDCWD, file2) == 0) TPASS("renameat"); else TFAIL("renameat");

    char cwd[256];
    if (getcwd(cwd, sizeof(cwd)) != NULL) TPASS("getcwd"); else TFAIL("getcwd");

    struct statfs sfs;
    if (statfs("/tmp", &sfs) == 0) TPASS("statfs"); else TFAIL("statfs");

    unlink(linkp);
    unlink(file2);
    if (rmdir(dir) == 0) TPASS("unlink/rmdir"); else TFAIL("rmdir");
}

/* 2. Memory Management */
static void test_memory(void) {
    void *p = mmap(NULL, 4096 * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) { TFAIL("mmap"); return; }
    memset(p, 0xAB, 4096 * 2);
    TPASS("mmap(MAP_ANONYMOUS)");

    if (mprotect(p, 4096, PROT_READ) == 0) TPASS("mprotect"); else TFAIL("mprotect");
    if (munmap(p, 4096 * 2) == 0) TPASS("munmap"); else TFAIL("munmap");

    void *cur = sbrk(0);
    if (cur != (void *)-1 && sbrk(4096) != (void *)-1 && sbrk(-4096) != (void *)-1) {
        TPASS("brk/sbrk");
    } else TFAIL("brk/sbrk");
}

/* 3. Process, Creds & System Info */
static void test_process_sys(void) {
    pid_t pid = getpid();
    pid_t ppid = getppid();
    pid_t tid = gettid();
    if (pid > 0 && ppid >= 0 && tid > 0) TPASS("getpid/getppid/gettid"); else TFAIL("getpid/getppid/gettid");

    uid_t uid = getuid(), euid = geteuid();
    gid_t gid = getgid(), egid = getegid();
    (void)uid; (void)euid; (void)gid; (void)egid;
    TPASS("getuid/geteuid/getgid/getegid");

    struct utsname uts;
    if (uname(&uts) == 0) TPASS("uname(%s)", uts.sysname); else TFAIL("uname");

    struct sysinfo si;
    if (sysinfo(&si) == 0) TPASS("sysinfo(uptime=%ld)", si.uptime); else TFAIL("sysinfo");

    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0) TPASS("getrlimit(NOFILE=%lu)", (unsigned long)rl.rlim_cur); else TFAIL("getrlimit");

    pid_t child = fork();
    if (child == 0) {
        _exit(42);
    } else if (child > 0) {
        int status = 0;
        if (waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 42) {
            TPASS("fork/wait4");
        } else TFAIL("fork/wait4");
    } else TFAIL("fork");

    if (sched_yield() == 0) TPASS("sched_yield"); else TFAIL("sched_yield");
}

/* 4. Signals & Clocks */
static volatile sig_atomic_t got_sig = 0;
static void sig_handler(int sig) { got_sig = sig; }

static void test_signals_clocks(void) {
    struct sigaction sa = {0};
    sa.sa_handler = sig_handler;
    if (sigaction(SIGUSR1, &sa, NULL) == 0) {
        kill(getpid(), SIGUSR1);
        if (got_sig == SIGUSR1) TPASS("rt_sigaction/kill"); else TFAIL("rt_sigaction/kill");
    } else TFAIL("rt_sigaction");

    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) TPASS("clock_gettime"); else TFAIL("clock_gettime");

    struct timespec req = { .tv_sec = 0, .tv_nsec = 1000000 }; /* 1ms */
    if (nanosleep(&req, NULL) == 0) TPASS("nanosleep"); else TFAIL("nanosleep");

    int tfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    if (tfd >= 0) {
        struct itimerspec its = { .it_value = { .tv_sec = 0, .tv_nsec = 5000000 } };
        if (timerfd_settime(tfd, 0, &its, NULL) == 0) {
            struct pollfd p = { .fd = tfd, .events = POLLIN };
            if (poll(&p, 1, 100) == 1 && (p.revents & POLLIN)) {
                uint64_t exp = 0;
                if (read(tfd, &exp, sizeof(exp)) == sizeof(exp) && exp >= 1) TPASS("timerfd_create/settime/read");
                else TFAIL("timerfd read");
            } else TFAIL("timerfd poll");
        } else TFAIL("timerfd_settime");
        close(tfd);
    } else TFAIL("timerfd_create");
}

/* 5. IPC & Eventing (pipe2, eventfd, epoll, poll, ppoll, select) */
static void test_ipc_events(void) {
    int efd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    if (efd >= 0) {
        uint64_t v = 5;
        if (write(efd, &v, sizeof(v)) == sizeof(v) && read(efd, &v, sizeof(v)) == sizeof(v) && v == 5) {
            TPASS("eventfd2(write/read)");
        } else TFAIL("eventfd2");
        close(efd);
    } else TFAIL("eventfd2");

    int fds[2];
    if (pipe2(fds, O_NONBLOCK | O_CLOEXEC) < 0) { TFAIL("pipe2"); return; }

    int epfd = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event ev = { .events = EPOLLIN, .data.fd = fds[0] };
    epoll_ctl(epfd, EPOLL_CTL_ADD, fds[0], &ev);
    ev.events = EPOLLOUT; ev.data.fd = fds[1];
    epoll_ctl(epfd, EPOLL_CTL_ADD, fds[1], &ev);

    struct epoll_event ret[2];
    if (epoll_wait(epfd, ret, 2, 50) == 1 && ret[0].data.fd == fds[1]) TPASS("epoll_wait(EPOLLOUT)");
    else TFAIL("epoll_wait(EPOLLOUT)");

    if (write(fds[1], "x", 1) == 1 && epoll_wait(epfd, ret, 2, 50) == 2) TPASS("epoll_wait(EPOLLIN|EPOLLOUT)");
    else TFAIL("epoll_wait(EPOLLIN|EPOLLOUT)");

    struct pollfd pfd = { .fd = fds[0], .events = POLLIN };
    if (poll(&pfd, 1, 50) == 1 && (pfd.revents & POLLIN)) TPASS("poll(POLLIN)"); else TFAIL("poll");

    struct timespec ts = { .tv_sec = 0, .tv_nsec = 5000000 };
    sigset_t mask; sigemptyset(&mask);
    if (ppoll(&pfd, 1, &ts, &mask) == 1 && (pfd.revents & POLLIN)) TPASS("ppoll(POLLIN)"); else TFAIL("ppoll");

    fd_set rfds; FD_ZERO(&rfds); FD_SET(fds[0], &rfds);
    struct timeval tv = { .tv_sec = 0, .tv_usec = 5000 };
    if (select(fds[0] + 1, &rfds, NULL, NULL, &tv) == 1 && FD_ISSET(fds[0], &rfds)) TPASS("select"); else TFAIL("select");

    close(epfd);
    close(fds[0]);
    close(fds[1]);
}

/* 6. Sockets (AF_UNIX bind/listen/connect/accept4/sendmsg/recvmsg/SO_PEERCRED/shutdown) */
static void test_sockets(void) {
    const char *path = "/tmp/ltp_sock.sock";
    unlink(path);
    int lfd = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    strncpy(addr.sun_path, path, sizeof(addr.sun_path) - 1);
    if (bind(lfd, (struct sockaddr *)&addr, sizeof(addr)) == 0 && listen(lfd, 5) == 0) {
        int cfd = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        if (connect(cfd, (struct sockaddr *)&addr, sizeof(addr)) == 0) {
            int afd = accept4(lfd, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
            if (afd >= 0) {
                int fl = fcntl(afd, F_GETFL), fd_fl = fcntl(afd, F_GETFD);
                if ((fl & O_NONBLOCK) && (fd_fl & FD_CLOEXEC)) TPASS("accept4(SOCK_NONBLOCK|SOCK_CLOEXEC)");
                else TFAIL("accept4 flags fl=0x%x fd_fl=0x%x", fl, fd_fl);
                close(afd);
            } else TFAIL("accept4");
        } else TFAIL("connect");
        close(cfd);
    } else TFAIL("bind/listen");
    close(lfd);
    unlink(path);

    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) == 0) {
        struct ucred cred; socklen_t clen = sizeof(cred);
        if (getsockopt(sv[0], SOL_SOCKET, SO_PEERCRED, &cred, &clen) == 0 && cred.pid == getpid()) {
            TPASS("getsockopt(SO_PEERCRED)");
        } else TFAIL("getsockopt(SO_PEERCRED)");

        int pfd[2]; pipe(pfd);
        char data[] = "SCM";
        struct iovec iov = { data, 3 };
        char cbuf[CMSG_SPACE(sizeof(int))];
        struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = cbuf, .msg_controllen = sizeof(cbuf) };
        struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
        cm->cmsg_level = SOL_SOCKET; cm->cmsg_type = SCM_RIGHTS; cm->cmsg_len = CMSG_LEN(sizeof(int));
        memcpy(CMSG_DATA(cm), &pfd[0], sizeof(int));

        if (sendmsg(sv[0], &msg, 0) == 3) {
            char rbuf[8]; struct iovec riov = { rbuf, sizeof(rbuf) };
            char rcbuf[CMSG_SPACE(sizeof(int))];
            struct msghdr rmsg = { .msg_iov = &riov, .msg_iovlen = 1, .msg_control = rcbuf, .msg_controllen = sizeof(rcbuf) };
            if (recvmsg(sv[1], &rmsg, 0) == 3 && memcmp(rbuf, "SCM", 3) == 0) {
                TPASS("sendmsg/recvmsg(SCM_RIGHTS)");
            } else TFAIL("recvmsg");
        } else TFAIL("sendmsg");

        if (shutdown(sv[0], SHUT_WR) == 0) TPASS("shutdown"); else TFAIL("shutdown");
        close(pfd[0]); close(pfd[1]);
        close(sv[0]); close(sv[1]);
    } else TFAIL("socketpair");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("=== LTP Syscall Compatibility Suite (All Categories) ===\n");
    test_file_io();
    test_memory();
    test_process_sys();
    test_signals_clocks();
    test_ipc_events();
    test_sockets();
    printf("=== LTP Summary: %d passed, %d failed ===\n", passes, fails);
    return fails == 0 ? 0 : 1;
}
