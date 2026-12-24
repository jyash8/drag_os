// Spec probe: documented ABI semantics with no gate yet.
//  1. close_range(CLOEXEC) sets FD_CLOEXEC without closing;
//  2. getcwd after chroot reports the chroot as "/";
//  3. a symlink chain past MAXSYMLINKS fails with ELOOP.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/syscall.h>

#ifndef CLOSE_RANGE_CLOEXEC
#define CLOSE_RANGE_CLOEXEC (1u << 2)
#endif

int main(void) {
    // 1. close_range CLOEXEC
    int a = open("/tmp/spec_a", O_CREAT | O_RDWR, 0600);
    int b = open("/tmp/spec_b", O_CREAT | O_RDWR, 0600);
    if (a < 0 || b < 0) { printf("SPEC_OPEN_FAIL\n"); return 1; }
    if (syscall(SYS_close_range, (unsigned)a, (unsigned)b, CLOSE_RANGE_CLOEXEC) != 0) { printf("SPEC_CLOSE_RANGE_FAIL %s\n", strerror(errno)); return 2; }
    if (fcntl(a, F_GETFD) != FD_CLOEXEC) { printf("SPEC_CLOEXEC_NOT_SET fd=%d fl=%d\n", a, fcntl(a, F_GETFD)); return 3; }
    if (fcntl(b, F_GETFD) != FD_CLOEXEC) { printf("SPEC_CLOEXEC_NOT_SET_B\n"); return 4; }
    if (write(a, "x", 1) != 1) { printf("SPEC_FD_WAS_CLOSED\n"); return 5; }
    close(a); close(b); unlink("/tmp/spec_a"); unlink("/tmp/spec_b");

    // 2. getcwd after chroot
    mkdir("/tmp/specroot", 0755);
    mkdir("/tmp/specroot/sub", 0755);
    char saved[256]; if (!getcwd(saved, sizeof saved)) { printf("SPEC_GETCWD_SAVE_FAIL\n"); return 6; }
    if (chroot("/tmp/specroot") != 0) { printf("SPEC_CHROOT_FAIL %s\n", strerror(errno)); return 7; }
    if (chdir("/") != 0) { printf("SPEC_CHDIR_FAIL\n"); return 8; }
    char cwd[256];
    if (!getcwd(cwd, sizeof cwd)) { printf("SPEC_GETCWD_FAIL %s\n", strerror(errno)); return 9; }
    if (strcmp(cwd, "/") != 0) { printf("SPEC_GETCWD_AFTER_CHROOT_BAD '%s'\n", cwd); return 10; }
    if (chdir("/sub") != 0 || !getcwd(cwd, sizeof cwd) || strcmp(cwd, "/sub") != 0) { printf("SPEC_GETCWD_SUB_BAD '%s'\n", cwd); return 11; }
    if (chroot(".") != 0) { }
    // cannot unchroot; further checks live in the chroot
    // 3. symlink loop ELOOP
    unlink("/loop0");
    if (symlink("/loop1", "/loop0") != 0 || symlink("/loop0", "/loop1") != 0) { printf("SPEC_SYMLINK_FAIL %s\n", strerror(errno)); return 12; }
    errno = 0;
    int fd = open("/loop0", O_RDONLY);
    if (fd >= 0) { close(fd); printf("SPEC_LOOP_OPENED\n"); return 13; }
    if (errno != ELOOP) { printf("SPEC_LOOP_ERRNO_WRONG %d (%s) want ELOOP\n", errno, strerror(errno)); return 14; }

    printf("SPECMISC_OK\n");
    return 0;
}
