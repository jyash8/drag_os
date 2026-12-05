// PID 1 protection + reaping probe (sub-project 1, Task 1: red test).
//
// Cases (each prints PID1_CASE<n>_OK, or PID1_CASE<n>_FAIL + diagnostic and
// the binary exits 1 on the first failure; PID1_PASS + exit 0 only if all
// pass):
//   1. prctl(PR_SET/GET_CHILD_SUBREAPER) round-trip.
//   2. Subreaper adoption of an orphaned grandchild.
//   3. SIGCHLD == SIG_IGN auto-reap (no zombies, wait4 -> ECHILD).
//   4. PID 1 survival: SIGKILL/SIGTERM to init are dropped in-namespace.
//   5. Ancestor-ns signals to a pidns init: SIGTERM delivered to an installed
//      handler; handler-less init drops SIGTERM but ancestor SIGKILL works.
//   6. Pidns-init death tears down the rest of the namespace.
//
// All waits are bounded (poll loops with deadlines + alarm(20) watchdog).
// NOTE: on a kernel without these features case 1 already fails (prctl
// EINVAL) and the probe exits before reaching the later cases.
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef PR_SET_CHILD_SUBREAPER
#define PR_SET_CHILD_SUBREAPER 36
#endif
#ifndef PR_GET_CHILD_SUBREAPER
#define PR_GET_CHILD_SUBREAPER 37
#endif
#ifndef CLONE_NEWPID
#define CLONE_NEWPID 0x20000000
#endif
#ifndef SYS_clone
#define SYS_clone 56
#endif

#define CASE_OK(n) do { printf("PID1_CASE%d_OK\n", (n)); fflush(stdout); } while (0)
#define CASE_FAIL(n, ...) do { \
    printf("PID1_CASE%d_FAIL: ", (n)); \
    printf(__VA_ARGS__); \
    printf("\n"); \
    fflush(stdout); \
    return -1; \
} while (0)

static long long now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void sleep_ms(long ms)
{
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
        // resume with the remaining time left in ts
    }
}

