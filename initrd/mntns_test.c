#define _GNU_SOURCE
#include <stdio.h>
#include <fcntl.h>
#include <unistd.h>
#include <string.h>
#include <errno.h>
#include <dirent.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>

#ifndef MOUNT_ATTR_RDONLY
#define MOUNT_ATTR_RDONLY 0x00000001
#endif

#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif

static int failures;

static void check(const char *name, int ok) {
    printf("MNTNS_TEST_%s %s\n", name, ok ? "OK" : "FAIL");
    if (!ok) failures++;
}

int main(void) {
    /* Per AGENTS.md §0a: redirect stdout/stderr to /dev/ttyS0 (COM1 serial)
     * so the test harness can read our output. */
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        close(sfd);
    }

    printf("MNTNS_TEST_START\n");

    /* ---- Test 1: readlink /proc/self/ns/mnt ----
     * Format must be "mnt:[<id>]" where id is a number. */
    char linkbuf[64] = {0};
    ssize_t n = readlink("/proc/self/ns/mnt", linkbuf, sizeof(linkbuf) - 1);
    check("READLINK_SELF_MNT", n > 0 && n < (ssize_t)sizeof(linkbuf) - 1);
    if (n > 0) {
        linkbuf[n] = '\0';
        printf("MNTNS_TEST_SELF_MNT_LINK=%s\n", linkbuf);
        check("SELF_MNT_FORMAT", strncmp(linkbuf, "mnt:[", 5) == 0);
        // Check it ends with "]"
        size_t len = strlen(linkbuf);
        check("SELF_MNT_END_BRACKET", len > 5 && linkbuf[len - 1] == ']');
    }

    /* ---- Test 2: open /proc/self/ns/mnt returns valid fd ---- */
    int mnt_fd = open("/proc/self/ns/mnt", O_RDONLY);
    check("OPEN_SELF_MNT", mnt_fd >= 0);

    /* ---- Test 3: list /proc/self/ns directory contains mnt/user/pid/net ---- */
    DIR *d = opendir("/proc/self/ns");
    check("OPEN_NS_DIR", d != NULL);
    if (d) {
        int found_mnt = 0, found_user = 0, found_pid = 0, found_net = 0;
        struct dirent *de;
        while ((de = readdir(d)) != NULL) {
            if (strcmp(de->d_name, "mnt") == 0) found_mnt = 1;
            if (strcmp(de->d_name, "user") == 0) found_user = 1;
            if (strcmp(de->d_name, "pid") == 0) found_pid = 1;
            if (strcmp(de->d_name, "net") == 0) found_net = 1;
        }
        closedir(d);
        check("NS_DIR_HAS_MNT", found_mnt);
        check("NS_DIR_HAS_USER", found_user);
        check("NS_DIR_HAS_PID", found_pid);
        check("NS_DIR_HAS_NET", found_net);
    }

    /* ---- Test 3b: readlink /proc/self/ns/{user,pid,net} ---- */
    {
        const char *names[] = {"user", "pid", "net"};
        // The harness asserts upper-case check names; the path components stay
        // lower-case.
        const char *labels[] = {"USER", "PID", "NET"};
        const char *prefixes[] = {"user:[", "pid:[", "net:["};
        for (int i = 0; i < 3; i++) {
            char path[64];
            snprintf(path, sizeof(path), "/proc/self/ns/%s", names[i]);
            char lb[64] = {0};
            ssize_t nn = readlink(path, lb, sizeof(lb) - 1);
            char checkname[32];
            snprintf(checkname, sizeof(checkname), "READLINK_SELF_%s", labels[i]);
            check(checkname, nn > 0 && nn < (ssize_t)sizeof(lb) - 1);
            if (nn > 0) {
                lb[nn] = '\0';
                printf("MNTNS_TEST_SELF_%s_LINK=%s\n", names[i], lb);
                char fmtname[32];
                snprintf(fmtname, sizeof(fmtname), "SELF_%s_FORMAT", labels[i]);
                check(fmtname, strncmp(lb, prefixes[i], strlen(prefixes[i])) == 0);
                size_t len = strlen(lb);
                char endname[32];
                snprintf(endname, sizeof(endname), "SELF_%s_END_BRACKET", labels[i]);
                check(endname, len > 2 && lb[len - 1] == ']');
            }
        }
    }

    /* ---- Test 4: unshare(CLONE_NEWNS) creates a new mount namespace ---- */
    char linkbuf2[64] = {0};
    check("UNSHARE_NEWNS", unshare(CLONE_NEWNS) == 0);
    n = readlink("/proc/self/ns/mnt", linkbuf2, sizeof(linkbuf2) - 1);
    check("READLINK_AFTER_UNSHARE", n > 0);
    if (n > 0) {
        linkbuf2[n] = '\0';
        check("MNTNS_CHANGED_AFTER_UNSHARE", strcmp(linkbuf, linkbuf2) != 0);
        printf("MNTNS_TEST_NEW_MNT_LINK=%s\n", linkbuf2);
    }

    /* ---- Test 5: mount tmpfs in the new namespace ---- */
    check("MOUNT_TMPFS_NEWNS", mount("tmpfs", "/mntns_test", "tmpfs", 0, "") == 0);
    check("MKDIR_MNTNS", mkdir("/mntns_test/sub", 0755) == 0 || errno == EEXIST);

    /* ---- Test 6: setns back to original mount namespace ---- */
    check("SETNS_BACK", setns(mnt_fd, CLONE_NEWNS) == 0);
    if (mnt_fd >= 0) close(mnt_fd);

    char linkbuf3[64] = {0};
    n = readlink("/proc/self/ns/mnt", linkbuf3, sizeof(linkbuf3) - 1);
    check("READLINK_AFTER_SETNS", n > 0);
    if (n > 0) {
        linkbuf3[n] = '\0';
        check("MNTNS_RESTORED_AFTER_SETNS", strcmp(linkbuf, linkbuf3) == 0);
        printf("MNTNS_TEST_RESTORED_MNT_LINK=%s\n", linkbuf3);
    }

    /* ---- Mount isolation: mounts made in the switched namespace must not
     * pollute the original namespace. /mntns_test was tmpfs-mounted in the
     * new namespace; after setns back, it must not be visible. */
    int iso_fd = open("/mntns_test/sub", O_RDONLY);
    check("ISOLATION_AFTER_SETNS", iso_fd < 0 && errno == ENOENT);
    if (iso_fd >= 0) close(iso_fd);

    /* ---- Test 6b: setns into user/pid/net namespaces ---- */
    {
        const char *names[] = {"user", "pid", "net"};
        const char *labels[] = {"USER", "PID", "NET"};
        const int types[] = {CLONE_NEWUSER, CLONE_NEWPID, CLONE_NEWNET};
        for (int i = 0; i < 3; i++) {
            char path[64];
            snprintf(path, sizeof(path), "/proc/self/ns/%s", names[i]);
            int ns_fd = open(path, O_RDONLY);
            char checkname[32];
            snprintf(checkname, sizeof(checkname), "OPEN_SELF_%s", labels[i]);
            check(checkname, ns_fd >= 0);
            if (ns_fd >= 0) {
                long rc = setns(ns_fd, types[i]);
                snprintf(checkname, sizeof(checkname), "SETNS_%s", labels[i]);
                check(checkname, rc == 0);
                close(ns_fd);
            }
        }
    }

    /* ---- Test 6c: setns nstype validation ---- */
    {
        // Mismatched nstype: open /proc/self/ns/user, pass CLONE_NEWPID → EINVAL
        int user_fd = open("/proc/self/ns/user", O_RDONLY);
        errno = 0;
        long rc = setns(user_fd, CLONE_NEWPID);
        check("SETNS_MISMATCH_NSTYPE", rc == -1 && errno == EINVAL);
        if (user_fd >= 0) close(user_fd);

        // Invalid nstype: open /proc/self/ns/mnt, pass 999 → EINVAL
        int mnt_fd2 = open("/proc/self/ns/mnt", O_RDONLY);
        errno = 0;
        rc = setns(mnt_fd2, 999);
        check("SETNS_INVALID_NSTYPE", rc == -1 && errno == EINVAL);
        if (mnt_fd2 >= 0) close(mnt_fd2);

        // nstype == 0 with matching fd should succeed
        int mnt_fd3 = open("/proc/self/ns/mnt", O_RDONLY);
        errno = 0;
        rc = setns(mnt_fd3, 0);
        check("SETNS_NSTYPE_ZERO", rc == 0);
        if (mnt_fd3 >= 0) close(mnt_fd3);
    }

    /* ---- Test 7: mount_setattr (syscall 442) with MOUNT_ATTR_RDONLY ----
     * Mount a tmpfs somewhere, make it readonly, verify writes fail. */
    check("MKDIR_MOUNT_SETATTR", mkdir("/mnt_setattr_test", 0755) == 0 || errno == EEXIST);
    check("MOUNT_TMPFS_SETATTR", mount("tmpfs", "/mnt_setattr_test", "tmpfs", 0, "") == 0);

    struct mount_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;

    long rc = syscall(442, AT_FDCWD, "/mnt_setattr_test", 0, &attr, sizeof(attr));
    check("MOUNT_SETATTR_RC", rc == 0);

    /* Writing to a readonly mount should fail with EROFS (30). */
    int wfd = open("/mnt_setattr_test/readonly_file", O_WRONLY | O_CREAT, 0644);
    check("WRITE_READONLY_FAILS", wfd < 0 && errno == EROFS);

    /* Clean up: unmount */
    umount2("/mnt_setattr_test", 0);

    printf("MNTNS_TEST_DONE failures=%d\n", failures);
    return failures ? 1 : 0;
}
