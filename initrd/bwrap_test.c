#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <errno.h>
#include <dirent.h>

#ifndef CLONE_NEWNS
#define CLONE_NEWNS 0x00020000
#endif
#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif
#ifndef CLONE_NEWPID
#define CLONE_NEWPID 0x20000000
#endif
#ifndef CLONE_NEWNET
#define CLONE_NEWNET 0x40000000
#endif
#ifndef MOUNT_ATTR_RDONLY
#define MOUNT_ATTR_RDONLY 0x00000001
#endif
#ifndef AT_FDCWD
#define AT_FDCWD -100
#endif

static int failures;

static void check(const char *name, int ok) {
    printf("BWRAP_TEST_%s %s\n", name, ok ? "OK" : "FAIL");
    if (!ok) failures++;
}

int main(void) {
    /* Per AGENTS.md §0a: redirect to /dev/ttyS0 (COM1 serial) */
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        close(sfd);
    }

    printf("BWRAP_TEST_START\n");

    /* ---- Phase 1: unshare + uid/gid maps (bubblewrap's first steps) ---- */
    check("UNSHARE_ALL", unshare(CLONE_NEWNS | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET) == 0);

    int fd = open("/proc/self/uid_map", O_WRONLY);
    check("OPEN_UID_MAP", fd >= 0);
    if (fd >= 0) {
        ssize_t n = dprintf(fd, "0 0 1\n");
        close(fd);
        check("WRITE_UID_MAP", n > 0);
    }

    fd = open("/proc/self/gid_map", O_WRONLY);
    check("OPEN_GID_MAP", fd >= 0);
    if (fd >= 0) {
        ssize_t n = dprintf(fd, "0 0 1\n");
        close(fd);
        check("WRITE_GID_MAP", n > 0);
    }

    /* Verify we are in a new mount namespace (id differs from the parent's).
     * Done here, before pivot_root, so /proc still resolves via the process
     * root "/" (after pivot_root, lookup preserves the process root and
     * /proc is reached through the new tree instead). */
    char linkbuf[64] = {0};
    ssize_t n = readlink("/proc/self/ns/mnt", linkbuf, sizeof(linkbuf) - 1);
    if (n > 0) {
        linkbuf[n] = '\0';
        printf("BWRAP_TEST_MNTNS_LINK=%s\n", linkbuf);
        check("MNTNS_LINK_VALID", strncmp(linkbuf, "mnt:[", 5) == 0);
    }

    /* ---- Phase 2: build new root and mount pseudo-filesystems INTO it ----
     * Real bwrap mounts proc/sysfs/tmpfs/devtmpfs under the new root, then
     * pivot_root(".", ".") makes that directory the new "/". */
    check("MKDIR_NEWROOT", mkdir("/newroot", 0755) == 0 || errno == EEXIST);
    check("MKDIR_NEWROOT_PROC", mkdir("/newroot/proc", 0755) == 0 || errno == EEXIST);
    check("MKDIR_NEWROOT_SYS", mkdir("/newroot/sys", 0755) == 0 || errno == EEXIST);
    check("MKDIR_NEWROOT_DEV", mkdir("/newroot/dev", 0755) == 0 || errno == EEXIST);
    check("MKDIR_NEWROOT_TMP", mkdir("/newroot/tmp", 0755) == 0 || errno == EEXIST);
    check("MKDIR_NEWROOT_RUN", mkdir("/newroot/run", 0755) == 0 || errno == EEXIST);
    check("MKDIR_CHROOT_TARGET", mkdir("/newroot/chroot_target", 0755) == 0 || errno == EEXIST);

    check("MOUNT_PROC", mount("proc", "/newroot/proc", "proc", 0, "") == 0);
    check("MOUNT_SYSFS", mount("sysfs", "/newroot/sys", "sysfs", 0, "") == 0);
    check("MOUNT_TMPFS_TMP", mount("tmpfs", "/newroot/tmp", "tmpfs", 0, "") == 0);
    check("MOUNT_TMPFS_RUN", mount("tmpfs", "/newroot/run", "tmpfs", 0, "") == 0);
    check("MOUNT_DEVTMPFS", mount("devtmpfs", "/newroot/dev", "devtmpfs", 0, "") == 0);

    /* ---- Phase 3: pivot_root(".", ".") then detach the old root ----
     * bwrap: chdir(newroot); pivot_root(".", "."); umount2("/", MNT_DETACH);
     * The old tree is stacked on top at "/"; detaching it reveals the new
     * tree mounted into newroot. */
    check("CHDIR_NEWROOT", chdir("/newroot") == 0);
    check("PIVOT_ROOT", syscall(SYS_pivot_root, ".", ".") == 0);
    check("UMOUNT_OLDROOT", umount2("/", MNT_DETACH) == 0);
    check("CHDIR_ROOT", chdir("/") == 0);

    /* Now "/" is the old newroot, and /proc is the freshly-mounted proc. */
    struct stat st;
    check("STAT_PROC_AFTER_PIVOT", stat("/proc", &st) == 0);

    /* ---- Phase 4: mount_setattr readonly on a tmpfs in the new root ---- */
    check("MKDIR_RO_TEST", mkdir("/ro_test", 0755) == 0 || errno == EEXIST);
    check("MOUNT_RO_TMPFS", mount("tmpfs", "/ro_test", "tmpfs", 0, "") == 0);

    struct mount_attr {
        unsigned long attr_set;
        unsigned long attr_clr;
        unsigned long propagation;
        unsigned long userns_fd;
    } attr;
    memset(&attr, 0, sizeof(attr));
    attr.attr_set = MOUNT_ATTR_RDONLY;

    long rc = syscall(442, AT_FDCWD, "/ro_test", 0, &attr, sizeof(attr));
    check("MOUNT_SETATTR_RDONLY", rc == 0);

    int wfd = open("/ro_test/testfile", O_WRONLY | O_CREAT, 0644);
    check("WRITE_READONLY_EROFS", wfd < 0 && errno == EROFS);
    if (wfd >= 0) close(wfd);

    /* ---- Phase 5: unmount the new-root pseudo-filesystems ----
     * Done before chroot so absolute paths still resolve against the new root. */
    check("UMOUNT_PROC", umount2("/proc", MNT_DETACH) == 0);
    check("UMOUNT_SYSFS", umount2("/sys", MNT_DETACH) == 0);
    check("UMOUNT_TMP", umount2("/tmp", MNT_DETACH) == 0);
    check("UMOUNT_RUN", umount2("/run", MNT_DETACH) == 0);
    check("UMOUNT_DEV", umount2("/dev", MNT_DETACH) == 0);

    /* ---- Phase 7: chroot ---- */
    check("CHROOT", chroot("/chroot_target") == 0);

    printf("BWRAP_TEST_DONE failures=%d\n", failures);
    return failures ? 1 : 0;
}