static int write_all(int fd, const char *buf, size_t len)
{
    while (len > 0) {
        ssize_t n = write(fd, buf, len);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        buf += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

/* Read exactly len bytes within timeout_ms. Returns 0 on success. */
static int read_exact_timeout(int fd, char *buf, size_t len, long timeout_ms)
{
    long long deadline = now_ms() + timeout_ms;
    size_t got = 0;
    while (got < len) {
        long long remain = deadline - now_ms();
        if (remain <= 0)
            return -1;
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int pr = poll(&pfd, 1, (int)remain);
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (pr == 0)
            return -1;
        ssize_t n = read(fd, buf + got, len - got);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            return -1; /* EOF */
        got += (size_t)n;
    }
    return 0;
}

/* Read one '\n'-terminated line (returned includes the newline stripped is
 * left in buf NUL-terminated) within timeout_ms. Returns 0 on success. */
static int read_line_timeout(int fd, char *buf, size_t cap, long timeout_ms)
{
    long long deadline = now_ms() + timeout_ms;
    size_t got = 0;
    while (got + 1 < cap) {
        long long remain = deadline - now_ms();
        if (remain <= 0)
            return -1;
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int pr = poll(&pfd, 1, (int)remain);
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (pr == 0)
            return -1;
        char c;
        ssize_t n = read(fd, &c, 1);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            break; /* EOF: return what we have */
        if (c == '\n')
            break;
        buf[got++] = c;
    }
    buf[got] = '\0';
    return got > 0 ? 0 : -1;
}

/* Poll wait4(pid, WNOHANG) until pid is reaped or timeout. 0 on reap. */
static int wait_pid_timeout(pid_t pid, int *status, long timeout_ms)
{
    long long deadline = now_ms() + timeout_ms;
    for (;;) {
        errno = 0;
        pid_t r = wait4(pid, status, WNOHANG, NULL);
        if (r == pid)
            return 0;
        if (r < 0 && errno != EINTR)
            return -1;
        if (now_ms() >= deadline)
            return -1;
        sleep_ms(10);
    }
}

/* clone(2) a child in a new PID namespace via the raw syscall with a NULL
 * stack (fork semantics: the child resumes here with its own copied
 * address space). Avoids the glibc clone() fn/stack calling convention.
 * Returns the child's pid in the caller's namespace, 0 in the child
 * (which is pid 1 of the new namespace), -1 on error. */
static pid_t clone_newpid(void)
{
    return (pid_t)syscall(SYS_clone, (unsigned long)(SIGCHLD | CLONE_NEWPID),
                           0UL, 0UL, 0UL, 0UL);
}

/* Case 1: prctl GET returns 0 initially; SET 1; GET returns 1. */
static int case1(void)
{
    int val = -99;
    errno = 0;
    long r = prctl(PR_GET_CHILD_SUBREAPER, (unsigned long)&val, 0, 0, 0);
    if (r != 0)
        CASE_FAIL(1, "prctl GET initial ret=%ld errno=%d (%s)",
                  r, errno, strerror(errno));
    if (val != 0)
        CASE_FAIL(1, "prctl GET initial val=%d want 0", val);

    errno = 0;
    r = prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    if (r != 0)
        CASE_FAIL(1, "prctl SET 1 ret=%ld errno=%d (%s)",
                  r, errno, strerror(errno));

    val = -99;
    errno = 0;
    r = prctl(PR_GET_CHILD_SUBREAPER, (unsigned long)&val, 0, 0, 0);
    if (r != 0)
        CASE_FAIL(1, "prctl GET after SET ret=%ld errno=%d (%s)",
                  r, errno, strerror(errno));
    if (val != 1)
        CASE_FAIL(1, "prctl GET after SET val=%d want 1", val);

    CASE_OK(1);
    return 0;
}

/* Case 2: subreaper adoption.
 * Probe (subreaper, case 1) forks middle; middle forks leaf; leaf signals
 * readiness, middle exits; only then does leaf report its getppid() (so
 * the value is read after adoption). ppid must be the probe's pid. The
 * probe then SIGKILLs leaf and reaps it with wait4(-1). */
static int case2(void)
{
    int ready[2], go[2], ppid_pipe[2];
    if (pipe(ready) != 0 || pipe(go) != 0 || pipe(ppid_pipe) != 0)
        CASE_FAIL(2, "pipe errno=%d (%s)", errno, strerror(errno));
    fflush(stdout);

    pid_t middle = fork();
    if (middle < 0)
        CASE_FAIL(2, "fork middle errno=%d (%s)", errno, strerror(errno));
    if (middle == 0) {
        /* middle: fork leaf, wait for its readiness, then exit. */
        if (fork() == 0) {
            /* leaf */
            close(ready[0]);
            char c = 'R';
            if (write_all(ready[1], &c, 1) != 0)
                _exit(90);
            close(ready[1]);
            if (read_exact_timeout(go[0], &c, 1, 10000) != 0)
                _exit(91);
            char buf[64];
            int len = snprintf(buf, sizeof(buf), "%ld %ld\n",
                               (long)getpid(), (long)getppid());
            if (len <= 0 || write_all(ppid_pipe[1], buf, (size_t)len) != 0)
                _exit(92);
            for (;;)
                pause();
        }
        /* middle: drop the leaf's ends (now only leaf's copies remain),
         * keep ready[0] to await leaf readiness. */
        close(ready[1]); close(go[0]); close(go[1]);
        close(ppid_pipe[0]); close(ppid_pipe[1]);
        char c;
        if (read_exact_timeout(ready[0], &c, 1, 10000) != 0)
            _exit(93);
        _exit(0);
    }

    /* probe */
    close(ready[1]); close(go[0]); close(ppid_pipe[1]);
    int st = 0;
    if (wait_pid_timeout(middle, &st, 5000) != 0 || !WIFEXITED(st) ||
        WEXITSTATUS(st) != 0)
        CASE_FAIL(2, "middle not exited 0 st=%d errno=%d", st, errno);
    close(ready[0]);

    char c = 'G';
    if (write_all(go[1], &c, 1) != 0)
        CASE_FAIL(2, "write go errno=%d (%s)", errno, strerror(errno));
    close(go[1]);

    char line[64];
    if (read_line_timeout(ppid_pipe[0], line, sizeof(line), 5000) != 0)
        CASE_FAIL(2, "read leaf ppid timed out errno=%d", errno);
    close(ppid_pipe[0]);

    long leaf_pid = -1, leaf_ppid = -1;
    if (sscanf(line, "%ld %ld", &leaf_pid, &leaf_ppid) != 2)
        CASE_FAIL(2, "parse leaf report '%s'", line);
    if (leaf_ppid != (long)getpid()) {
        if (leaf_pid > 0)
            kill((pid_t)leaf_pid, SIGKILL);
        CASE_FAIL(2, "leaf ppid=%ld want probe pid=%ld (leaf=%ld)",
                  leaf_ppid, (long)getpid(), leaf_pid);
    }

    if (kill((pid_t)leaf_pid, SIGKILL) != 0)
        CASE_FAIL(2, "kill leaf %ld errno=%d (%s)", leaf_pid, errno,
                  strerror(errno));

    /* Reap leaf with wait4(-1), bounded. */
    int reaped = 0;
    long long deadline = now_ms() + 5000;
    while (now_ms() < deadline && !reaped) {
        errno = 0;
        pid_t r = wait4(-1, &st, WNOHANG, NULL);
        if (r == (pid_t)leaf_pid) {
            reaped = 1;
            if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL)
                CASE_FAIL(2, "leaf st=%d want killed by SIGKILL", st);
        } else if (r < 0 && errno != EINTR && errno != ECHILD) {
            CASE_FAIL(2, "wait4(-1) errno=%d (%s)", errno, strerror(errno));
        } else {
            sleep_ms(10);
        }
    }
    if (!reaped)
        CASE_FAIL(2, "leaf %ld not reaped within 5s", leaf_pid);

    CASE_OK(2);
    return 0;
}

/* Case 3: SIG_IGN auto-reap. */
static int case3(void)
{
    if (signal(SIGCHLD, SIG_IGN) == SIG_ERR)
        CASE_FAIL(3, "signal(SIGCHLD,SIG_IGN) errno=%d (%s)", errno,
                  strerror(errno));

    pid_t last = -1;
    for (int i = 0; i < 20; i++) {
        pid_t pid = fork();
        if (pid < 0) {
            int e = errno;
            signal(SIGCHLD, SIG_DFL);
            CASE_FAIL(3, "fork #%d errno=%d (%s)", i, e, strerror(e));
        }
        if (pid == 0)
            _exit(33);
        last = pid;
    }

    sleep_ms(1000);

    int st = 0;
    errno = 0;
    pid_t r = wait4(-1, &st, WNOHANG, NULL);
    int e = errno;
    if (r != -1 || e != ECHILD) {
        signal(SIGCHLD, SIG_DFL);
        CASE_FAIL(3, "wait4 want -1/ECHILD(%d) got ret=%ld errno=%d st=%d",
                  ECHILD, (long)r, e, st);
    }

    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld", (long)last);
    errno = 0;
    if (access(path, F_OK) == 0) {
        signal(SIGCHLD, SIG_DFL);
        CASE_FAIL(3, "%s still exists for auto-reaped child %ld",
                  path, (long)last);
    }

    signal(SIGCHLD, SIG_DFL); /* restore default disposition */
    CASE_OK(3);
    return 0;
}

static volatile sig_atomic_t chld_seen;
static void chld_handler(int sig)
{
    (void)sig;
    chld_seen = 1;
}

/* Case 3b: SA_NOCLDWAIT auto-reap. Handler installed with
 * SA_NOCLDWAIT: child is auto-reaped (wait4 -> ECHILD, /proc gone)
 * but SIGCHLD is still delivered to the handler. */
static int case3b(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = chld_handler;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = SA_NOCLDWAIT;
    if (sigaction(SIGCHLD, &sa, NULL) != 0)
        CASE_FAIL(3, "sigaction NOCLDWAIT errno=%d (%s)", errno,
                  strerror(errno));

    chld_seen = 0;
    pid_t pid = fork();
    if (pid < 0)
        CASE_FAIL(3, "fork errno=%d (%s)", errno, strerror(errno));
    if (pid == 0)
        _exit(44);

    /* Poll for the handler (auto-reap queues SIGCHLD after removal). */
    long deadline = now_ms() + 5000;
    while (!chld_seen && now_ms() < deadline)
        sleep_ms(10);
    if (!chld_seen) {
        signal(SIGCHLD, SIG_DFL);
        CASE_FAIL(3, "SIGCHLD handler never ran (SA_NOCLDWAIT delivery)");
    }

    int st = 0;
    errno = 0;
    pid_t r = wait4(-1, &st, WNOHANG, NULL);
    int e = errno;
    if (r != -1 || e != ECHILD) {
        signal(SIGCHLD, SIG_DFL);
        CASE_FAIL(3, "wait4 want -1/ECHILD(%d) got ret=%ld errno=%d st=%d",
                  ECHILD, (long)r, e, st);
    }

    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld", (long)pid);
    errno = 0;
    if (access(path, F_OK) == 0) {
        signal(SIGCHLD, SIG_DFL);
        CASE_FAIL(3, "%s still exists for NOCLDWAIT child %ld",
                  path, (long)pid);
    }

    signal(SIGCHLD, SIG_DFL);
    printf("PID1_CASE3B_OK\n");
    return 0;
}

/* Case 4: PID-1 survival. kill(1, SIGKILL) and kill(1, SIGTERM) both
 * return 0, and PID 1 is still alive afterwards. (On a kernel without
 * init protection the SIGKILL kills the test shell -- the expected red.) */
static int case4(void)
{
    errno = 0;
    int r1 = kill(1, SIGKILL);
    if (r1 != 0)
        CASE_FAIL(4, "kill(1,SIGKILL) ret=%d errno=%d (%s)", r1, errno,
                  strerror(errno));
    errno = 0;
    int r2 = kill(1, SIGTERM);
    if (r2 != 0)
        CASE_FAIL(4, "kill(1,SIGTERM) ret=%d errno=%d (%s)", r2, errno,
                  strerror(errno));
    errno = 0;
    int r3 = kill(1, 0);
    if (r3 != 0)
        CASE_FAIL(4, "kill(1,0) after signals ret=%d errno=%d (%s) "
                  "(init dead?)", r3, errno, strerror(errno));

    CASE_OK(4);
    return 0;
}

static volatile sig_atomic_t term_seen;
static void term_handler(int sig)
{
    (void)sig;
    term_seen = 1;
}

/* Case 5a: ancestor-ns SIGTERM delivered to a pidns init that has a
 * handler installed; the handler path exits 42.
 * Case 5b: handler-less pidns init drops ancestor SIGTERM, ancestor
 * SIGKILL works, wait4 reports killed by SIGKILL within 5 s. */
static int case5(void)
{
    /* 5a */
    {
        int ready[2];
        if (pipe(ready) != 0)
            CASE_FAIL(5, "pipe errno=%d (%s)", errno, strerror(errno));
        fflush(stdout);
        errno = 0;
        pid_t pid = clone_newpid();
        if (pid < 0)
            CASE_FAIL(5, "clone NEWPID (5a) errno=%d (%s)", errno,
                      strerror(errno));
        if (pid == 0) {
            close(ready[0]);
            struct sigaction sa;
            memset(&sa, 0, sizeof(sa));
            sa.sa_handler = term_handler;
            sigemptyset(&sa.sa_mask);
            sa.sa_flags = 0;
            if (sigaction(SIGTERM, &sa, NULL) != 0)
                _exit(80);
            char c = 'R';
            if (write_all(ready[1], &c, 1) != 0)
                _exit(81);
            close(ready[1]);
            while (!term_seen)
                pause();
            _exit(42);
        }
        close(ready[1]);
        char c;
        if (read_exact_timeout(ready[0], &c, 1, 5000) != 0)
            CASE_FAIL(5, "5a readiness timed out errno=%d", errno);
        close(ready[0]);

        errno = 0;
        if (kill(pid, SIGTERM) != 0)
            CASE_FAIL(5, "5a kill(%ld,SIGTERM) errno=%d (%s)",
                      (long)pid, errno, strerror(errno));
        int st = 0;
        if (wait_pid_timeout(pid, &st, 5000) != 0)
            CASE_FAIL(5, "5a child %ld not reaped within 5s of SIGTERM",
                      (long)pid);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 42)
            CASE_FAIL(5, "5a st=%d want exited 42 (handler ran)", st);
    }

    /* 5b */
    {
        int ready[2];
        if (pipe(ready) != 0)
            CASE_FAIL(5, "pipe errno=%d (%s)", errno, strerror(errno));
        fflush(stdout);
        errno = 0;
        pid_t pid = clone_newpid();
        if (pid < 0)
            CASE_FAIL(5, "clone NEWPID (5b) errno=%d (%s)", errno,
                      strerror(errno));
        if (pid == 0) {
            close(ready[0]);
            signal(SIGTERM, SIG_DFL); /* no handler installed */
            char c = 'R';
            if (write_all(ready[1], &c, 1) != 0)
                _exit(82);
            close(ready[1]);
            for (;;)
                pause();
        }
        close(ready[1]);
        char c;
        if (read_exact_timeout(ready[0], &c, 1, 5000) != 0)
            CASE_FAIL(5, "5b readiness timed out errno=%d", errno);
        close(ready[0]);

        errno = 0;
        if (kill(pid, SIGTERM) != 0)
            CASE_FAIL(5, "5b kill(%ld,SIGTERM) errno=%d (%s)",
                      (long)pid, errno, strerror(errno));
        sleep_ms(200); /* give the (to-be-dropped) SIGTERM its chance */
        errno = 0;
        if (kill(pid, SIGKILL) != 0) {
            int e = errno;
            kill(pid, SIGKILL);
            CASE_FAIL(5, "5b kill(%ld,SIGKILL) errno=%d (%s) "
                      "(killed by the SIGTERM?)", (long)pid, e, strerror(e));
        }
        int st = 0;
        if (wait_pid_timeout(pid, &st, 5000) != 0)
            CASE_FAIL(5, "5b child %ld not reaped within 5s of SIGKILL",
                      (long)pid);
        if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL)
            CASE_FAIL(5, "5b st=%d want killed by SIGKILL", st);
    }

    CASE_OK(5);
    return 0;
}

