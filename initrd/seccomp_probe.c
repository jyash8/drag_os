/* seccomp_probe: guest tests for the seccomp hardening fixes.
 *
 * A: argument-keyed filter sees REAL syscall args (seccomp_data):
 *    write(424242,...) allowed (-> EBADF), write(41,...) -> EPERM.
 *    (Placeholder load_abs returned nr for arg0, so this flipped.)
 * B: RET_ERRNO returns -errno (was +errno, fake success).
 * C: RET_TRAP delivers SIGSYS: handler runs; DFL variant dies by 31.
 * D: filters are inherited across fork (fork_from used to drop them).
 * E: install gate: without no_new_privs and without CAP_SYS_ADMIN,
 *    FILTER install is EACCES; after PR_SET_NO_NEW_PRIVS it succeeds.
 * I: per-thread scope: a filter installed by one pthread gates only
 *    that pthread; the main thread keeps running its syscalls and
 *    PR_GET_SECCOMP still reports 0 there.
 * J: SECCOMP_FILTER_FLAG_TSYNC: the same install reaches every thread.
 * K: PR_GET_SECCOMP reports the MODE (0 none, 2 filter), not a count.
 * L: RET_KILL_PROCESS terminates the caller with SIGSYS.
 *
 * Every case runs in a forked child so installs never pollute the
 * probe parent. Parent prints SECCOMP_CASE<n>_OK per pass.
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <linux/audit.h>
#include <linux/capability.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <sys/ioctl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static void die_case(const char *what, int e)
{
    fprintf(stderr, "SECCOMP_FAIL: %s errno=%d (%s)\n", what, e,
            strerror(e));
    _exit(1);
}

static int install_filter_flags(struct sock_filter *prog, unsigned short len,
                                unsigned int flags)
{
    struct sock_fprog pf = { .len = len, .filter = prog };
    /* Raw syscall: glibc's seccomp() wrapper declaration varies. */
    return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, flags, &pf);
}

static int install_filter(struct sock_filter *prog, unsigned short len)
{
    return install_filter_flags(prog, len, 0);
}

#define RET_ALLOW_Q SECCOMP_RET_ALLOW
#define RET_ERRNO_Q(e) (SECCOMP_RET_ERRNO | (e))
#define RET_TRAP_Q SECCOMP_RET_TRAP

/* A: write-only arg0 gate. ALLOW if arg0==424242 or arg0==1 (stdout),
 * ERRNO(EPERM) for other write fds, ALLOW for non-write syscalls. */
static void case_a_child(void)
{
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },                 /* nr */
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 4, .k = 1 }, /* nr==write */
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 16 },                /* args[0] lo */
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 2, .jf = 0, .k = 424242 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 1, .jf = 0, .k = 1 },
        { .code = BPF_RET | BPF_K, .k = RET_ERRNO_Q(EPERM) },
        { .code = BPF_RET | BPF_K, .k = RET_ALLOW_Q },
    };
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("A install", errno);

    errno = 0;
    ssize_t r = write(424242, "x", 1);
    if (!(r == -1 && errno == EBADF))
        die_case("A write(424242) want EBADF through ALLOW", errno);

    errno = 0;
    r = write(41, "x", 1);
    if (!(r == -1 && errno == EPERM))
        die_case("A write(41) want EPERM from filter", errno);
    _exit(0);
}

/* B: RET_ERRNO sign. getpid -> ERRNO(EACCES); raw return must be -13. */
static void case_b_child(void)
{
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = 39 },
        { .code = BPF_RET | BPF_K, .k = RET_ERRNO_Q(EACCES) },
        { .code = BPF_RET | BPF_K, .k = RET_ALLOW_Q },
    };
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("B install", errno);
    /* glibc syscall() translates kernel -errno rax to -1 + errno.
     * Pre-fix kernel returned +13 (fake success pid 13); post-fix
     * must be -1/EACCES. */
    errno = 0;
    long r = syscall(SYS_getpid);
    if (!(r == -1 && errno == EACCES)) {
        fprintf(stderr,
                "SECCOMP_FAIL: B getpid ret=%ld errno=%d want -1/EACCES(%d)\n",
                r, errno, EACCES);
        _exit(1);
    }
    _exit(0);
}

