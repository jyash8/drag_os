/* wait_status_probe.c — signal-death wait-status encoding.
 *
 *   - a child killed by SIGKILL is WIFSIGNALED with WTERMSIG == SIGKILL
 *   - a child that takes a user-mode SIGSEGV is WIFSIGNALED with WTERMSIG ==
 *     SIGSEGV
 *   - a child that exits with code 137 (exit_group(137)) stays WIFEXITED with
 *     WEXITSTATUS == 137, not WIFSIGNALED/SIGKILL
 *
 * Prints WAIT_STATUS_PASS / WAIT_STATUS_FAIL:<reason>; exit 0/1.
 */
#define _GNU_SOURCE
#include <signal.h>
#include <stdio.h>
#include <time.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int fail(const char *reason, long a, long b) {
    printf("WAIT_STATUS_FAIL:%s (a=%ld b=%ld status=%#lx)\n", reason, a, b, (unsigned long)b);
    return 1;
}

/* Fork `mode` child: 0 = SIGKILL, 1 = SIGSEGV, 2 = exit(137). Returns its
 * wait status, or -1 on a fork/wait error.
 */
static int child_status(int mode) {
    pid_t pid = fork();
    if (pid < 0) {
        return -1;
    }
    if (pid == 0) {
        if (mode == 0) {
            /* Spin in USER mode: this kernel delivers a pending fatal signal
             * only when a timer interrupt lands on a user frame. The bound is
             * not a wait — the parent's SIGKILL must end the loop. */
            for (volatile long i = 0; i < 4000000000L; i++) {
            }
            _exit(126);
        } else if (mode == 1) {
            *(volatile int *)0 = 0x51; /* user-mode SIGSEGV */
        }
        _exit(137);
    }
    if (mode == 0) {
        /* Give the child a moment to reach its spin, then kill it. */
        struct timespec ts = {0, 200000000L};
        nanosleep(&ts, NULL);
        if (kill(pid, SIGKILL) != 0) {
            _exit(101);
        }
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        return -1;
    }
    return status;
}

int main(void) {
    int status;

    /* ── SIGKILL ─────────────────────────────────────────────────────────────── */
    status = child_status(0);
    if (status < 0) {
        return fail("wait SIGKILL child", 0, 0);
    }
    if (!WIFSIGNALED(status) || WTERMSIG(status) != SIGKILL) {
        return fail("SIGKILL not WIFSIGNALED", WIFSIGNALED(status), status);
    }

    /* ── user-mode SIGSEGV ───────────────────────────────────────────────────── */
    status = child_status(1);
    if (status < 0) {
        return fail("wait SIGSEGV child", 0, 0);
    }
    if (!WIFSIGNALED(status) || WTERMSIG(status) != SIGSEGV) {
        return fail("SIGSEGV not WIFSIGNALED", WIFSIGNALED(status), status);
    }

    /* ── exit_group(137) must stay a normal exit ──────────────────────────────── */
    status = child_status(2);
    if (status < 0) {
        return fail("wait exit child", 0, 0);
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 137) {
        return fail("exit(137) not WIFEXITED(137)", WIFEXITED(status), status);
    }
    if (WIFSIGNALED(status)) {
        return fail("exit(137) reported as signal death", WTERMSIG(status), status);
    }

    printf("WAIT_STATUS_PASS\n");
    return 0;
}