/* Scan /proc (caller's namespace view) for a process whose ppid is
 * parent_global. Returns its pid in the caller's namespace, or -1. */
static pid_t find_child_of(pid_t parent_global)
{
    DIR *d = opendir("/proc");
    if (!d)
        return -1;
    struct dirent *de;
    pid_t found = -1;
    while ((de = readdir(d)) != NULL) {
        if (de->d_name[0] < '0' || de->d_name[0] > '9')
            continue;
        char path[64];
        snprintf(path, sizeof(path), "/proc/%s/stat", de->d_name);
        int fd = open(path, O_RDONLY);
        if (fd < 0)
            continue;
        char buf[512];
        ssize_t n = read(fd, buf, sizeof(buf) - 1);
        close(fd);
        if (n <= 0)
            continue;
        buf[n] = '\0';
        long pid_long = strtol(buf, NULL, 10);
        char *rp = strrchr(buf, ')');
        if (!rp)
            continue;
        char state;
        long ppid_long = -1;
        if (sscanf(rp + 1, " %c %ld", &state, &ppid_long) != 2)
            continue;
        if (ppid_long == (long)parent_global &&
            pid_long != (long)parent_global && pid_long > 0) {
            found = (pid_t)pid_long;
            break;
        }
    }
    closedir(d);
    return found;
}

