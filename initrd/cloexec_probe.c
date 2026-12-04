/* cloexec_probe.c — O_CLOEXEC honoring + stale-flag clearing probe.
 *
 *   1. open(2) with O_CLOEXEC: the fd must not survive execve.
 *   2. pipe2(2) with O_CLOEXEC: neither end survives execve.
 *   3. A reused fd slot must carry the *new* fd's O_CLOEXEC flag, never the
 *      previous occupant's.
 *
 * The probe re-executes itself in "child" mode after execve; the child checks
 * (with fcntl F_GETFD) that each fd named on its command line is closed.
 *
 * Prints CLOEXEC_PASS, or CLOEXEC_FAIL:<reason>; exit 0/1.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int fail(const char *reason, long a, long b) {
    printf("CLOEXEC_FAIL:%s (a=%ld b=%ld errno=%d)\n", reason, a, b, errno);
    return 1;
}

static int has_cloexec(int fd) {
    int flags = fcntl(fd, F_GETFD);
    return flags >= 0 && (flags & FD_CLOEXEC) != 0;
}

/* Child mode: each fd listed on the command line must be closed after an
 * execve. Only the probe's own fds are checked: the shell may legitimately
 * pass unrelated inheritable fds to this exec.
 */
static int check_no_inherited(int argc, char **argv) {
    for (int i = 2; i < argc; i++) {
        int fd = atoi(argv[i]);
        errno = 0;
        if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) {
            printf("CLOEXEC_FAIL:fd %d inherited (errno=%d)\n", fd, errno);
            return 1;
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    const char *self = "/usr/bin/cloexec_probe";
    if (argc > 1 && strcmp(argv[1], "child") == 0) {
        return check_no_inherited(argc, argv);
    }

    /* ── 1. O_CLOEXEC on open(2) ─────────────────────────────────────────── */
    int fd = open("/etc/hosts", O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return fail("open O_CLOEXEC", fd, errno);
    }
    if (!has_cloexec(fd)) {
        return fail("open did not set FD_CLOEXEC", fd, 0);
    }

    /* ── 2. O_CLOEXEC on pipe2(2) ─────────────────────────────────────────── */
    int p[2];
    if (pipe2(p, O_CLOEXEC) != 0) {
        return fail("pipe2 O_CLOEXEC", 0, errno);
    }
    if (!has_cloexec(p[0]) || !has_cloexec(p[1])) {
        return fail("pipe2 did not set FD_CLOEXEC", p[0], p[1]);
    }

    /* ── 3. execve closes all three, keeps 0..2 ──────────────────────────────── */
    char fd_s[16], p0_s[16], p1_s[16];
    snprintf(fd_s, sizeof(fd_s), "%d", fd);
    snprintf(p0_s, sizeof(p0_s), "%d", p[0]);
    snprintf(p1_s, sizeof(p1_s), "%d", p[1]);
    pid_t pid = fork();
    if (pid < 0) {
        return fail("fork", pid, errno);
    }
    if (pid == 0) {
        char *child_argv[] = {(char *)self, (char *)"child", fd_s, p0_s, p1_s, NULL};
        execv(self, child_argv);
        _exit(126);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        return fail("waitpid", 0, errno);
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return fail("child saw inherited fd", WEXITSTATUS(status), status);
    }

    /* ── 4. stale flag on a reused slot ─────────────────────────────────────── */
    close(p[0]);
    close(p[1]);

    errno = 0;
    int plain = open("/etc/hosts", O_RDONLY);
    if (plain < 0) {
        return fail("open plain", plain, errno);
    }
    if (has_cloexec(plain)) {
        return fail("plain open has FD_CLOEXEC", plain, 0);
    }
    if (close(plain) != 0) {
        return fail("close plain", plain, errno);
    }
    int reused = open("/etc/hosts", O_RDONLY); /* same slot in this kernel */
    if (reused < 0) {
        return fail("reuse open", reused, errno);
    }
    if (reused != plain) {
        return fail("reuse did not reuse slot", reused, plain);
    }
    if (has_cloexec(reused)) {
        return fail("reused slot kept FD_CLOEXEC", reused, 0);
    }
    if (close(reused) != 0) {
        return fail("close reused", reused, errno);
    }
    int reused_ce = open("/etc/hosts", O_RDONLY | O_CLOEXEC);
    if (reused_ce < 0) {
        return fail("reuse O_CLOEXEC open", reused_ce, errno);
    }
    if (!has_cloexec(reused_ce)) {
        return fail("reused slot lost FD_CLOEXEC", reused_ce, 0);
    }
    if (close(reused_ce) != 0) {
        return fail("close reused_ce", reused_ce, errno);
    }

    /* fd 0/1/2 are preserved across exec: the child printed through stdout. */
    printf("CLOEXEC_PASS\n");
    return 0;
}