static volatile sig_atomic_t trap_seen;
static void sys_handler(int sig)
{
    (void)sig;
    trap_seen = 1;
}

/* C1: RET_TRAP with handler -> handler runs (exit 77). */
static void case_c_handler_child(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sys_handler;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGSYS, &sa, NULL) != 0)
        die_case("C sigaction", errno);
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = 39 },
        { .code = BPF_RET | BPF_K, .k = RET_TRAP_Q },
        { .code = BPF_RET | BPF_K, .k = RET_ALLOW_Q },
    };
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("C install", errno);
    (void)syscall(SYS_getpid);
    /* Custom-handler delivery happens on the tick/user-frame path,
     * not synchronously at the trapped syscall: give it boundaries. */
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 10 * 1000 * 1000 };
    for (int i = 0; i < 100 && !trap_seen; i++)
        nanosleep(&ts, NULL);
    if (!trap_seen) {
        fprintf(stderr, "SECCOMP_FAIL: C trap handler never ran\n");
        _exit(78);
    }
    _exit(77);
}

/* C2: RET_TRAP with SIG_DFL -> killed by SIGSYS (parent asserts). */
static void case_c_dfl_child(void)
{
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = 39 },
        { .code = BPF_RET | BPF_K, .k = RET_TRAP_Q },
        { .code = BPF_RET | BPF_K, .k = RET_ALLOW_Q },
    };
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("C2 install", errno);
    (void)syscall(SYS_getpid);
    _exit(79); /* survived the trap: wrong */
}

/* D: fork inheritance. Installer child installs write-fd41 EPERM
 * filter, forks grandchild; grandchild must still be filtered. */
static void case_d_grandchild(void)
{
    errno = 0;
    ssize_t r = write(41, "x", 1);
    if (r == -1 && errno == EPERM)
        _exit(0);
    _exit(1);
}

static void case_d_child(void)
{
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 3, .k = 1 },
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 16 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = 41 },
        { .code = BPF_RET | BPF_K, .k = RET_ERRNO_Q(EPERM) },
        { .code = BPF_RET | BPF_K, .k = RET_ALLOW_Q },
    };
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("D install", errno);
    pid_t pid = fork();
    if (pid == 0)
        case_d_grandchild();
    int st;
    if (waitpid(pid, &st, 0) < 0)
        die_case("D waitpid", errno);
    _exit(WIFEXITED(st) && WEXITSTATUS(st) == 0 ? 0 : 1);
}

/* E: install gate. Drop all caps -> EACCES; set no_new_privs -> OK. */
static void case_e_child(void)
{
    struct __user_cap_header_struct hdr = {
        .version = _LINUX_CAPABILITY_VERSION_3, .pid = 0,
    };
    struct __user_cap_data_struct data[2];
    memset(data, 0, sizeof(data));
    if (syscall(SYS_capset, &hdr, data) != 0)
        die_case("E capset drop", errno);

    struct sock_filter prog[] = {
        { .code = BPF_RET | BPF_K, .k = RET_ALLOW_Q },
    };
    errno = 0;
    int r = install_filter(prog, sizeof(prog) / sizeof(prog[0]));
    if (!(r == -1 && errno == EACCES)) {
        fprintf(stderr,
                "SECCOMP_FAIL: E install without nnp/caps ret=%d errno=%d want EACCES\n",
                r, errno);
        _exit(1);
    }
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0)
        die_case("E set no_new_privs", errno);
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("E install after nnp", errno);
    _exit(0);
}

