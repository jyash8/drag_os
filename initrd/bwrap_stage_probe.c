/* bwrap_stage_probe: smoke-exec the staged real bwrap binary.
 *
 * Redirects stdout/stderr to /dev/ttyS0 (test harness reads COM1;
 * guest stdout alone is invisible — AGENTS.md 0a), forks and execs
 * `/usr/bin/bwrap --version` (prints "bubblewrap 0.13.1"), prints
 * BWRAP_STAGE_RC=<exitcode>. Milestone for the bwrap acceptance
 * sub-project (Plan B Task 1). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/wait.h>

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }

    pid_t pid = fork();
    if (pid < 0) {
        printf("BWRAP_STAGE_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    if (pid == 0) {
        execl("/usr/bin/bwrap", "bwrap", "--version", (char *)NULL);
        _exit(127);
    }

    int st = 0;
    if (waitpid(pid, &st, 0) < 0) {
        printf("BWRAP_STAGE_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    int rc = WIFEXITED(st) ? WEXITSTATUS(st) : 128;
    printf("BWRAP_STAGE_RC=%d\n", rc);
    fflush(stdout);
    return rc ? 1 : 0;
}
