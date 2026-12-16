#define _GNU_SOURCE
/* clone3_probe: discriminate Linux clone3 semantics from DragOS gaps
 * (pidfd ignored, CLEAR_SIGHAND ignored, unknown flags accepted).
 * Raw clone3 (syscall 435) via a naked asm trampoline: a clone3 child
 * on a fresh custom stack cannot "return" through libc syscall(), so
 * the child path lives in asm and jumps straight into the fn.
 * (a) CLONE_THREAD runs fn, parent joins via futex on the tid word.
 * (b) CLONE_PIDFD: *pidfd written; poll(pidfd) readable after exit.
 * (c) CLONE_CLEAR_SIGHAND: SIGUSR1 handler reset in child, child dies
 *     by the default action. NB: Linux clone3 rejects THREAD|CLEAR_
 *     SIGHAND with EINVAL (THREAD requires CLONE_SIGHAND, which CLEAR_
 *     SIGHAND excludes; verified on host), so the THREAD form is tried
 *     first in a sacrificial fork and the process form
 *     (CLONE_VM|CLEAR_SIGHAND) is the fallback; same reset semantics,
 *     observable as signal death via waitpid.
 * (d) unknown flag bit 1<<40 must be -EINVAL.
 * (e) CLONE_PARENT_SETTID / CLONE_CHILD_SETTID tid writes verified.
 * Each sub-check reports independently; exit 1 if any check fails. */
#include <errno.h>
#include <linux/futex.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* Local UAPI definitions (avoid header variance across libcs). */
struct clone_args_u {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal;
    uint64_t stack, stack_size, tls, set_tid, set_tid_size, cgroup;
};
#define C3_VM              0x00000100ULL
#define C3_FS              0x00000200ULL
#define C3_FILES           0x00000400ULL
#define C3_SIGHAND         0x00000800ULL
#define C3_PIDFD           0x00001000ULL
#define C3_THREAD          0x00010000ULL
#define C3_CHILD_CLEARTID  0x00200000ULL
#define C3_PARENT_SETTID   0x00100000ULL
#define C3_CHILD_SETTID    0x01000000ULL
#define C3_CLEAR_SIGHAND   0x100000000ULL

#define STACK_SIZE (128 * 1024)
#define MAGIC_RESULT 0xC3A5

/* Raw syscalls for child threads: no libc (no TLS) on the child path. */
static inline long raw1(long n, long a1)
{
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1)
                     : "rcx", "r11", "memory");
    return ret;
}
static inline long raw3(long n, long a1, long a2, long a3)
{
    long ret;
    __asm__ volatile("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2), "d"(a3)
                     : "rcx", "r11", "memory");
    return ret;
}
static inline long raw4(long n, long a1, long a2, long a3, long a4)
{
    long ret;
    register long r10 __asm__("r10") = a4;
    __asm__ volatile("syscall" : "=a"(ret)
                     : "a"(n), "D"(a1), "S"(a2), "d"(a3), "r"(r10)
                     : "rcx", "r11", "memory");
    return ret;
}

/* clone3_raw(args, fn, arg): parent gets tid or -errno in rax;
 * child calls fn(arg) on the new stack, then exits its thread with
 * the fn return value via SYS_exit. Never returns in the child. */
__attribute__((naked)) static long clone3_raw(struct clone_args_u *args,
                                              int (*fn)(void *), void *arg)
{
    __asm__ volatile(
        "push %rbx\n\t"
        "push %rbp\n\t"
        "push %r12\n\t"
        "push %r13\n\t"
        "mov %rdi, %rbx\n\t"     /* args */
        "mov %rsi, %rbp\n\t"     /* fn */
        "mov %rdx, %r12\n\t"     /* arg */
        "mov %rbx, %rdi\n\t"
        "mov $88, %esi\n\t"      /* sizeof(struct clone_args_u) */
        "mov $435, %eax\n\t"     /* SYS_clone3 */
        "syscall\n\t"
        "test %rax, %rax\n\t"
        "jz 1f\n\t"              /* child */
        "pop %r13\n\t"
        "pop %r12\n\t"
        "pop %rbp\n\t"
        "pop %rbx\n\t"
        "ret\n\t"
        "1:\n\t"
        "and $-16, %rsp\n\t"
        "mov %r12, %rdi\n\t"
        "call *%rbp\n\t"
        "mov %eax, %edi\n\t"
        "mov $60, %eax\n\t"      /* SYS_exit (thread exit) */
        "syscall\n\t"
        "ud2\n\t");
}

