/* oom_probe: verify /proc/self/oom_score, oom_score_adj, oom_adj semantics
 * and fork inheritance. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int fail = 0;

static void check(int cond, const char *name) {
    if (cond) {
        printf("OOM_PASS %s\n", name);
    } else {
        printf("OOM_FAIL %s\n", name);
        fail++;
    }
}

static int read_int(const char *path, int *out) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    char buf[64];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return -1;
    buf[n] = '\0';
    *out = atoi(buf);
    return 0;
}

static int write_str(const char *path, const char *val) {
    int fd = open(path, O_WRONLY);
    if (fd < 0) return -1;
    ssize_t n = write(fd, val, strlen(val));
    int e = errno;
    close(fd);
    if (n < 0) {
        errno = e;
        return -1;
    }
    return 0;
}

int main(void) {
    int v = 9999;

    check(read_int("/proc/self/oom_score_adj", &v) == 0 && v == 0, "default_adj_zero");
    check(read_int("/proc/self/oom_score", &v) == 0 && v >= 0 && v <= 1000, "score_range");
    check(read_int("/proc/self/oom_adj", &v) == 0 && v == 0, "default_oom_adj_zero");

    check(write_str("/proc/self/oom_score_adj", "500\n") == 0, "write_adj_500");
    check(read_int("/proc/self/oom_score_adj", &v) == 0 && v == 500, "read_adj_500");
    check(read_int("/proc/self/oom_score", &v) == 0 && v >= 450, "score_reflects_500");

    /* Invalid out-of-range write must fail with EINVAL. */
    errno = 0;
    check(write_str("/proc/self/oom_score_adj", "1500\n") < 0 && errno == EINVAL, "reject_adj_1500");

    /* Fork must inherit oom_score_adj. */
    pid_t pid = fork();
    if (pid == 0) {
        int cv = -1;
        int ok = (read_int("/proc/self/oom_score_adj", &cv) == 0 && cv == 500);
        _exit(ok ? 0 : 1);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "fork_inherits_adj");

    /* Legacy oom_adj write/read. */
    check(write_str("/proc/self/oom_adj", "15\n") == 0, "write_oom_adj_15");
    check(read_int("/proc/self/oom_score_adj", &v) == 0 && v == 1000, "oom_adj_15_maps_1000");

    /* Root can lower back to -1000 (immune). */
    check(write_str("/proc/self/oom_score_adj", "-1000\n") == 0, "write_adj_min");
    check(read_int("/proc/self/oom_score", &v) == 0 && v == 0, "score_zero_when_immune");

    printf("OOM_DONE failures=%d\n", fail);
    return fail ? 1 : 0;
}
