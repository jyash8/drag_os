/* ptrace_probe: coverage for the ptrace options/events slice ported
 * from Ferrite: PTRACE_SETOPTIONS validation, PTRACE_GETEVENTMSG,
 * FORK/EXEC/EXIT event stops (wait4 event<<16 encoding),
 * PTRACE_SYSCALL entry/exit stops + PTRACE_GET_SYSCALL_INFO.
 * Prints PTR_<PHASE> PASS/FAIL and PTR_DONE. Raw syscalls throughout. */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define SYS_ptrace 101
#define PTRACE_TRACEME 0
#define PTRACE_CONT 7
#define PTRACE_SYSCALL 24
#define PTRACE_SETOPTIONS 0x4200
#define PTRACE_GETEVENTMSG 0x4201
#define PTRACE_GET_SYSCALL_INFO 0x420e
#define O_TRACESYSGOOD (1u << 0)
#define O_TRACEFORK (1u << 1)
#define O_TRACEEXEC (1u << 4)
#define O_TRACEEXIT (1u << 6)

static int failures;
static void check(const char *name, int ok) {
    printf("PTR_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static long pt(int req, int pid, void *addr, void *data) {
    return syscall(SYS_ptrace, req, pid, addr, data);
}

/* waitpid(-1, WUNTRACED) with EINTR retry; returns pid or -1. */
static int wait_any(int *st) {
    for (;;) {
        int r = waitpid(-1, st, WUNTRACED);
        if (r < 0 && errno == EINTR)
            continue;
        return r;
    }
}

static int ev_of(int st) { return (st >> 16) & 0xFFFF; }
static int sig_of(int st) { return (st >> 8) & 0xFF; }

int main(void) {
    /* ---- SETOPTIONS validation + baseline stop/cont ----------------------- */
    {
        pid_t child = fork();
        if (child == 0) {
            pt(PTRACE_TRACEME, 0, NULL, NULL);
            raise(SIGSTOP);
            _exit(7);
        }
        int st = 0, ok = child > 0;
        int w = ok ? wait_any(&st) : -1;
        ok = ok && w == child && WIFSTOPPED(st);
        errno = 0;
        long bad = pt(PTRACE_SETOPTIONS, child, NULL, (void *)(uintptr_t)0xdead0000u);
        ok = ok && bad == -1 && errno == EINVAL;
        long good = pt(PTRACE_SETOPTIONS, child, NULL,
                       (void *)(uintptr_t)(O_TRACEFORK | O_TRACEEXIT | O_TRACESYSGOOD));
        ok = ok && good == 0;
        unsigned long msg = 0xFFFF;
        long gm = pt(PTRACE_GETEVENTMSG, child, NULL, &msg);
        ok = ok && gm == 0 && msg == 0;
        ok = ok && pt(PTRACE_CONT, child, NULL, NULL) == 0;
        /* O_TRACEEXIT was set above: the child's _exit(7) first stops
           with an EXIT event; plain waitpid(0) would deadlock here. */
        if (ok) {
            w = wait_any(&st);
            ok = w == child && WIFSTOPPED(st) && ev_of(st) == 6;
            unsigned long msg = 0;
            ok = ok && pt(PTRACE_GETEVENTMSG, child, NULL, &msg) == 0 &&
                 msg == ((unsigned long)7 << 8);
            ok = ok && pt(PTRACE_CONT, child, NULL, NULL) == 0;
            w = wait_any(&st);
            ok = ok && w == child && WIFEXITED(st) && WEXITSTATUS(st) == 7;
        }
        check("SETOPTIONS", ok);
    }

    /* ---- FORK + EXIT events ------------------------------------------------ */
    {
        pid_t child = fork();
        if (child == 0) {
            pt(PTRACE_TRACEME, 0, NULL, NULL);
            raise(SIGSTOP);
            pid_t gc = fork();
            if (gc == 0)
                _exit(42);
            int gst = 0;
            if (gc > 0)
                waitpid(gc, &gst, 0);
            _exit(3);
        }
        int st = 0, ok = child > 0;
        int w = ok ? wait_any(&st) : -1; /* initial SIGSTOP */
        ok = ok && w == child && WIFSTOPPED(st);
        ok = ok && pt(PTRACE_SETOPTIONS, child, NULL,
                      (void *)(uintptr_t)(O_TRACEFORK | O_TRACEEXIT)) == 0;
        ok = ok && pt(PTRACE_CONT, child, NULL, NULL) == 0;

        /* Grandchild fork-event stop. */
        int gc_pid = -1;
        if (ok) {
            w = wait_any(&st);
            ok = w > 0 && WIFSTOPPED(st) && sig_of(st) == SIGTRAP && ev_of(st) == 1;
            gc_pid = w;
            unsigned long msg = 0;
            ok = ok && pt(PTRACE_GETEVENTMSG, gc_pid, NULL, &msg) == 0 &&
                 msg == (unsigned long)gc_pid;
            ok = ok && pt(PTRACE_CONT, gc_pid, NULL, NULL) == 0;
        }
        check("FORK_EVENT", ok);

        /* Grandchild exit-event stop (42 << 8), then real exit. */
        int exit_ev = 0;
        if (ok) {
            w = wait_any(&st);
            printf("PTRDBG exitwait w=%d st=%#x ev=%d sig=%d gc=%d\n", w, st,
                   ev_of(st), sig_of(st), gc_pid);
            fflush(stdout);
            ok = w == gc_pid && WIFSTOPPED(st) && ev_of(st) == 6;
            unsigned long msg = 0;
            ok = ok && pt(PTRACE_GETEVENTMSG, gc_pid, NULL, &msg) == 0 &&
                 msg == ((unsigned long)42 << 8);
            exit_ev = ok;
            ok = ok && pt(PTRACE_CONT, gc_pid, NULL, NULL) == 0;
            w = wait_any(&st);
            ok = ok && w == gc_pid && WIFEXITED(st) && WEXITSTATUS(st) == 42;
        }
        check("EXIT_EVENT", exit_ev);

        /* Direct child exit-event (3 << 8), then exit 3. */
        int child_exit_ev = 0;
        if (ok) {
            w = wait_any(&st);
            ok = w == child && WIFSTOPPED(st) && ev_of(st) == 6;
            unsigned long msg = 0;
            ok = ok && pt(PTRACE_GETEVENTMSG, child, NULL, &msg) == 0 &&
                 msg == ((unsigned long)3 << 8);
            child_exit_ev = ok;
            ok = ok && pt(PTRACE_CONT, child, NULL, NULL) == 0;
            w = wait_any(&st);
            ok = ok && w == child && WIFEXITED(st) && WEXITSTATUS(st) == 3;
        }
        check("CHILD_EXIT_EVENT", child_exit_ev);
    }

    /* ---- EXEC event --------------------------------------------------------- */
    {
        pid_t child = fork();
        if (child == 0) {
            pt(PTRACE_TRACEME, 0, NULL, NULL);
            raise(SIGSTOP);
            char *argv[] = { "sh", "-c", "exit 9", NULL };
            char *envp[] = { NULL };
            execve("/bin/sh", argv, envp);
            _exit(127);
        }
        int st = 0, ok = child > 0;
        int w = ok ? wait_any(&st) : -1;
        ok = ok && w == child && WIFSTOPPED(st);
        ok = ok && pt(PTRACE_SETOPTIONS, child, NULL,
                      (void *)(uintptr_t)O_TRACEEXEC) == 0;
        ok = ok && pt(PTRACE_CONT, child, NULL, NULL) == 0;
        if (ok) {
            w = wait_any(&st);
            printf("PTRDBG execwait w=%d st=%#x ev=%d sig=%d child=%d\n", w,
                   st, ev_of(st), sig_of(st), (int)child);
            fflush(stdout);
            ok = w == child && WIFSTOPPED(st) && ev_of(st) == 4;
            ok = ok && pt(PTRACE_CONT, child, NULL, NULL) == 0;
            w = wait_any(&st);
            ok = ok && w == child && WIFEXITED(st) && WEXITSTATUS(st) == 9;
        }
        check("EXEC_EVENT", ok);
    }

    /* ---- SYSCALL_INFO entry/exit ------------------------------------------- */
    {
        pid_t child = fork();
        if (child == 0) {
            pt(PTRACE_TRACEME, 0, NULL, NULL);
            raise(SIGSTOP);
            (void)getpid();
            _exit(5);
        }
        int st = 0, ok = child > 0;
        int w = ok ? wait_any(&st) : -1;
        ok = ok && w == child && WIFSTOPPED(st);
        ok = ok && pt(PTRACE_SETOPTIONS, child, NULL,
                      (void *)(uintptr_t)O_TRACESYSGOOD) == 0;
        int saw_entry = 0, saw_exit = 0, exited = 0;
        if (ok) {
            ok = pt(PTRACE_SYSCALL, child, NULL, NULL) == 0;
            for (int i = 0; i < 200 && ok && !exited; i++) {
                w = wait_any(&st);
                if (w != child) {
                    ok = 0;
                    break;
                }
                if (WIFEXITED(st)) {
                    exited = WEXITSTATUS(st) == 5;
                    break;
                }
                if (!WIFSTOPPED(st)) {
                    ok = 0;
                    break;
                }
                unsigned char buf[88];
                memset(buf, 0, sizeof(buf));
                long r = pt(PTRACE_GET_SYSCALL_INFO, child, NULL, buf);
                if (r < 0) {
                    ok = 0;
                    break;
                }
                unsigned op = buf[0];
                uint64_t nr = 0, retv = 0;
                memcpy(&nr, buf + 24, 8);
                printf("PTRDBG sc i=%d w=%d st=%#x op=%u q=%llu\n", i, w, st,
                       op, (unsigned long long)nr);
                fflush(stdout);
                if (op == 1 && nr == 39)
                    saw_entry = 1;
                if (op == 2) {
                    int64_t rv;
                    memcpy(&rv, buf + 24, 8);
                    retv = (uint64_t)rv;
                    if (retv > 0)
                        saw_exit = 1;
                }
                ok = pt(PTRACE_SYSCALL, child, NULL, NULL) == 0;
            }
        }
        printf("PTRDBG scfinal ok=%d entry=%d exit=%d exited=%d st=%#x\n", ok,
               saw_entry, saw_exit, exited, st);
        fflush(stdout);
        check("SYSCALL_INFO", ok && saw_entry && saw_exit && exited);
    }

    printf("PTR_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