static long clone3_call(struct clone_args_u *a, int (*fn)(void *), void *arg)
{
    long r = clone3_raw(a, fn, arg);
    if (r < 0)
        errno = (int)-r;
    return r;
}

static void *child_stack;

static void c3init(struct clone_args_u *a, uint64_t flags)
{
    memset(a, 0, sizeof(*a));
    a->flags = flags;
    /* Thread clones need exit_signal 0; process clones must name the
     * parent-notification signal or the child is not waitable. */
    if (!(flags & C3_THREAD))
        a->exit_signal = SIGCHLD;
    a->stack = (uint64_t)(uintptr_t)child_stack;
    a->stack_size = STACK_SIZE;
}

static void futex_wait_ms(volatile int *addr, int val, int ms)
{
    struct timespec ts = {ms / 1000, (long)(ms % 1000) * 1000000L};
    syscall(SYS_futex, (int *)addr, FUTEX_WAIT, val, &ts);
}
static void futex_wake1(volatile int *addr)
{
    raw4(SYS_futex, (long)(uintptr_t)addr, FUTEX_WAKE, 1, 0);
}

/* Join a thread child on its done word; bounded by deadline_ms. */
static int join_done(volatile int *done, int deadline_ms)
{
    int waited = 0;
    while (!__atomic_load_n(done, __ATOMIC_SEQ_CST) && waited < deadline_ms) {
        futex_wait_ms(done, 0, 200);
        waited += 200;
    }
    return __atomic_load_n(done, __ATOMIC_SEQ_CST) ? 0 : -1;
}

struct shared {
    volatile int tid_word;   /* CLONE_CHILD_SETTID/CLEARTID target */
    volatile int result;
    volatile int done;
    volatile int seen;       /* child_tid value observed by the child */
    volatile int survived;   /* set if a signal-raising child lives */
};

/* (a) basic thread: fn computes and publishes the result. */
static int basic_fn(void *p)
{
    struct shared *s = p;
    __atomic_store_n(&s->result, MAGIC_RESULT, __ATOMIC_SEQ_CST);
    __atomic_store_n(&s->done, 1, __ATOMIC_SEQ_CST);
    futex_wake1(&s->done);
    futex_wake1(&s->tid_word);
    return 0;
}

/* (b)/(d) process child: just an exit code via fn return. */
static int exit42_fn(void *p) { (void)p; return 42; }
static int exit77_fn(void *p) { (void)p; return 77; }

/* (e) settid child: record the child_tid word the kernel wrote. */
static int settid_fn(void *p)
{
    struct shared *s = p;
    int v = __atomic_load_n(&s->tid_word, __ATOMIC_SEQ_CST);
    __atomic_store_n(&s->seen, v, __ATOMIC_SEQ_CST);
    __atomic_store_n(&s->done, 1, __ATOMIC_SEQ_CST);
    futex_wake1(&s->done);
    return 0;
}

/* (c) child body: raise SIGUSR1 at ourselves (raw tgkill). If the
 * pre-clone handler survived, it runs and we live to publish flags;
 * if CLEAR_SIGHAND reset dispositions, the default action kills us
 * before either store happens. */
static volatile int c3_handler_called;
static void on_usr1(int sig) { (void)sig; c3_handler_called = 1; }

static int sighand_fn(void *p)
{
    struct shared *s = p;
    long tid = raw1(SYS_gettid, 0);
    long pid = raw1(SYS_getpid, 0);
    raw3(SYS_tgkill, pid, tid, SIGUSR1);
    __atomic_store_n(&s->seen, c3_handler_called, __ATOMIC_SEQ_CST);
    __atomic_store_n(&s->survived, 1, __ATOMIC_SEQ_CST);
    __atomic_store_n(&s->done, 1, __ATOMIC_SEQ_CST);
    futex_wake1(&s->done);
    return 0;
}

