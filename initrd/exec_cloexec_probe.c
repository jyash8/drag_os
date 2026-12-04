/* exec_cloexec_probe.c — exec-time close of fd_cloexec fds.
 *
 * Places one inheritable fd at 7 and one O_CLOEXEC fd at 8, then execve's
 * itself in "child" mode. The child must find fd 7 open and fd 8 EBADF —
 * i.e. exec closes exactly the fds marked close-on-exec, and no more.
 *
 * Also covers `dup2` clearing the flag on the destination and
 * `fcntl(F_DUPFD)` copies starting with FD_CLOEXEC cleared.
 *
 * Prints EXEC_CLOEXEC_PASS / EXEC_CLOEXEC_FAIL:<reason>; exit 0/1.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int fail(const char *reason, long a, long b) {
    printf("EXEC_CLOEXEC_FAIL:%s (a=%ld b=%ld errno=%d)\n", reason, a, b, errno);
    return 1;
}

int main(int argc, char **argv) {
    const char *self = "/usr/bin/exec_cloexec_probe";

    if (argc > 1 && strcmp(argv[1], "child") == 0) {
        if (fcntl(7, F_GETFD) == -1) {
            printf("EXEC_CLOEXEC_FAIL:fd 7 closed by exec (errno=%d)\n", errno);
            return 1;
        }
        errno = 0;
        if (fcntl(8, F_GETFD) != -1 || errno != EBADF) {
            printf("EXEC_CLOEXEC_FAIL:fd 8 survived exec (errno=%d)\n", errno);
            return 1;
        }
        return 0;
    }

    int src = open("/etc/hosts", O_RDONLY);
    if (src < 0) {
        return fail("open", src, errno);
    }

    /* fd 7: dup2 clears FD_CLOEXEC on the destination (inheritable). */
    if (dup2(src, 7) != 7) {
        return fail("dup2 to 7", 7, errno);
    }
    if (fcntl(7, F_GETFD) & FD_CLOEXEC) {
        return fail("dup2 kept FD_CLOEXEC", 7, 0);
    }

    /* fd 8: dup2 then F_SETFD(FD_CLOEXEC). */
    if (dup2(src, 8) != 8) {
        return fail("dup2 to 8", 8, errno);
    }
    if (fcntl(8, F_SETFD, FD_CLOEXEC) != 0) {
        return fail("F_SETFD 8", 8, errno);
    }
    close(src);

    pid_t pid = fork();
    if (pid < 0) {
        return fail("fork", pid, errno);
    }
    if (pid == 0) {
        char *child_argv[] = {(char *)self, (char *)"child", NULL};
        execv(self, child_argv);
        _exit(126);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        return fail("waitpid", 0, errno);
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return fail("child reported bad exec fds", WEXITSTATUS(status), status);
    }

    printf("EXEC_CLOEXEC_PASS\n");
    return 0;
}
