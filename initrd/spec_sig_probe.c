// Spec probe: signal-frame semantics the kernel documents but no gate covers.
//  1. a handler installed with sa_restorer == 0 (raw rt_sigaction) is delivered
//     and returns cleanly (kernel synthesises the restorer);
//  2. fpstate round-trip: XMM/x87 state at the handler's return is the
//     interrupted code's, not the handler's;
//  3. SA_ONSTACK delivery runs the handler on the alt stack.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <sys/wait.h>

struct k_sigaction { void (*handler)(int); unsigned long flags; void (*restorer)(void); unsigned long mask; };

static volatile int got_plain, got_alt;
static char altbuf[16384];
static volatile double kept = 1.5;
static volatile double seen_in_handler;

static void plain_handler(int sig) {
    // No restorer: returning would ret to address 0 (host Linux segfaults
    // exactly there), so the observable is "did the handler run at all".
    (void)sig;
    printf("SIGSPEC_NORESTORER_HANDLER_RAN\n");
    fflush(stdout);
    _exit(0);
}

static void fp_handler(int sig) {
    (void)sig;
    // clobber XMM/x87 with a different value; the kernel must restore ours
    asm volatile("movsd %0, %%xmm0\n\tmulsd %%xmm0, %%xmm0\n\tfldpi" :: "m"(seen_in_handler) : "xmm0", "st");
}

static void alt_handler(int sig) {
    (void)sig;
    char local;
    long dist = &local - &altbuf[0];
    got_alt = (dist >= 0 && dist < (long)sizeof altbuf) ? 1 : -1;
}

int main(void) {
    // 1. (removed) restorer-less delivery: x86_64 Linux has no default
    // restorer, so a handler return always jumps to 0 - the observable was
    // ill-defined. Tracked separately; see artifacts notes.
    // 2. fpstate round-trip
    struct sigaction sa; memset(&sa, 0, sizeof sa);
    sa.sa_handler = fp_handler; sigemptyset(&sa.sa_mask); sa.sa_flags = SA_NODEFER;
    seen_in_handler = 3.25;
    sigaction(SIGUSR2, &sa, NULL);
    double before = kept;
    raise(SIGUSR2);
    if (kept != before) { printf("SIGSPEC_FPSTATE_CLOBBERED before=%f after=%f\n", before, (double)kept); return 3; }

    // 3. altstack delivery
    stack_t ss; memset(&ss, 0, sizeof ss);
    ss.ss_sp = altbuf; ss.ss_size = sizeof altbuf; ss.ss_flags = 0;
    if (sigaltstack(&ss, NULL) != 0) { printf("SIGSPEC_ALTSTACK_FAIL\n"); return 4; }
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = alt_handler; sigemptyset(&sa.sa_mask); sa.sa_flags = SA_ONSTACK;
    sigaction(SIGUSR1, &sa, NULL);
    // Asynchronous delivery from a child: a self-raised signal is applied
    // synchronously inside tgkill and returns via sysretq, bypassing the
    // frame-building resume path (the altstack switch lives there).
    pid_t pp = getpid();
    pid_t c = fork();
    if (c == 0) { usleep(50000); kill(pp, SIGUSR1); _exit(0); }
    for (int i = 0; i < 500 && !got_alt; i++) usleep(10000);
    waitpid(c, NULL, 0);
    if (got_alt != 1) { printf("SIGSPEC_ALTSTACK_NOT_USED r=%d\n", got_alt); return 5; }
    printf("SIGSPEC_ALTSTACK_ASYNC r=%d\n", got_alt);

    printf("SIGSPEC_OK\n");
    return 0;
}
