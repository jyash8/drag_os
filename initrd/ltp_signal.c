/* LTP-derived signal probe -- ORIGINAL code modelling LTP semantics.
 *
 * Covers signal behavior implemented by DragOS:
 *   sigaction01   install, query, SIG_IGN, SIG_DFL, SIGKILL/SIGSTOP EINVAL
 *   sigprocmask01 block, pending delivery, unblock; KILL/STOP unblockable
 *   kill/tgkill   self tgkill, child kill, tgkill sig=0 EINVAL
 *   sigsuspend01  atomic mask swap, EINTR return, original mask restored
 *   sigaltstack01 ENOMEM on undersized stack, SA_ONSTACK delivery, disable
 *   sigaction SA_RESTART vs plain EINTR on blocking pipe read
 *   SA_NOCLDWAIT  custom handler + SA_NOCLDWAIT & SIG_IGN auto-reap (ECHILD)
 *   SIGPIPE       write to closed pipe delivers SIGPIPE and returns EPIPE
 *   signalfd01    nonblocking EAGAIN, blocked signal dequeue via signalfd
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <signal.h>
#include <stdint.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/types.h>

static volatile sig_atomic_t g_usr1_count;
static volatile sig_atomic_t g_usr2_count;
static volatile sig_atomic_t g_chld_count;
static volatile sig_atomic_t g_pipe_count;
static volatile uintptr_t g_handler_sp;

static unsigned char g_altstack[65536];

static void handle_usr1(int sig)
{
    int local = 0;

    (void)sig;
    g_usr1_count++;
    g_handler_sp = (uintptr_t)&local;
}

static void handle_usr2(int sig)
{
    (void)sig;
    g_usr2_count++;
}

static void handle_chld(int sig)
{
    (void)sig;
    g_chld_count++;
}

static void handle_pipe(int sig)
{
    (void)sig;
    g_pipe_count++;
}

static int install_handler(int sig, void (*fn)(int), int flags,
                           struct sigaction *old)
{
    struct sigaction sa;

    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = fn;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = flags;
    return sigaction(sig, &sa, old);
}

static pid_t my_tid(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static int my_tgkill(pid_t tgid, pid_t tid, int sig)
{
    return (int)syscall(SYS_tgkill, tgid, tid, sig);
}

int main(void)
{
    struct sigaction old;
    sigset_t set, prev, pending, empty;
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every wait below is bounded */

    /* ---- sigaction: install, query, SIG_IGN, SIG_DFL, KILL/STOP ---- */
    g_usr1_count = 0;
    errno = 0;
    ok = install_handler(SIGUSR1, handle_usr1, 0, &old) == 0 &&
         old.sa_handler == SIG_DFL;
    if (ok) {
        memset(&old, 0, sizeof(old));
        ok = sigaction(SIGUSR1, NULL, &old) == 0 &&
             old.sa_handler == handle_usr1;
    }
    if (ok) {
        memset(&old, 0, sizeof(old));
        ok = install_handler(SIGUSR1, SIG_IGN, 0, &old) == 0 &&
             old.sa_handler == handle_usr1;
    }
    if (ok) {
        ok = kill(getpid(), SIGUSR1) == 0;
        usleep(50000);
        ok = ok && g_usr1_count == 0;
    }
    if (ok) {
        memset(&old, 0, sizeof(old));
        ok = install_handler(SIGUSR1, SIG_DFL, 0, &old) == 0 &&
             old.sa_handler == SIG_IGN;
    }
    if (ok) {
        struct sigaction bad;

        memset(&bad, 0, sizeof(bad));
        bad.sa_handler = handle_usr1;
        errno = 0;
        ok = sigaction(SIGKILL, &bad, NULL) == -1 && errno == EINVAL;
        errno = 0;
        ok = ok && sigaction(SIGSTOP, &bad, NULL) == -1 && errno == EINVAL;
    }
    ltp_check("SIGACTION_INSTALL_RESET", ok);

    /* ---- sigprocmask: block, pending, unblock ---- */
    g_usr1_count = 0;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigemptyset(&pending);
    errno = 0;
    ok = install_handler(SIGUSR1, handle_usr1, 0, NULL) == 0 &&
         sigprocmask(SIG_BLOCK, &set, &prev) == 0 &&
         kill(getpid(), SIGUSR1) == 0 &&
         g_usr1_count == 0 &&
         sigpending(&pending) == 0 &&
         sigismember(&pending, SIGUSR1) == 1 &&
         sigprocmask(SIG_UNBLOCK, &set, NULL) == 0 &&
         g_usr1_count == 1;
    if (ok) {
        sigemptyset(&pending);
        ok = sigpending(&pending) == 0 &&
             sigismember(&pending, SIGUSR1) == 0;
    }
    ltp_check("SIGPROCMASK_PENDING_UNBLOCK", ok);

    /* ---- sigprocmask: SIGKILL/SIGSTOP are silently ignored ---- */
    sigemptyset(&set);
    sigaddset(&set, SIGKILL);
    sigaddset(&set, SIGSTOP);
    sigemptyset(&prev);
    errno = 0;
    ok = sigprocmask(SIG_BLOCK, &set, NULL) == 0 &&
         sigprocmask(SIG_SETMASK, NULL, &prev) == 0 &&
         sigismember(&prev, SIGKILL) == 0 &&
         sigismember(&prev, SIGSTOP) == 0;
    ltp_check("SIGPROCMASK_KILL_STOP_UNBLOCKABLE", ok);

    /* ---- kill / tgkill: self and child ---- */
    g_usr1_count = 0;
    errno = 0;
    ok = install_handler(SIGUSR1, handle_usr1, 0, NULL) == 0 &&
         my_tgkill(getpid(), my_tid(), SIGUSR1) == 0 &&
         g_usr1_count == 1;
    if (ok) {
        /* DragOS sys_tgkill rejects sig < 1 with EINVAL. */
        errno = 0;
        ok = my_tgkill(getpid(), my_tid(), 0) == -1 && errno == EINVAL;
    }
    if (ok) {
        pid_t pid = fork();
        int sig = 0;

        if (pid == 0) {
            for (;;)
                pause();
        }
        usleep(100000);
        ok = pid > 0 && kill(pid, SIGTERM) == 0 &&
             ltp_wait_child(pid, &sig) == -1 && sig == SIGTERM;
    }
    ltp_check("KILL_TGKILL_SELF_CHILD", ok);

    /* ---- sigsuspend: atomic mask swap & restore ---- */
    g_usr1_count = 0;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigemptyset(&empty);
    ok = install_handler(SIGUSR1, handle_usr1, 0, NULL) == 0 &&
         sigprocmask(SIG_BLOCK, &set, NULL) == 0;
    if (ok) {
        pid_t pid = fork();
        int sig = 0;
        sigset_t after;

        if (pid == 0) {
            usleep(150000);
            _exit(kill(getppid(), SIGUSR1) == 0 ? 0 : 1);
        }
        errno = 0;
        ok = pid > 0 &&
             sigsuspend(&empty) == -1 && errno == EINTR &&
             g_usr1_count == 1;
        sigemptyset(&after);
        ok = ok &&
             sigprocmask(SIG_SETMASK, NULL, &after) == 0 &&
             sigismember(&after, SIGUSR1) == 1 &&
             ltp_wait_child(pid, &sig) == 0;
        sigprocmask(SIG_UNBLOCK, &set, NULL);
    }
    ltp_check("SIGSUSPEND_ATOMIC_SWAP", ok);

    /* ---- sigaltstack: ENOMEM, SA_ONSTACK, disable ---- */
    {
        stack_t tiny, ss;
        uintptr_t lo = (uintptr_t)g_altstack;
        uintptr_t hi = lo + sizeof(g_altstack);

        memset(&tiny, 0, sizeof(tiny));
        tiny.ss_sp = g_altstack;
        tiny.ss_size = 512;
        tiny.ss_flags = 0;
        errno = 0;
        ok = sigaltstack(&tiny, NULL) == -1 && errno == ENOMEM;

        memset(&ss, 0, sizeof(ss));
        ss.ss_sp = g_altstack;
        ss.ss_size = sizeof(g_altstack);
        ss.ss_flags = 0;
        g_usr1_count = 0;
        g_handler_sp = 0;
        errno = 0;
        ok = ok &&
             sigaltstack(&ss, NULL) == 0 &&
             install_handler(SIGUSR1, handle_usr1, SA_ONSTACK, NULL) == 0 &&
             kill(getpid(), SIGUSR1) == 0 &&
             g_usr1_count == 1 &&
             g_handler_sp >= lo && g_handler_sp < hi;

        memset(&ss, 0, sizeof(ss));
        ss.ss_flags = SS_DISABLE;
        ok = ok && sigaltstack(&ss, NULL) == 0;
        install_handler(SIGUSR1, SIG_DFL, 0, NULL);
    }
    ltp_check("SIGALTSTACK_ONSTACK", ok);

    /* ---- SA_RESTART vs EINTR on blocking pipe read ---- */
    {
        int p[2] = {-1, -1};
        char c = 0;
        pid_t pid;
        int sig = 0;

        ok = pipe(p) == 0 &&
             install_handler(SIGUSR1, handle_usr1, 0, NULL) == 0;
        if (ok) {
            g_usr1_count = 0;
            pid = fork();
            if (pid == 0) {
                close(p[0]);
                usleep(150000);
                _exit(kill(getppid(), SIGUSR1) == 0 ? 0 : 1);
            }
            errno = 0;
            ok = pid > 0 &&
                 read(p[0], &c, 1) == -1 && errno == EINTR &&
                 g_usr1_count == 1 &&
                 ltp_wait_child(pid, &sig) == 0;
        }
        if (ok) {
            ok = install_handler(SIGUSR1, handle_usr1, SA_RESTART, NULL) == 0;
            g_usr1_count = 0;
            pid = fork();
            if (pid == 0) {
                close(p[0]);
                usleep(150000);
                if (kill(getppid(), SIGUSR1) != 0)
                    _exit(1);
                usleep(150000);
                _exit(write(p[1], "R", 1) == 1 ? 0 : 2);
            }
            errno = 0;
            ok = ok && pid > 0 &&
                 read(p[0], &c, 1) == 1 && c == 'R' &&
                 g_usr1_count == 1 &&
                 ltp_wait_child(pid, &sig) == 0;
        }
        if (p[0] >= 0)
            close(p[0]);
        if (p[1] >= 0)
            close(p[1]);
        install_handler(SIGUSR1, SIG_DFL, 0, NULL);
    }
    ltp_check("SA_RESTART_VS_EINTR", ok);

    /* ---- SA_NOCLDWAIT and SIG_IGN auto-reap ---- */
    g_chld_count = 0;
    errno = 0;
    ok = install_handler(SIGCHLD, handle_chld, SA_NOCLDWAIT, NULL) == 0;
    if (ok) {
        pid_t pid = fork();
        int st = 0;

        if (pid == 0)
            _exit(0);
        usleep(250000);
        errno = 0;
        ok = pid > 0 &&
             g_chld_count >= 1 &&
             waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD;
    }
    if (ok) {
        pid_t pid;
        int st = 0;

        ok = install_handler(SIGCHLD, SIG_IGN, 0, NULL) == 0;
        pid = fork();
        if (pid == 0)
            _exit(0);
        usleep(250000);
        errno = 0;
        ok = ok && pid > 0 &&
             waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD;
    }
    install_handler(SIGCHLD, SIG_DFL, 0, NULL);
    ltp_check("SA_NOCLDWAIT_SIGCHLD", ok);

    /* ---- SIGPIPE on closed pipe read end ---- */
    {
        int p[2] = {-1, -1};

        g_pipe_count = 0;
        errno = 0;
        ok = pipe(p) == 0 &&
             install_handler(SIGPIPE, handle_pipe, 0, NULL) == 0;
        if (ok) {
            close(p[0]);
            p[0] = -1;
            errno = 0;
            ok = write(p[1], "x", 1) == -1 && errno == EPIPE &&
                 g_pipe_count == 1;
        }
        if (p[0] >= 0)
            close(p[0]);
        if (p[1] >= 0)
            close(p[1]);
        install_handler(SIGPIPE, SIG_DFL, 0, NULL);
    }
    ltp_check("SIGPIPE_CLOSED_PIPE", ok);

    /* ---- signalfd: EAGAIN when empty, dequeue blocked SIGUSR2 ---- */
    {
        int sfd = -1;
        struct signalfd_siginfo si;

        g_usr2_count = 0;
        sigemptyset(&set);
        sigaddset(&set, SIGUSR2);
        errno = 0;
        ok = install_handler(SIGUSR2, handle_usr2, 0, NULL) == 0 &&
             sigprocmask(SIG_BLOCK, &set, NULL) == 0;
        if (ok) {
            sfd = signalfd(-1, &set, SFD_NONBLOCK | SFD_CLOEXEC);
            ok = sfd >= 0;
        }
        if (ok) {
            errno = 0;
            ok = read(sfd, &si, sizeof(si)) == -1 && errno == EAGAIN;
        }
        if (ok) {
            memset(&si, 0, sizeof(si));
            ok = kill(getpid(), SIGUSR2) == 0 &&
                 read(sfd, &si, sizeof(si)) == (ssize_t)sizeof(si) &&
                 si.ssi_signo == SIGUSR2;
        }
        if (sfd >= 0)
            close(sfd);
        /* Drain pending SIGUSR2 safely via handler before resetting. */
        sigprocmask(SIG_UNBLOCK, &set, NULL);
        install_handler(SIGUSR2, SIG_DFL, 0, NULL);
    }
    ltp_check("SIGNALFD_READ", ok);

    return ltp_done();
}
