/* cgroup v2 probe: hierarchy at /sys/fs/cgroup, mkdir/rmdir,
 * cgroup.procs moves, /proc/self/cgroup, pids enforcement (fork at
 * limit), memory enforcement (mmap at limit), cpu.weight/max/stat,
 * subtree_control visibility gating, io/cpuset controllers.
 * Output to /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <dirent.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <stdint.h>

static int failures;
static void check(const char *name, int ok) {
    printf("CG_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int read_file(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = 0;
    return (int)n;
}

static int write_file(const char *path, const char *s) {
    int fd = open(path, O_WRONLY);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, s, strlen(s));
    close(fd);
    return n == (ssize_t)strlen(s) ? 0 : -1;
}

static int file_exists(const char *path) {
    struct stat st;
    return stat(path, &st) == 0;
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("CG_START\n");
    fflush(stdout);

    char buf[512];
    struct stat st;

    /* /proc/self/cgroup at hierarchy root. */
    int ok = read_file("/proc/self/cgroup", buf, sizeof(buf)) > 0 &&
             strcmp(buf, "0::/\n") == 0;
    check("PROC_SELF_CGROUP", ok);

    /* Mounted hierarchy: directory listing shows controller files. */
    ok = stat("/sys/fs/cgroup", &st) == 0 && S_ISDIR(st.st_mode);
    int saw_pids = 0, saw_procs = 0, saw_io = 0, saw_cpuset = 0;
    if (ok) {
        DIR *d = opendir("/sys/fs/cgroup");
        ok = d != NULL;
        if (d) {
            struct dirent *e;
            while ((e = readdir(d)) != NULL) {
                if (strcmp(e->d_name, "pids.max") == 0)
                    saw_pids = 1;
                if (strcmp(e->d_name, "cgroup.procs") == 0)
                    saw_procs = 1;
                if (strcmp(e->d_name, "io.max") == 0)
                    saw_io = 1;
                if (strcmp(e->d_name, "cpuset.cpus") == 0)
                    saw_cpuset = 1;
            }
            closedir(d);
        }
    }
    check("MOUNT", ok && saw_pids && saw_procs && saw_io && saw_cpuset);

    /* subtree_control visibility gating: a child's controller files do not
     * exist until the parent root enables that controller. */
    ok = mkdir("/sys/fs/cgroup/vis", 0755) == 0;
    ok = ok && !file_exists("/sys/fs/cgroup/vis/pids.max");
    ok = ok && !file_exists("/sys/fs/cgroup/vis/io.max");
    ok = ok && write_file("/sys/fs/cgroup/cgroup.subtree_control",
                          "+pids +memory +cpu +io +cpuset\n") == 0;
    ok = ok && read_file("/sys/fs/cgroup/cgroup.subtree_control",
                         buf, sizeof(buf)) > 0;
    ok = ok && strstr(buf, "pids") && strstr(buf, "memory") &&
         strstr(buf, "cpu") && strstr(buf, "io") && strstr(buf, "cpuset");
    ok = ok && file_exists("/sys/fs/cgroup/vis/pids.max") &&
         file_exists("/sys/fs/cgroup/vis/io.max") &&
         file_exists("/sys/fs/cgroup/vis/cpuset.cpus");
    ok = ok && rmdir("/sys/fs/cgroup/vis") == 0;
    check("SUBTREE_VISIBILITY", ok);

    /* mkdir + basic controller files. */
    ok = mkdir("/sys/fs/cgroup/testcg", 0755) == 0 &&
         write_file("/sys/fs/cgroup/testcg/pids.max", "16\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/pids.max", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "16\n") == 0;
    check("MKDIR_PIDS_MAX", ok);

    /* subtree_control on an empty cgroup: testcg enables controllers for its
     * child sub; disabling -cpu hides sub/cpu.max again. */
    ok = mkdir("/sys/fs/cgroup/testcg/sub", 0755) == 0 &&
         write_file("/sys/fs/cgroup/testcg/cgroup.subtree_control",
                    "+pids +memory +cpu\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cgroup.subtree_control",
                   buf, sizeof(buf)) > 0 &&
         strstr(buf, "pids") && strstr(buf, "memory") && strstr(buf, "cpu") &&
         file_exists("/sys/fs/cgroup/testcg/sub/pids.max") &&
         file_exists("/sys/fs/cgroup/testcg/sub/cpu.max");
    ok = ok && write_file("/sys/fs/cgroup/testcg/cgroup.subtree_control",
                          "-cpu\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cgroup.subtree_control",
                   buf, sizeof(buf)) > 0 &&
         strstr(buf, "pids") && !strstr(buf, "cpu") &&
         !file_exists("/sys/fs/cgroup/testcg/sub/cpu.max");
    check("SUBTREE_CONTROL", ok);
    ok = rmdir("/sys/fs/cgroup/testcg/sub") == 0;
    check("RMDIR_SUB", ok);

    /* Move self into testcg via cgroup.procs. */
    char pidstr[32];
    snprintf(pidstr, sizeof(pidstr), "%d\n", (int)getpid());
    ok = write_file("/sys/fs/cgroup/testcg/cgroup.procs", pidstr) == 0 &&
         read_file("/sys/fs/cgroup/testcg/cgroup.procs", buf, sizeof(buf)) > 0 &&
         strstr(buf, pidstr) != NULL &&
         read_file("/proc/self/cgroup", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "0::/testcg\n") == 0;
    check("PROCS_MOVE", ok);

    /* pids.current reflects the move. */
    ok = read_file("/sys/fs/cgroup/testcg/pids.current", buf, sizeof(buf)) > 0 &&
         atoi(buf) >= 1;
    check("PIDS_CURRENT", ok);

    /* pids enforcement: max=1 (we are the 1) -> fork -EAGAIN. */
    ok = write_file("/sys/fs/cgroup/testcg/pids.max", "1\n") == 0;
    errno = 0;
    pid_t pid = fork();
    if (pid >= 0) {
        /* Fork unexpectedly succeeded: reap and fail below. */
        int wst;
        waitpid(pid, &wst, 0);
        ok = 0;
    } else {
        ok = ok && errno == EAGAIN;
    }
    ok = ok && write_file("/sys/fs/cgroup/testcg/pids.max", "max\n") == 0;
    pid = fork();
    if (pid == 0)
        _exit(3);
    int wst = 0;
    ok = ok && pid > 0 && waitpid(pid, &wst, 0) == pid && WEXITSTATUS(wst) == 3;
    check("PIDS_ENFORCE", ok);

    /* memory enforcement: max = current + 256K; 1MB mmap -> ENOMEM,
     * 64K mmap ok. */
    ok = read_file("/sys/fs/cgroup/testcg/memory.current", buf, sizeof(buf)) > 0;
    unsigned long long cur = strtoull(buf, NULL, 10);
    char maxstr[64];
    snprintf(maxstr, sizeof(maxstr), "%llu\n", cur + 256 * 1024);
    ok = ok && write_file("/sys/fs/cgroup/testcg/memory.max", maxstr) == 0;
    errno = 0;
    void *m1 = mmap(NULL, 1024 * 1024, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int enomem = (m1 == MAP_FAILED && errno == ENOMEM);
    if (m1 != MAP_FAILED)
        munmap(m1, 1024 * 1024);
    void *m2 = mmap(NULL, 64 * 1024, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int small_ok = m2 != MAP_FAILED;
    if (small_ok)
        munmap(m2, 64 * 1024);
    ok = ok && enomem && small_ok &&
         write_file("/sys/fs/cgroup/testcg/memory.max", "max\n") == 0;
    check("MEMORY_ENFORCE", ok);

    /* cpu.weight / cpu.max roundtrip + cpu.stat shape. */
    ok = write_file("/sys/fs/cgroup/testcg/cpu.weight", "250\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpu.weight", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "250\n") == 0 &&
         write_file("/sys/fs/cgroup/testcg/cpu.max", "50000 100000\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpu.max", buf, sizeof(buf)) > 0 &&
         strncmp(buf, "50000 100000", 12) == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpu.stat", buf, sizeof(buf)) > 0 &&
         strstr(buf, "usage_usec") != NULL &&
         strstr(buf, "nr_periods") != NULL &&
         strstr(buf, "nr_throttled") != NULL &&
         strstr(buf, "throttled_usec") != NULL;
    check("CPU_FILES", ok);

    /* io + cpuset controller files under the enabled subtree. */
    ok = write_file("/sys/fs/cgroup/testcg/io.weight", "250\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/io.weight", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "250\n") == 0 &&
         write_file("/sys/fs/cgroup/testcg/io.max",
                    "8:0 rbps=1048576 wbps=1048576\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/io.max", buf, sizeof(buf)) > 0 &&
         strstr(buf, "rbps=1048576") != NULL &&
         read_file("/sys/fs/cgroup/testcg/io.stat", buf, sizeof(buf)) > 0 &&
         strstr(buf, "8:0") != NULL &&
         write_file("/sys/fs/cgroup/testcg/cpuset.cpus", "0-1\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpuset.cpus", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "0-1\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpuset.cpus.effective", buf, sizeof(buf)) > 0 &&
         buf[0] != 0 &&
         write_file("/sys/fs/cgroup/testcg/cpuset.mems", "0\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpuset.mems", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "0\n") == 0 &&
         read_file("/sys/fs/cgroup/testcg/cpuset.mems.effective", buf, sizeof(buf)) > 0 &&
         strcmp(buf, "0\n") == 0;
    check("IO_CPUSET_FILES", ok);

    /* Move back to root and remove testcg. */
    ok = write_file("/sys/fs/cgroup/cgroup.procs", pidstr) == 0 &&
         rmdir("/sys/fs/cgroup/testcg") == 0;
    errno = 0;
    ok = ok && stat("/sys/fs/cgroup/testcg", &st) != 0 && errno == ENOENT;
    check("RMDIR", ok);

    printf("CG_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