/* Case 6: pidns-init death teardown. The NEWpid child (ns init) forks a
 * sleeper grandchild; the probe learns the grandchild's global pid by
 * scanning /proc for a child of the init, then lets the init exit
 * normally. The grandchild must be SIGKILLed by teardown and reaped
 * (by the global init / test shell, or by us if adopted here):
 * kill(grandchild, 0) must reach ESRCH within 5 s. A zombie existing
 * briefly (kill returns 0) is tolerated. */
static int case6(void)
{
    int ready[2], die[2];
    if (pipe(ready) != 0 || pipe(die) != 0)
        CASE_FAIL(6, "pipe errno=%d (%s)", errno, strerror(errno));
    fflush(stdout);

    errno = 0;
    pid_t init_pid = clone_newpid();
    if (init_pid < 0)
        CASE_FAIL(6, "clone NEWPID errno=%d (%s)", errno, strerror(errno));
    if (init_pid == 0) {
        /* ns init */
        close(ready[0]);
        close(die[1]);
        pid_t gc = fork();
        if (gc < 0)
            _exit(70);
        if (gc == 0) {
            /* sleeper grandchild */
            close(die[0]);
            char c = 'R';
            if (write_all(ready[1], &c, 1) != 0)
                _exit(71);
            close(ready[1]);
            for (;;)
                pause();
        }
        close(ready[1]);
        char c;
        if (read_exact_timeout(die[0], &c, 1, 10000) != 0)
            _exit(72);
        _exit(0);
    }

    /* probe (ancestor namespace) */
    close(ready[1]);
    close(die[0]);
    char c;
    if (read_exact_timeout(ready[0], &c, 1, 5000) != 0)
        CASE_FAIL(6, "grandchild readiness timed out errno=%d", errno);
    close(ready[0]);

    pid_t gc_global = -1;
    long long deadline = now_ms() + 5000;
    while (now_ms() < deadline) {
        gc_global = find_child_of(init_pid);
        if (gc_global > 0)
            break;
        sleep_ms(10);
    }
    if (gc_global <= 0)
        CASE_FAIL(6, "no /proc child of ns-init %ld found within 5s",
                  (long)init_pid);

    c = 'D';
    if (write_all(die[1], &c, 1) != 0)
        CASE_FAIL(6, "write die errno=%d (%s)", errno, strerror(errno));
    close(die[1]);

    int st = 0;
    if (wait_pid_timeout(init_pid, &st, 5000) != 0)
        CASE_FAIL(6, "ns-init %ld not reaped within 5s of exit",
                  (long)init_pid);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
        CASE_FAIL(6, "ns-init st=%d want exited 0", st);

    int last_errno = 0;
    int gone = 0;
    deadline = now_ms() + 5000;
    while (now_ms() < deadline) {
        /* Opportunistically reap an adopted zombie if it landed on us. */
        int dst;
        (void)wait4(-1, &dst, WNOHANG, NULL);
        errno = 0;
        if (kill(gc_global, 0) != 0) {
            last_errno = errno;
            if (errno == ESRCH) {
                gone = 1;
                break;
            }
        } else {
            last_errno = 0;
        }
        sleep_ms(10);
    }
    if (!gone)
        CASE_FAIL(6, "grandchild %ld still present after ns-init death "
                  "(last kill errno=%d)", (long)gc_global, last_errno);

    CASE_OK(6);
    return 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    alarm(20); /* watchdog: bounded waits above should never reach this */

    if (case1() != 0)
        return 1;
    if (case2() != 0)
        return 1;
    if (case3() != 0)
        return 1;
    if (case3b() != 0)
        return 1;
    if (case4() != 0)
        return 1;
    if (case5() != 0)
        return 1;
    if (case6() != 0)
        return 1;

    printf("PID1_PASS\n");
    return 0;
}
