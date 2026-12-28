/* oom_stress_probe: exercise the OOM killer under real memory pressure.
 *
 * The parent stays small and forks one sacrificial child. The child
 * allocates and touches memory until the OOM killer selects it (SIGKILL)
 * or the fault path reports SIGSEGV after triggering the killer. The
 * parent then verifies that the system can still allocate and fork.
 *
 * Output contract (test_runner.rs asserts these):
 *   OOM_STRESS_OK <step>          step passed
 *   OOM_STRESS_FAIL step=<name>   step failed
 *   OOM_STRESS_KILLED pid=<N>     OOM killer killed the child (expected)
 *   OOM_STRESS_DONE failures=<N> killed=<N>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#include <signal.h>

static int failures;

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
    /* Keep it alive: leak intentionally so the VMA/score stays high. */
    static volatile char *sink;
    sink = (volatile char *)p;
    (void)sink;
    return 0;
}

static void child_allocate(void) {
    int steps[] = {64, 128, 256, 512, 1024};
    int nsteps = (int)(sizeof(steps) / sizeof(steps[0]));

    for (int i = 0; i < nsteps; i++) {
        int mb = steps[i];
        if (alloc_and_touch(mb) != 0) {
            _exit(2); /* ENOMEM - OOM killer did not kill us */
        }
        dprintf(1, "OOM_STRESS_CHILD_ALLOC mb=%d\n", mb);
    }
    _exit(0); /* survived all allocations */
}

int main(void) {
    int killed = 0;

    ok("start");

    /* The child is the only process with a large VMA score. The parent
     * keeps its own footprint tiny so the OOM killer selects the child. */
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork_child");
        printf("OOM_STRESS_DONE failures=%d killed=%d\n", failures, killed);
        fflush(stdout);
        return 1;
    }
    if (pid == 0) {
        child_allocate();
        _exit(0);
    }

    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        fail("waitpid_child");
    } else {
        /* Do not touch stdio/heap pages until the victim's exit path has
         * finished tearing down its address space. */
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 100 * 1000 * 1000 };
        syscall(SYS_nanosleep, &ts, NULL);
    }
    if (WIFSIGNALED(status)) {
        int sig = WTERMSIG(status);
        if (sig == SIGKILL) {
            printf("OOM_STRESS_KILLED pid=%d\n", pid);
            fflush(stdout);
            killed = 1;
        } else if (sig == SIGSEGV) {
            /* SIGSEGV from the OOM page-fault path before SIGKILL delivery. */
            printf("OOM_STRESS_KILLED pid=%d (via SIGSEGV)\n", pid);
            fflush(stdout);
            killed = 1;
        } else {
            printf("OOM_STRESS_FAIL child_signal=%d\n", sig);
            fflush(stdout);
            failures++;
        }
    } else if (WIFEXITED(status)) {
        int code = WEXITSTATUS(status);
        if (code == 2) {
            printf("OOM_STRESS_FAIL child_enomem_without_kill\n");
            fflush(stdout);
            failures++;
        } else if (code == 0) {
            printf("OOM_STRESS_FAIL child_survived_all_allocations\n");
            fflush(stdout);
            failures++;
        } else {
            printf("OOM_STRESS_FAIL child_exit=%d\n", code);
            fflush(stdout);
            failures++;
        }
    } else {
        fail("child_abnormal_exit");
    }

    if (!killed) {
        fail("no_oom_kill");
    }

    /* Recovery check: the parent should still be able to allocate and
     * touch memory after the victim was killed and its frames freed. */
    void *p = NULL;
    for (int attempt = 0; attempt < 50; attempt++) {
        p = malloc(16 * 1024 * 1024);
        if (p) {
            for (size_t off = 0; off < 16 * 1024 * 1024; off += 4096)
                ((volatile char *)p)[off] = 1;
            free(p);
            break;
        }
        usleep(20 * 1000);
    }
    check(p != NULL, "post_oom_alloc");

    /* Fork again - process table and VM should still work. */
    pid = fork();
    if (pid == 0) {
        _exit(42);
    }
    if (pid < 0) {
        fail("post_oom_fork");
    } else {
        status = 0;
        waitpid(pid, &status, 0);
        if (WIFEXITED(status) && WEXITSTATUS(status) == 42) {
            ok("post_oom_fork");
        } else {
            fail("post_oom_fork");
        }
    }

    printf("OOM_STRESS_DONE failures=%d killed=%d\n", failures, killed);
    fflush(stdout);
    return failures ? 1 : 0;
}