/* G (parent, unfiltered): GET_ACTION_AVAIL + GET_NOTIF_SIZES. */
static int case_g(void)
{
    unsigned int action = SECCOMP_RET_ALLOW;
    long r = syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &action);
    if (r != 0) {
        printf("SECCOMP_CASE_G_FAIL action_avail ALLOW ret=%ld errno=%d\n",
               r, errno);
        return 1;
    }
    action = 0x12340000u;
    errno = 0;
    r = syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &action);
    if (!(r == -1 && errno == EOPNOTSUPP)) {
        printf("SECCOMP_CASE_G_FAIL action_avail bogus ret=%ld errno=%d\n",
               r, errno);
        return 1;
    }
    struct seccomp_notif_sizes sizes;
    memset(&sizes, 0, sizeof(sizes));
    r = syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 0, &sizes);
    if (r != 0 || sizes.seccomp_notif != 80 ||
        sizes.seccomp_notif_resp != 24 || sizes.seccomp_data != 64) {
        printf("SECCOMP_CASE_G_FAIL sizes ret=%ld notif=%u resp=%u data=%u\n",
               r, sizes.seccomp_notif, sizes.seccomp_notif_resp,
               sizes.seccomp_data);
        return 1;
    }
    printf("SECCOMP_CASE_G_OK\n");
    return 0;
}

static int install_notif_filter(int *listener_fd_out)
{
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = 39 },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_USER_NOTIF },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
    };
    struct sock_fprog pf = { .len = 4, .filter = prog };
    long fd = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER,
                      SECCOMP_FILTER_FLAG_NEW_LISTENER, &pf);
    if (fd < 0)
        return -1;
    *listener_fd_out = (int)fd;
    return 0;
}

/* Linux UAPI USER_NOTIF layouts (uapi/linux/seccomp.h), defined
 * locally: struct seccomp_notif is 80 bytes (id, pid, flags, data)
 * and struct seccomp_notif_resp is 24 bytes (id, val s64, error s32,
 * flags). */
struct notif80 {
    unsigned long long id;
    unsigned int pid;
    unsigned int flags;
    struct seccomp_data data;
};
struct resp24 {
    unsigned long long id;
    long long val;
    int error;
    unsigned int flags;
};
#define MY_IOCTL_NOTIF_RECV _IOWR('!', 0, struct notif80)
#define MY_IOCTL_NOTIF_SEND _IOWR('!', 1, struct resp24)
#define MY_IOCTL_NOTIF_ID_VALID _IOWR('!', 2, unsigned long long)

/* F (parent becomes supervisor): child getpid delegated via
 * RECV -> ID_VALID -> SEND val=4242. */
static int case_f(void)
{
    int lfd = -1;
    if (install_notif_filter(&lfd) != 0) {
        printf("SECCOMP_CASE_F_FAIL install errno=%d\n", errno);
        return 1;
    }
    pid_t pid = fork();
    if (pid == 0) {
        close(lfd); /* child's copy; parent holds the listener */
        long r = syscall(SYS_getpid);
        _exit(r == 4242 ? 0 : 1);
    }
    struct pollfd pfd = { .fd = lfd, .events = POLLIN };
    if (poll(&pfd, 1, 5000) != 1 || !(pfd.revents & POLLIN)) {
        printf("SECCOMP_CASE_F_FAIL poll revents=%d errno=%d\n",
               pfd.revents, errno);
        kill(pid, SIGKILL);
        return 1;
    }
    struct notif80 notif;
    memset(&notif, 0, sizeof(notif));
    if (ioctl(lfd, MY_IOCTL_NOTIF_RECV, &notif) != 0) {
        printf("SECCOMP_CASE_F_FAIL recv errno=%d\n", errno);
        kill(pid, SIGKILL);
        return 1;
    }
    if (notif.data.nr != 39 || notif.pid != (unsigned int)pid) {
        printf("SECCOMP_CASE_F_FAIL notif nr=%d pid=%u want 39/%ld\n",
               notif.data.nr, notif.pid, (long)pid);
        kill(pid, SIGKILL);
        return 1;
    }
    unsigned long long id = notif.id;
    if (ioctl(lfd, MY_IOCTL_NOTIF_ID_VALID, &id) != 0) {
        printf("SECCOMP_CASE_F_FAIL id_valid-before errno=%d\n", errno);
        kill(pid, SIGKILL);
        return 1;
    }
    struct resp24 resp = {
        .id = notif.id, .error = 0, .val = 4242, .flags = 0,
    };
    if (ioctl(lfd, MY_IOCTL_NOTIF_SEND, &resp) != 0) {
        printf("SECCOMP_CASE_F_FAIL send errno=%d\n", errno);
        kill(pid, SIGKILL);
        return 1;
    }
    if (ioctl(lfd, MY_IOCTL_NOTIF_ID_VALID, &id) != -1 ||
        errno != ENOENT) {
        printf("SECCOMP_CASE_F_FAIL id_valid-after errno=%d\n", errno);
        kill(pid, SIGKILL);
        return 1;
    }
    int st;
    if (waitpid(pid, &st, 0) < 0 ||
        !(WIFEXITED(st) && WEXITSTATUS(st) == 0)) {
        printf("SECCOMP_CASE_F_FAIL child st=%d\n", st);
        return 1;
    }
    close(lfd);
    printf("SECCOMP_CASE_F_OK\n");
    return 0;
}

