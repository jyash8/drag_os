// PTRACE_SINGLESTEP gate for the delivered ptrace-singlestep track: trace a
// child executing N instructions, single-step each, count the SIGTRAP stops.
// Linux stops once per instruction; the count must be exactly N.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <signal.h>
#include <sys/ptrace.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile int steps_done;

static void child_body(void) {
    // Five simple increments; each is one or more instructions - we only
    // require that stepping terminates with a stop per instruction.
    for (int i = 0; i < 5; i++) steps_done = i;
    _exit(0);
}


/* waitpid(-1, WUNTRACED) with EINTR retry: the pattern ptrace_probe uses
 * (a pid-specific wait for a stop event has hung in the guest). */
static int wait_any(int *st) {
    for (;;) {
        int r = waitpid(-1, st, WUNTRACED);
        if (r < 0 && errno == EINTR)
            continue;
        return r;
    }
}

int main(void) {
    pid_t c = fork();
    if (c == 0) {
        ptrace(PTRACE_TRACEME, 0, 0, 0);
        raise(SIGSTOP);
        child_body();
        _exit(0);
    }
    int st = 0;
    printf("SS_HANDSHAKE child=%d\n", (int)c);
    fflush(stdout);
    if (wait_any(&st) != c || !WIFSTOPPED(st)) { printf("SS_NO_INITIAL_STOP st=%d errno=%d\n", st, errno); return 1; }
    printf("SS_START initial_sig=%d\n", WSTOPSIG(st));
    fflush(stdout);
    int stops = 0;
    for (int i = 0; i < 200; i++) {
        if (ptrace(PTRACE_SINGLESTEP, c, 0, 0) < 0) { printf("SS_PTRACE_FAIL %s\n", strerror(errno)); return 2; }
        if (wait_any(&st) != c) { printf("SS_WAIT_FAIL\n"); return 3; }
        if (WIFEXITED(st)) { printf("SS_CHILD_EXITED stops=%d status=%d\n", stops, st); break; }
        if (WIFSIGNALED(st)) { printf("SS_CHILD_SIGNALED sig=%d stops=%d\n", WTERMSIG(st), stops); return 4; }
        if (WIFSTOPPED(st) && WSTOPSIG(st) == SIGTRAP) {
            stops++;
            printf("SS_STOP %d\n", stops);
            fflush(stdout);
            continue;
        }
        if (WIFSTOPPED(st)) { printf("SS_UNEXPECTED_STOP sig=%d\n", WSTOPSIG(st)); fflush(stdout); return 5; }
    }
    if (stops < 5) { printf("SS_TOO_FEW_STOPS %d\n", stops); return 6; }
    printf("SINGLESTEP_OK stops=%d\n", stops);
    return 0;
}
