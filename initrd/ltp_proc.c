/* LTP-derived process lifecycle probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models:
 *   getpid/getppid/gettid  identity invariants across fork & threads
 *   fork01/fork02          COW memory isolation & exit status propagation
 *   wait4/waitpid          WNOHANG, ECHILD, WIFEXITED, WIFSIGNALED
 *   vfork01                parent parks until child execs or exits
 *   clone/clone3           CLONE_VM|CLONE_THREAD thread creation & clone3 EINVAL
 *   setpgid/getpgid/setsid process group & session leader rules (incl. EPERM)
 *   execve                 ENOENT, EACCES, ENOEXEC preserve caller
 *   prctl                  PR_SET_NAME / PR_GET_NAME
 *   exit_group             terminates whole thread group with exit status
 *   getrlimit              RLIMIT_NOFILE, RLIMIT_STACK, invalid resource EINVAL
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <time.h>

#ifndef SYS_clone3
#define SYS_clone3 435
#endif

#ifndef CLONE_CLEAR_SIGHAND
#define CLONE_CLEAR_SIGHAND 0x100000000ULL
#endif

struct ltp_clone_args {
    uint64_t flags;
    uint64_t pidfd;
    uint64_t child_tid;
    uint64_t parent_tid;
    uint64_t exit_signal;
    uint64_t stack;
    uint64_t stack_size;
    uint64_t tls;
    uint64_t set_tid;
    uint64_t set_tid_size;
    uint64_t cgroup;
};

struct thread_state {
    volatile int done;
    pid_t seen_pid;
    pid_t seen_tid;
};

static unsigned char thread_stack[65536] __attribute__((aligned(16)));
static unsigned char exit_group_stack[65536] __attribute__((aligned(16)));

static long ms_since(const struct timespec *t0)
{
    struct timespec t1;

    clock_gettime(CLOCK_MONOTONIC, &t1);
    return (t1.tv_sec - t0->tv_sec) * 1000 +
           (t1.tv_nsec - t0->tv_nsec) / 1000000;
}

static pid_t ltp_gettid(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static int worker_fn(void *arg)
{
    struct thread_state *ts = (struct thread_state *)arg;

    ts->seen_pid = getpid();
    ts->seen_tid = ltp_gettid();
    __sync_synchronize();
    ts->done = 1;
    return 0;
}

static int sleeper_fn(void *arg)
{
    volatile int *started = (volatile int *)arg;

    *started = 1;
    __sync_synchronize();
    for (;;)
        usleep(100000);
    return 0;
}

static int execve_expect_errno(const char *path, int expected_errno)
{
    char *const argv[] = {(char *)path, NULL};
    char *const envp[] = {NULL};
    pid_t pid = fork();
    int sig = 0;

    if (pid < 0)
        return 0;
    if (pid == 0) {
        errno = 0;
        execve(path, argv, envp);
        _exit(errno == expected_errno ? 0 : (errno & 0x7f));
    }
    return ltp_wait_child(pid, &sig) == 0 && sig == 0;
}

static int write_temp_file(const char *path, const char *data, size_t len, mode_t mode)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, mode);

    if (fd < 0)
        return -1;
    if (len > 0 && write(fd, data, len) != (ssize_t)len) {
        close(fd);
        unlink(path);
        return -1;
    }
    close(fd);
    if (chmod(path, mode) != 0) {
        unlink(path);
        return -1;
    }
    return 0;
}

int main(void)
{
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    /* ---- getpid / getppid / gettid ---- */
    {
        pid_t ppid = getpid();
        pid_t my_tid = ltp_gettid();
        pid_t pid;
        int sig = 0;

        ok = ppid > 0 && getppid() > 0 && my_tid == ppid;
        pid = fork();
        if (pid == 0) {
            pid_t cpid = getpid();
            pid_t ctid = ltp_gettid();
            int cok = (cpid != ppid && getppid() == ppid && ctid == cpid);
            _exit(cok ? 0 : 1);
        }
        ok = ok && pid > 0 && ltp_wait_child(pid, &sig) == 0 && sig == 0;
        ltp_check("PROC_GETPID_GETPPID_GETTID", ok);
    }

    /* ---- fork COW memory isolation ---- */
    {
        volatile int cow_var = 0x42;
        pid_t pid = fork();
        int sig = 0;

        if (pid == 0) {
            if (cow_var != 0x42)
                _exit(1);
            cow_var = 0x99;
            _exit(cow_var == 0x99 ? 0 : 2);
        }
        ok = pid > 0 && ltp_wait_child(pid, &sig) == 0 && sig == 0 &&
             cow_var == 0x42;
        ltp_check("PROC_FORK_COW_ISOLATION", ok);
    }

    /* ---- fork exit status propagation ---- */
    {
        pid_t pid = fork();
        int st = 0;

        if (pid == 0)
            _exit(42);
        ok = pid > 0 && wait4(pid, &st, 0, NULL) == pid &&
             WIFEXITED(st) && WEXITSTATUS(st) == 42;
        ltp_check("PROC_FORK_EXIT_STATUS", ok);
    }

    /* ---- wait4 ECHILD when no children exist ---- */
    {
        int st = 0;

        errno = 0;
        ok = wait4(-1, &st, 0, NULL) == -1 && errno == ECHILD;
        ltp_check("PROC_WAIT4_ECHILD", ok);
    }

    /* ---- wait4 WNOHANG & WIFEXITED ---- */
    {
        pid_t pid = fork();
        int st = 0;
        pid_t r_nowait, r_wait;

        if (pid == 0) {
            usleep(300000);
            _exit(5);
        }
        r_nowait = wait4(pid, &st, WNOHANG, NULL);
        r_wait = wait4(pid, &st, 0, NULL);
        ok = pid > 0 && r_nowait == 0 && r_wait == pid &&
             WIFEXITED(st) && WEXITSTATUS(st) == 5;
        ltp_check("PROC_WAIT4_WNOHANG", ok);
    }

    /* ---- wait4 WIFSIGNALED ---- */
    {
        pid_t pid = fork();
        int st = 0;

        if (pid == 0) {
            for (;;)
                usleep(100000);
        }
        usleep(50000);
        ok = pid > 0 && kill(pid, SIGKILL) == 0 &&
             wait4(pid, &st, 0, NULL) == pid &&
             WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL;
        ltp_check("PROC_WAIT4_WIFSIGNALED", ok);
    }

    /* ---- vfork semantics (parent parks until child exits) ---- */
    {
        int p[2] = {-1, -1};
        ok = pipe(p) == 0;
        if (ok) {
            struct timespec t0;
            pid_t pid;
            int st = 0;
            char ch = 0;
            long waited;

            clock_gettime(CLOCK_MONOTONIC, &t0);
            pid = vfork();
            if (pid == 0) {
                char v = 'V';
                usleep(150000);
                (void)write(p[1], &v, 1);
                _exit(7);
            }
            waited = ms_since(&t0);
            close(p[1]);
            ok = pid > 0 && waited >= 80 &&
                 read(p[0], &ch, 1) == 1 && ch == 'V' &&
                 wait4(pid, &st, 0, NULL) == pid &&
                 WIFEXITED(st) && WEXITSTATUS(st) == 7;
            close(p[0]);
        }
        ltp_check("PROC_VFORK_SEMANTICS", ok);
    }

    /* ---- clone CLONE_VM | CLONE_THREAD ---- */
    {
        struct thread_state ts = {0, 0, 0};
        pid_t my_pid = getpid();
        pid_t my_tid = ltp_gettid();
        int ptid = 0, ctid = 0;
        int flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND |
                    CLONE_THREAD | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
        int cpid = clone(worker_fn,
                         thread_stack + sizeof(thread_stack),
                         flags, &ts, &ptid, NULL, &ctid);
        int i;

        ok = cpid > 0;
        if (ok) {
            for (i = 0; i < 200 && !ts.done; i++)
                usleep(10000);
            __sync_synchronize();
            ok = ts.done && ts.seen_pid == my_pid &&
                 ts.seen_tid != my_tid && ts.seen_tid > 0;
        }
        ltp_check("PROC_CLONE_THREAD", ok);
    }

    /* ---- clone3 EINVAL validation ---- */
    {
        struct ltp_clone_args args;
        long r1, r2;
        int e1, e2;

        memset(&args, 0, sizeof(args));
        errno = 0;
        r1 = syscall(SYS_clone3, &args, 8UL);
        e1 = errno;

        memset(&args, 0, sizeof(args));
        args.flags = CLONE_CLEAR_SIGHAND | CLONE_THREAD;
        errno = 0;
        r2 = syscall(SYS_clone3, &args, sizeof(args));
        e2 = errno;

        ok = (r1 == -1 && e1 == EINVAL) && (r2 == -1 && e2 == EINVAL);
        ltp_check("PROC_CLONE3_EINVAL", ok);
    }

    /* ---- setpgid / getpgid / getpgrp ---- */
    {
        pid_t pid = fork();
        int sig = 0;

        if (pid == 0) {
            pid_t self = getpid();
            int cok = 1;

            if (setpgid(0, 0) != 0)
                cok = 0;
            if (getpgid(0) != self || getpgrp() != self)
                cok = 0;
            errno = 0;
            if (setpgid(0, -1) != -1 || errno != EINVAL)
                cok = 0;
            _exit(cok ? 0 : 1);
        }
        ok = pid > 0 && ltp_wait_child(pid, &sig) == 0 && sig == 0;
        ltp_check("PROC_SETPGID_GETPGID", ok);
    }

    /* ---- setsid / getsid ---- */
    {
        pid_t pid_a = fork();
        int sig = 0;

        if (pid_a == 0) {
            pid_t pid_b;
            int sig_b = 0;
            int cok = 1;

            /* Become a pgrp leader so setsid() must fail with EPERM. */
            if (setpgid(0, 0) != 0)
                _exit(2);
            errno = 0;
            if (setsid() != -1 || errno != EPERM)
                _exit(3);

            /* Child B inherits A's pgid (not B's pid), so setsid() must succeed. */
            pid_b = fork();
            if (pid_b < 0)
                _exit(4);
            if (pid_b == 0) {
                pid_t b = getpid();
                pid_t sid = setsid();
                int bok = (sid == b && getsid(0) == b &&
                           getpgid(0) == b && getsid(b) == b);
                _exit(bok ? 0 : 5);
            }
            if (ltp_wait_child(pid_b, &sig_b) != 0 || sig_b != 0)
                cok = 0;
            _exit(cok ? 0 : 6);
        }
        ok = pid_a > 0 && ltp_wait_child(pid_a, &sig) == 0 && sig == 0;
        ltp_check("PROC_SETSID_GETSID", ok);
    }

    /* ---- execve error paths preserving caller ---- */
    ok = execve_expect_errno("/nonexistent_ltp_proc_bin", ENOENT);
    ltp_check("PROC_EXECVE_ENOENT", ok);

    {
        const char *noexec = "/tmp/ltp_proc_noexec";

        ok = write_temp_file(noexec, "hi\n", 3, 0644) == 0 &&
             execve_expect_errno(noexec, EACCES);
        unlink(noexec);
        ltp_check("PROC_EXECVE_EACCES", ok);
    }

    {
        const char *badelf = "/tmp/ltp_proc_badelf";

        ok = write_temp_file(badelf, "not an elf binary\n", 18, 0755) == 0 &&
             execve_expect_errno(badelf, ENOEXEC);
        unlink(badelf);
        ltp_check("PROC_EXECVE_ENOEXEC", ok);
    }

    /* ---- prctl PR_SET_NAME / PR_GET_NAME ---- */
    {
        char name[16];
        int r_set, r_get;

        memset(name, 0, sizeof(name));
        errno = 0;
        r_set = prctl(PR_SET_NAME, "ltp_proc_test", 0, 0, 0);
        errno = 0;
        r_get = prctl(PR_GET_NAME, name, 0, 0, 0);
        ok = r_set == 0 && r_get == 0 && strcmp(name, "ltp_proc_test") == 0;
        ltp_check("PROC_PRCTL_NAME", ok);
    }

    /* ---- exit_group terminates entire thread group ---- */
    {
        pid_t pid = fork();
        int st = 0;

        if (pid == 0) {
            volatile int started = 0;
            int flags = CLONE_VM | CLONE_FS | CLONE_FILES |
                        CLONE_SIGHAND | CLONE_THREAD;
            int tid = clone(sleeper_fn,
                            exit_group_stack + sizeof(exit_group_stack),
                            flags, (void *)&started);
            int i;

            if (tid > 0) {
                for (i = 0; i < 50 && !started; i++)
                    usleep(10000);
            }
            syscall(SYS_exit_group, 37);
            _exit(99);
        }
        ok = pid > 0 && wait4(pid, &st, 0, NULL) == pid &&
             WIFEXITED(st) && WEXITSTATUS(st) == 37;
        ltp_check("PROC_EXIT_GROUP", ok);
    }

    /* ---- getrlimit basic ---- */
    {
        struct rlimit rl_nofile, rl_stack, rl_bad;
        int r1, r2, r3, e3;

        memset(&rl_nofile, 0, sizeof(rl_nofile));
        memset(&rl_stack, 0, sizeof(rl_stack));
        memset(&rl_bad, 0, sizeof(rl_bad));
        r1 = getrlimit(RLIMIT_NOFILE, &rl_nofile);
        r2 = getrlimit(RLIMIT_STACK, &rl_stack);
        errno = 0;
        r3 = getrlimit(9999, &rl_bad);
        e3 = errno;
        ok = r1 == 0 && rl_nofile.rlim_cur > 0 &&
             rl_nofile.rlim_cur <= rl_nofile.rlim_max &&
             r2 == 0 && rl_stack.rlim_cur > 0 &&
             r3 == -1 && e3 == EINVAL;
        ltp_check("PROC_GETRLIMIT_BASIC", ok);
    }

    return ltp_done();
}