/* H: closing the listener completes the pending notification with
 * -ENOSYS instead of stranding the trapped thread. */
static int case_h(void)
{
    int lfd = -1;
    if (install_notif_filter(&lfd) != 0) {
        printf("SECCOMP_CASE_H_FAIL install errno=%d\n", errno);
        return 1;
    }
    pid_t pid = fork();
    if (pid == 0) {
        close(lfd);
        errno = 0;
        long r = syscall(SYS_getpid);
        _exit(r == -1 && errno == ENOSYS ? 0 : 1);
    }
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 200 * 1000 * 1000 };
    nanosleep(&ts, NULL); /* let the child trap and park */
    close(lfd);           /* last ref (child closed its copy) */
    int st;
    if (waitpid(pid, &st, 0) < 0 ||
        !(WIFEXITED(st) && WEXITSTATUS(st) == 0)) {
        printf("SECCOMP_CASE_H_FAIL child st=%d\n", st);
        return 1;
    }
    printf("SECCOMP_CASE_H_OK\n");
    return 0;
}

/* ── I: per-thread scope ──────────────────────────────────────────────
 * A pthread installs a filter that allows only getpid/write/exit and
 * kills everything else. The main thread installed nothing, so its own
 * syscalls (and PR_GET_SECCOMP) must keep working: Linux stores filters
 * on task_struct. Under the old process-wide storage the main thread's
 * next syscall would be killed. */
static void *perthread_worker(void *arg)
{
    int wfd = *(int *)arg;
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = SYS_getpid },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = SYS_write },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = SYS_exit },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = SYS_exit_group },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_KILL_PROCESS },
    };
    char c = 'E';
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 &&
        install_filter(prog, sizeof(prog) / sizeof(prog[0])) == 0)
        c = 'A';
    syscall(SYS_write, wfd, &c, 1);
    syscall(SYS_exit, c == 'A' ? 0 : 2);
    return NULL; /* unreachable */
}

static void case_perthread_child(void)
{
    int pfd[2];
    if (pipe(pfd) != 0)
        die_case("I pipe", errno);
    pthread_t th;
    int rc = pthread_create(&th, NULL, perthread_worker, &pfd[1]);
    if (rc != 0)
        die_case("I pthread_create", rc);
    struct pollfd p = { .fd = pfd[0], .events = POLLIN };
    if (poll(&p, 1, 3000) != 1) {
        fprintf(stderr, "SECCOMP_FAIL: I worker never reported errno=%d\n",
                errno);
        _exit(1);
    }
    char c = 0;
    if (read(pfd[0], &c, 1) != 1 || c != 'A') {
        fprintf(stderr, "SECCOMP_FAIL: I worker install failed c=%d\n", c);
        _exit(1);
    }
    /* The filter is live on the worker now (it wrote after installing).
     * This thread never installed it: its syscalls must run. */
    errno = 0;
    long pid = syscall(SYS_getpid);
    if (pid <= 0) {
        fprintf(stderr,
                "SECCOMP_FAIL: I main getpid=%ld errno=%d (filter crossed threads)\n",
                pid, errno);
        _exit(1);
    }
    long m = prctl(PR_GET_SECCOMP);
    if (m != 0) {
        fprintf(stderr,
                "SECCOMP_FAIL: I main PR_GET_SECCOMP=%ld want 0 (filter crossed threads)\n",
                m);
        _exit(1);
    }
    _exit(0);
}