static int check_basic(void)
{
    static struct shared s;
    memset(&s, 0, sizeof(s));
    s.tid_word = -777;
    struct clone_args_u a;
    c3init(&a, C3_VM | C3_THREAD | C3_SIGHAND | C3_CHILD_SETTID |
               C3_CHILD_CLEARTID);
    a.child_tid = (uint64_t)(uintptr_t)&s.tid_word;
    errno = 0;
    long r = clone3_call(&a, basic_fn, &s);
    int e = errno;
    if (r < 0) {
        printf("FAIL C3_BASIC clone3 r=%ld errno=%d\n", r, e);
        fflush(stdout);
        return 1;
    }
    /* Join via futex: wait on the tid word (kernel CLEARTID clears and
     * wakes it at thread exit), with the done word as the cross-check. */
    int waited = 0;
    while (waited < 5000 &&
           !(__atomic_load_n(&s.done, __ATOMIC_SEQ_CST) &&
             __atomic_load_n(&s.tid_word, __ATOMIC_SEQ_CST) == 0)) {
        int tw = __atomic_load_n(&s.tid_word, __ATOMIC_SEQ_CST);
        futex_wait_ms(&s.tid_word, tw, 200);
        if (__atomic_load_n(&s.done, __ATOMIC_SEQ_CST))
            break;
        futex_wait_ms(&s.done, 0, 200);
        waited += 200;
    }
    int done = __atomic_load_n(&s.done, __ATOMIC_SEQ_CST);
    int result = __atomic_load_n(&s.result, __ATOMIC_SEQ_CST);
    int tw = s.tid_word;
    int ok = done && result == MAGIC_RESULT;
    printf("%s C3_BASIC tid=%ld done=%d result=0x%x tid_word=%d\n",
           ok ? "OK" : "FAIL", r, done, result, tw);
    fflush(stdout);
    return ok ? 0 : 1;
}

static int check_pidfd(void)
{
    volatile int pidfd_word = -777;
    struct clone_args_u a;
    c3init(&a, C3_PIDFD);
    a.pidfd = (uint64_t)(uintptr_t)&pidfd_word;
    errno = 0;
    long r = clone3_call(&a, exit42_fn, NULL);
    int e = errno;
    if (r < 0) {
        printf("FAIL C3_PIDFD clone3 r=%ld errno=%d pidfd_word=%d\n",
               r, e, pidfd_word);
        fflush(stdout);
        return 1;
    }
    int st = 0;
    errno = 0;
    pid_t w = waitpid((pid_t)r, &st, 0);
    int werr = errno;
    int fd = pidfd_word;
    int written = (fd >= 0);
    int readable = 0, pr = -99;
    unsigned rev = 0;
    if (written) {
        struct pollfd p = {.fd = fd, .events = POLLIN};
        pr = poll(&p, 1, 2000);
        rev = p.revents;
        readable = (pr > 0 && (p.revents & POLLIN));
    }
    int code_ok = (w == (pid_t)r && WIFEXITED(st) && WEXITSTATUS(st) == 42);
    int ok = written && readable && code_ok;
    printf("%s C3_PIDFD child=%ld pidfd=%d wait=%d werrno=%d status=0x%x poll=%d rev=0x%x\n",
           ok ? "OK" : "FAIL", r, fd, (int)w, werr, st, pr, rev);
    fflush(stdout);
    if (written)
        close(fd);
    return ok ? 0 : 1;
}

/* Runs in a sacrificial fork: returns via _exit codes:
 * 20 = child died by SIGUSR1 default (sighand reset honoured),
 * 10 = child survived / handler ran (CLEAR_SIGHAND ignored),
 * 3  = inconclusive (clone/setup failure). */
static void sighand_sacrifice(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_usr1;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL) != 0)
        _exit(3);
    c3_handler_called = 0;

    static struct shared s;
    memset(&s, 0, sizeof(s));
    s.tid_word = -777;
    s.seen = -1;

    /* Brief-literal THREAD form first. */
    struct clone_args_u a;
    c3init(&a, C3_VM | C3_THREAD | C3_SIGHAND | C3_CLEAR_SIGHAND |
               C3_CHILD_SETTID | C3_CHILD_CLEARTID);
    a.child_tid = (uint64_t)(uintptr_t)&s.tid_word;
    long r = clone3_call(&a, sighand_fn, &s);
    if (r > 0) {
        int waited = 0;
        while (__atomic_load_n(&s.tid_word, __ATOMIC_SEQ_CST) != 0 &&
               waited < 3000) {
            int tw = __atomic_load_n(&s.tid_word, __ATOMIC_SEQ_CST);
            futex_wait_ms(&s.tid_word, tw, 200);
            futex_wait_ms(&s.done, 0, 100);
            waited += 200;
        }
        if (__atomic_load_n(&s.survived, __ATOMIC_SEQ_CST) ||
            __atomic_load_n(&s.seen, __ATOMIC_SEQ_CST) == 1 ||
            c3_handler_called)
            _exit(10);
        if (__atomic_load_n(&s.tid_word, __ATOMIC_SEQ_CST) == 0)
            _exit(20);
        _exit(3);
    }
    if (r != -EINVAL) {
        /* Neither the THREAD form nor a clean rejection: inconclusive
         * unless it is the known Linux EINVAL, which falls through to
         * the process form below. */
        if (errno != EINVAL)
            _exit(3);
    }

    /* Process form: CLONE_VM|CLEAR_SIGHAND, death observable by waitpid. */
    memset(&s, 0, sizeof(s));
    s.seen = -1;
    struct clone_args_u b;
    c3init(&b, C3_VM | C3_CLEAR_SIGHAND);
    long r2 = clone3_call(&b, sighand_fn, &s);
    if (r2 < 0)
        _exit(3);
    int st = 0;
    pid_t w = waitpid((pid_t)r2, &st, 0);
    if (w == (pid_t)r2 && WIFSIGNALED(st) && WTERMSIG(st) == SIGUSR1)
        _exit(20);
    _exit(10);
}

