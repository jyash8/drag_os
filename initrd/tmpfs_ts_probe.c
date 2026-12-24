// tmpfs timestamp gate: a write must bump mtime (and ctime), truncate must
// bump mtime again, atime must NOT change on write. FINAL verdict on the
// delivered tmpfs-ts track, which no worker could run.
#define _GNU_SOURCE
#include <stdio.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <string.h>
#include <errno.h>

static int newer(const struct timespec *a, const struct timespec *b) {
    return a->tv_sec > b->tv_sec || (a->tv_sec == b->tv_sec && a->tv_nsec > b->tv_nsec);
}

int main(void) {
    const char *p = "/tmp/ts_probe_file";
    unlink(p);
    int fd = open(p, O_CREAT | O_RDWR, 0644);
    if (fd < 0) { printf("TS_OPEN_FAIL %s\n", strerror(errno)); return 1; }
    struct stat st0;
    if (fstat(fd, &st0)) { printf("TS_FSTAT0_FAIL\n"); return 2; }
    usleep(2000);
    if (write(fd, "abc", 3) != 3) { printf("TS_WRITE_FAIL\n"); return 3; }
    struct stat st1;
    if (fstat(fd, &st1)) { printf("TS_FSTAT1_FAIL\n"); return 4; }
    if (!newer(&st1.st_mtim, &st0.st_mtim)) { printf("TS_MTIME_NOT_BUMPED\n"); return 5; }
    if (!newer(&st1.st_ctim, &st0.st_ctim) && st1.st_ctim.tv_sec == st0.st_ctim.tv_sec
        && st1.st_ctim.tv_nsec == st0.st_ctim.tv_nsec) { printf("TS_CTIME_NOT_BUMPED\n"); return 6; }
    if (st1.st_atim.tv_sec != st0.st_atim.tv_sec) { printf("TS_ATIME_CHANGED_ON_WRITE\n"); return 7; }
    usleep(2000);
    if (truncate(p, 1)) { printf("TS_TRUNC_FAIL\n"); return 8; }
    struct stat st2;
    if (stat(p, &st2)) { printf("TS_STAT2_FAIL\n"); return 9; }
    if (!newer(&st2.st_mtim, &st1.st_mtim)) { printf("TS_TRUNC_MTIME_NOT_BUMPED\n"); return 10; }
    close(fd); unlink(p);
    printf("TMPFS_TS_OK\n");
    return 0;
}