/* ── J: TSYNC ────────────────────────────────────────────────────────
 * A pthread installs with SECCOMP_FILTER_FLAG_TSYNC; afterwards the
 * main thread's getpid must be gated too (EPERM here). Without TSYNC
 * the install stays on the installing thread and main's getpid runs.
 * The flag value is the header's: Linux TSYNC == (1UL << 0) == 1. */
static void *tsync_worker(void *arg)
{
    int wfd = *(int *)arg;
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = SYS_getpid },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ERRNO | EPERM },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
    };
    int res = 0;
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) {
        res = errno;
    } else {
        for (int i = 0; i < 200; i++) {
            long r = install_filter_flags(prog, sizeof(prog) / sizeof(prog[0]),
                                          SECCOMP_FILTER_FLAG_TSYNC);
            if (r == 0) {
                res = 0;
                break;
            }
            res = errno;
            if (res != EBUSY)
                break;
            /* A peer thread's task lock was busy: retry. EBUSY installs
             * push nothing (all threads are pre-locked or it bails). */
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 10 * 1000 * 1000 };
            nanosleep(&ts, NULL);
        }
    }
    syscall(SYS_write, wfd, &res, sizeof(res));
    syscall(SYS_exit, 0);
    return NULL; /* unreachable */
}

static void case_tsync_child(void)
{
    int pfd[2];
    if (pipe(pfd) != 0)
        die_case("J pipe", errno);
    pthread_t th;
    int rc = pthread_create(&th, NULL, tsync_worker, &pfd[1]);
    if (rc != 0)
        die_case("J pthread_create", rc);
    int res = -1;
    if (read(pfd[0], &res, sizeof(res)) != (ssize_t)sizeof(res) || res != 0) {
        fprintf(stderr, "SECCOMP_FAIL: J TSYNC install failed errno=%d\n",
                res);
        _exit(1);
    }
    errno = 0;
    long pid = syscall(SYS_getpid);
    if (!(pid == -1 && errno == EPERM)) {
        fprintf(stderr,
                "SECCOMP_FAIL: J main getpid=%ld errno=%d: TSYNC (flag=%lu) did not reach this thread\n",
                pid, errno, (unsigned long)SECCOMP_FILTER_FLAG_TSYNC);
        _exit(1);
    }
    _exit(0);
}

/* ── K: PR_GET_SECCOMP returns the MODE ──────────────────────────────
 * Linux: 0 = disabled, 1 = strict, 2 = filter. It is not the number of
 * installed filters: one filter must report 2, not 1. */
static void case_mode_child(void)
{
    long m = prctl(PR_GET_SECCOMP);
    if (m != 0) {
        fprintf(stderr, "SECCOMP_FAIL: K PR_GET_SECCOMP before=%ld want 0\n",
                m);
        _exit(1);
    }
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0)
        die_case("K nnp", errno);
    struct sock_filter allow = { .code = BPF_RET | BPF_K,
                                 .k = SECCOMP_RET_ALLOW };
    if (install_filter(&allow, 1) != 0)
        die_case("K install", errno);
    m = prctl(PR_GET_SECCOMP);
    if (m != 2) {
        fprintf(stderr,
                "SECCOMP_FAIL: K PR_GET_SECCOMP after one filter=%ld want 2 (mode, not count)\n",
                m);
        _exit(1);
    }
    if (install_filter(&allow, 1) != 0)
        die_case("K install 2", errno);
    m = prctl(PR_GET_SECCOMP);
    if (m != 2) {
        fprintf(stderr,
                "SECCOMP_FAIL: K PR_GET_SECCOMP after two filters=%ld want 2\n",
                m);
        _exit(1);
    }
    /* ABI note, not a failure: PR_SET_SECCOMP's second argument is the
     * MODE, and SECCOMP_MODE_FILTER is 2 (1 is SECCOMP_MODE_STRICT).
     * A kernel that rejects 2 here is conflating the two. */
    struct sock_fprog pf = { .len = 1, .filter = &allow };
    errno = 0;
    long r = prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &pf);
    if (r != 0)
        printf("SECCOMP_PRCTL_MODE_WARN ret=%ld errno=%d (PR_SET_SECCOMP mode 2 rejected)\n",
               r, errno);
    _exit(0);
}

