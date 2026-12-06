/* gfxtest_probe: run /usr/lib/firefox/gfxtest directly (no parent
 * firefox) with loader diagnostics on, capture its stdout/stderr to
 * COM1, report exit status. Distinguishes missing-library/missing-
 * symbol loader failures from later crashes. Output via /dev/ttyS0. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <sys/wait.h>
#include <signal.h>

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("GFX_START\n");
    fflush(stdout);

    setenv("LD_LIBRARY_PATH", "/usr/lib/firefox:/usr/lib:/lib", 1);
    /* Loader diagnostics go to stderr -> COM1 via dup2 above.
     * libs only: symbols is too verbose over serial (relocations of
     * the GTK stack take >20s of serial output). */
    setenv("LD_DEBUG", "libs", 1);
    setenv("LIBGL_ALWAYS_SOFTWARE", "1", 1);
    setenv("MOZ_ENABLE_WAYLAND", "0", 1);
    setenv("XDG_RUNTIME_DIR", "/tmp", 1);

    pid_t pid = fork();
    if (pid == 0) {
        execl("/usr/lib/firefox/gfxtest", "gfxtest", (char *)NULL);
        printf("GFX_EXEC_FAILED errno=%d\n", errno);
        fflush(stdout);
        _exit(127);
    }
    int st = 0;
    int done = 0;
    for (int i = 0; i < 900 && !done; i++) {
        pid_t w = waitpid(pid, &st, WNOHANG);
        if (w == pid)
            done = 1;
        else
            usleep(100000);
    }
    if (!done) {
        kill(pid, SIGKILL);
        waitpid(pid, &st, 0);
        printf("GFX_RC=timeout-killed\n");
    } else if (WIFEXITED(st)) {
        printf("GFX_RC=exit-%d\n", WEXITSTATUS(st));
    } else if (WIFSIGNALED(st)) {
        printf("GFX_RC=signal-%d\n", WTERMSIG(st));
    } else {
        printf("GFX_RC=other-%d\n", st);
    }
    fflush(stdout);
    return 0;
}
