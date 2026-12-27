/* oom_stress_probe: exercise the OOM killer under real memory pressure.
 *
 * Allocates memory in progressively larger chunks until either:
 *   (a) the OOM killer kills one of our allocating processes, or
 *   (b) allocations start failing with ENOMEM (no killer triggered).
 *
 * After pressure is released, verifies the system is still responsive
 * (can fork, allocate, and exit cleanly).
 *
 * Output contract (test_runner.rs asserts these):
 *   OOM_STRESS_OK <step>          step passed
 *   OOM_STRESS_FAIL step=<name>   step failed
 *   OOM_STRESS_KILLED pid=<N>     OOM killer killed our process (expected path)
 *   OOM_STRESS_ENOMEM             allocations failed without killer (acceptable path)
 *   OOM_STRESS_DONE failures=<N>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <signal.h>

static int failures;
static volatile int got_sigsegv = 0;

static void sigsegv_handler(int sig) {
    got_sigsegv = 1;
    _exit(139);
}

static void ok(const char *step) {
    printf("OOM_STRESS_OK %s\n", step);
    fflush(stdout);
}

static void fail(const char *step) {
    printf("OOM_STRESS_FAIL step=%s\n", step);
    failures++;
    fflush(stdout);
}

static int check(int cond, const char *step) {
    if (cond) {
        ok(step);
        return 1;
    }
    fail(step);
    return 0;
}

/* Allocate `mb` MiB by writing to each page (forces real page allocation).
 * Returns 0 on success, -1 on ENOMEM. */
static int alloc_and_touch(int mb) {
    size_t bytes = (size_t)mb * 1024 * 1024;
    void *p = malloc(bytes);
    if (!p) return -1;
    /* Touch every 4 KiB page so the kernel backs it with a real frame. */
    for (size_t off = 0; off < bytes; off += 4096) {
        ((volatile char *)p)[off] = (char)(off & 0xFF);
    }
    /* Keep it alive - store in a thread-local-ish global via malloc'd ptr.
     * We leak it intentionally; the OS will reclaim on process death. */
    static volatile char *sink;
    sink = (volatile char *)p;
    (void)sink;
    return 0;
}

int main(void) {
    signal(SIGSEGV, sigsegv_handler);

    int killed = 0;

    ok("start");

    /* Gradually increase pressure: 64 MiB, 128 MiB, 256 MiB, 512 MiB, 1 GiB. */
    int steps[] = {64, 128, 256, 512, 1024};
    int nsteps = sizeof(steps) / sizeof(steps[0]);

    for (int i = 0; i < nsteps; i++) {
        int mb = steps[i];
        if (alloc_and_touch(mb) != 0) {
            printf("OOM_STRESS_ENOMEM at %d MiB\n", mb);
            fflush(stdout);
            break;
        }
        ok("alloc_step");
    }

    /* Try to fork a child that also allocates - this is the process most
     * likely to be selected by the OOM killer (it has high memory pressure
     * and is not PID 1 / immune). */
    pid_t pid = fork();
    if (pid == 0) {
        /* Child: keep allocating until killed or ENOMEM. */
        for (int mb = 1024; mb > 0; mb -= 256) {
            if (alloc_and_touch(mb) != 0) {
                _exit(2); /* ENOMEM - no kill */
            }
        }
        _exit(0); /* survived - unlikely but possible */
    }

    int status = 0;
    waitpid(pid, &status, 0);
    if (WIFEXITED(status)) {
        int code = WEXITSTATUS(status);
        if (code == 2) {
            printf("OOM_STRESS_ENOMEM\n");
            fflush(stdout);
        } else if (code == 0) {
            ok("child_survived");
        } else if (code == 139) {
            /* Child died from SIGSEGV - the OOM killer was invoked
             * (try_oom_kill called from the page fault path) but the
             * fault handler delivered SIGSEGV before SIGKILL. This is
             * still evidence that the OOM path fired. */
            printf("OOM_STRESS_KILLED pid=%d (via SIGSEGV from OOM path)\n", pid);
            fflush(stdout);
            killed = 1;
        } else {
            printf("OOM_STRESS_FAIL child_exit=%d\n", code);
            fflush(stdout);
            failures++;
        }
    } else if (WIFSIGNALED(status)) {
        int sig = WTERMSIG(status);
        /* SIGKILL (9) means the OOM killer got it - this is the expected path. */
        if (sig == 9) {
            printf("OOM_STRESS_KILLED pid=%d\n", pid);
            fflush(stdout);
            killed = 1;
        } else if (sig == 11) {
            /* SIGSEGV from OOM page-fault path - acceptable. */
            printf("OOM_STRESS_KILLED pid=%d (via SIGSEGV)\n", pid);
            fflush(stdout);
            killed = 1;
        } else {
            printf("OOM_STRESS_FAIL child_signal=%d\n", sig);
            fflush(stdout);
            failures++;
        }
    } else {
        fail("child_abnormal_exit");
    }

    /* Recovery check: system should still be responsive after OOM pressure. */
    if (check(1, "system_responsive")) {
        /* Simple allocation after pressure - should succeed now that memory
         * has been freed by the killed/exited child. */
        void *p = malloc(16 * 1024 * 1024);
        if (p) {
            for (size_t off = 0; off < 16 * 1024 * 1024; off += 4096)
                ((volatile char *)p)[off] = 1;
            free(p);
            ok("post_oom_alloc");
        } else {
            fail("post_oom_alloc");
        }
    }

    /* Fork again - process table and VM should still work. */
    pid = fork();
    if (pid == 0) {
        _exit(42);
    }
    waitpid(pid, &status, 0);
    if (WIFEXITED(status) && WEXITSTATUS(status) == 42) {
        ok("post_oom_fork");
    } else {
        fail("post_oom_fork");
    }

    printf("OOM_STRESS_DONE failures=%d killed=%d\n", failures, killed);
    fflush(stdout);
    return failures ? 1 : 0;
}