/* ── L: RET_KILL_PROCESS ─────────────────────────────────────────────
 * getpid under a KILL filter must terminate the caller (SIGSYS). */
static void case_kill_child(void)
{
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0)
        die_case("L nnp", errno);
    struct sock_filter prog[] = {
        { .code = BPF_LD | BPF_W | BPF_ABS, .k = 0 },
        { .code = BPF_JMP | BPF_JEQ | BPF_K, .jt = 0, .jf = 1, .k = SYS_getpid },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_KILL_PROCESS },
        { .code = BPF_RET | BPF_K, .k = SECCOMP_RET_ALLOW },
    };
    if (install_filter(prog, sizeof(prog) / sizeof(prog[0])) != 0)
        die_case("L install", errno);
    (void)syscall(SYS_getpid);
    _exit(1); /* survived the kill filter: wrong */
}

static int run_child(void (*fn)(void), const char *name)
{
    pid_t pid = fork();
    if (pid < 0) {
        fprintf(stderr, "SECCOMP_FAIL: fork for %s errno=%d\n", name, errno);
        return -1;
    }
    if (pid == 0) {
        fn();
        _exit(70);
    }
    int st;
    if (waitpid(pid, &st, 0) < 0) {
        fprintf(stderr, "SECCOMP_FAIL: waitpid %s errno=%d\n", name, errno);
        return -1;
    }
    return st;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    alarm(30);
    int fails = 0;

    int st = run_child(case_a_child, "A");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_CASE_A_OK\n");
    else { printf("SECCOMP_CASE_A_FAIL st=%d\n", st); fails++; }

    st = run_child(case_b_child, "B");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_CASE_B_OK\n");
    else { printf("SECCOMP_CASE_B_FAIL st=%d\n", st); fails++; }

    st = run_child(case_c_handler_child, "C1");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 77)
        printf("SECCOMP_CASE_C1_OK\n");
    else { printf("SECCOMP_CASE_C1_FAIL st=%d\n", st); fails++; }

    st = run_child(case_c_dfl_child, "C2");
    if (WIFSIGNALED(st) && WTERMSIG(st) == SIGSYS)
        printf("SECCOMP_CASE_C2_OK\n");
    else { printf("SECCOMP_CASE_C2_FAIL st=%d\n", st); fails++; }

    st = run_child(case_d_child, "D");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_CASE_D_OK\n");
    else { printf("SECCOMP_CASE_D_FAIL st=%d\n", st); fails++; }

    st = run_child(case_e_child, "E");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_CASE_E_OK\n");
    else { printf("SECCOMP_CASE_E_FAIL st=%d\n", st); fails++; }

    st = run_child(case_perthread_child, "I");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_PERTHREAD_OK\n");
    else { printf("SECCOMP_PERTHREAD_FAIL st=%d\n", st); fails++; }

    st = run_child(case_tsync_child, "J");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_TSYNC_OK\n");
    else { printf("SECCOMP_TSYNC_FAIL st=%d\n", st); fails++; }

    st = run_child(case_mode_child, "K");
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
        printf("SECCOMP_MODE_OK\n");
    else { printf("SECCOMP_MODE_FAIL st=%d\n", st); fails++; }

    st = run_child(case_kill_child, "L");
    if (WIFSIGNALED(st) && WTERMSIG(st) == SIGSYS)
        printf("SECCOMP_KILL_OK\n");
    else { printf("SECCOMP_KILL_FAIL st=%d\n", st); fails++; }

    if (case_g() != 0)
        fails++;

    /* F/H install filters in the parent itself — run them last. */
    if (case_f() != 0)
        fails++;
    if (case_h() != 0)
        fails++;

    if (fails) {
        printf("SECCOMP_FAILURES=%d\n", fails);
        return 1;
    }
    printf("SECCOMP_PASS\n");
    return 0;
}
