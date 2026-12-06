/* bwrap_accept: real-bubblewrap acceptance probe (Plan B Task 2).
 *
 * Drops to uid 1000 (bwrap's unprivileged path — as root it would skip
 * userns and prove nothing), then execs:
 *   bwrap --unshare-all --die-with-parent --proc /proc --dev /dev
 *     --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib
 *     --ro-bind /lib64 /lib64 --ro-bind /etc /etc
 *     /bin/sh -c 'id; echo PID=$$; head -2 /proc/self/status;
 *                 echo BWRAP_ACCEPT_OK'
 * All output is redirected to /dev/ttyS0 first (harness reads COM1;
 * AGENTS.md 0a). Prints BWRAP_ACCEPT_RC=<bwrap exit code>. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/wait.h>

static const char *inner =
    "id; echo PID=$$; head -2 /proc/self/status; echo BWRAP_ACCEPT_OK";

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }

    if (setgid(1000) != 0 || setuid(1000) != 0) {
        printf("BWRAP_ACCEPT_SETUID_FAIL\n");
        fflush(stdout);
        return 1;
    }

    pid_t pid = fork();
    if (pid < 0) {
        printf("BWRAP_ACCEPT_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    if (pid == 0) {
        execl("/usr/bin/bwrap", "bwrap",
              "--unshare-all",
              "--die-with-parent",
              "--proc", "/proc",
              "--dev", "/dev",
              "--ro-bind", "/usr", "/usr",
              "--ro-bind", "/bin", "/bin",
              "--ro-bind", "/lib", "/lib",
              "--ro-bind", "/lib64", "/lib64",
              "--ro-bind", "/etc", "/etc",
              "/bin/sh", "-c", inner,
              (char *)NULL);
        _exit(127);
    }

    int st = 0;
    if (waitpid(pid, &st, 0) < 0) {
        printf("BWRAP_ACCEPT_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    int rc = WIFEXITED(st) ? WEXITSTATUS(st) : 128;
    printf("BWRAP_ACCEPT_RC=%d\n", rc);
    fflush(stdout);
    return rc ? 1 : 0;
}