static int check_clear_sighand(void)
{
    pid_t p = fork();
    if (p == 0)
        sighand_sacrifice();
    if (p < 0) {
        printf("FAIL C3_CLEAR fork errno=%d\n", errno);
        fflush(stdout);
        return 1;
    }
    int st = 0;
    pid_t w = waitpid(p, &st, 0);
    int ok = 0;
    const char *how = "?";
    if (WIFEXITED(st) && WEXITSTATUS(st) == 20) {
        ok = 1;
        how = "sigdeath";
    } else if (WIFSIGNALED(st) && WTERMSIG(st) == SIGUSR1) {
        ok = 1;
        how = "parent-sigdeath";
    } else if (WIFEXITED(st) && WEXITSTATUS(st) == 10) {
        how = "survived";
    } else {
        how = "inconclusive";
    }
    printf("%s C3_CLEAR wait=%d status=0x%x how=%s\n",
           ok ? "OK" : "FAIL", (int)w, st, how);
    fflush(stdout);
    return ok ? 0 : 1;
}

static int check_unknown_flag(void)
{
    struct clone_args_u a;
    c3init(&a, 1ULL << 40);
    errno = 0;
    long r = clone3_call(&a, exit77_fn, NULL);
    int e = errno;
    if (r == -EINVAL) {
        printf("OK C3_UNKNOWN_FLAG r=%ld errno=%d\n", r, e);
        fflush(stdout);
        return 0;
    }
    int st = -1;
    if (r > 0) {
        /* Wrongly accepted: reap the spawned child, then report. */
        waitpid((pid_t)r, &st, 0);
    }
    printf("FAIL C3_UNKNOWN_FLAG r=%ld errno=%d status=0x%x\n", r, e, st);
    fflush(stdout);
    return 1;
}

static int check_settid(void)
{
    static struct shared s;
    memset(&s, 0, sizeof(s));
    s.tid_word = -777;
    s.seen = -888;
    volatile int ptid_word = -777;
    struct clone_args_u a;
    c3init(&a, C3_VM | C3_THREAD | C3_SIGHAND | C3_PARENT_SETTID |
               C3_CHILD_SETTID);
    a.parent_tid = (uint64_t)(uintptr_t)&ptid_word;
    a.child_tid = (uint64_t)(uintptr_t)&s.tid_word;
    errno = 0;
    long r = clone3_call(&a, settid_fn, &s);
    int e = errno;
    if (r < 0) {
        printf("FAIL C3_SETTID clone3 r=%ld errno=%d ptid=%d ctid=%d seen=%d\n",
               r, e, ptid_word, s.tid_word, s.seen);
        fflush(stdout);
        return 1;
    }
    int joined = join_done(&s.done, 5000);
    int ptid = ptid_word;
    int seen = __atomic_load_n(&s.seen, __ATOMIC_SEQ_CST);
    int ok = joined == 0 && ptid == (int)r && seen == (int)r;
    printf("%s C3_SETTID tid=%ld ptid=%d seen=%d joined=%d\n",
           ok ? "OK" : "FAIL", r, ptid, seen, joined);
    fflush(stdout);
    return ok ? 0 : 1;
}

int main(void)
{
    alarm(30); /* backstop only; every check is internally bounded */
    child_stack = mmap(NULL, STACK_SIZE, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (child_stack == MAP_FAILED) {
        printf("FAIL C3_STACK errno=%d\n", errno);
        fflush(stdout);
        return 1;
    }

    int fails = 0;
    fails += check_basic();
    fails += check_pidfd();
    fails += check_clear_sighand();
    fails += check_unknown_flag();
    fails += check_settid();

    if (fails == 0) {
        printf("CLONE3_OK\n");
        fflush(stdout);
        return 0;
    }
    printf("CLONE3_FAIL fails=%d\n", fails);
    fflush(stdout);
    return 1;
}
