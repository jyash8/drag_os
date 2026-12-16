/*
 * mountapi_test.c -- guest probe for the new mount API (Linux 6.8):
 * open_tree(428), move_mount(429), fsopen(430), fsconfig(431),
 * fsmount(432), fspick(433), mount_setattr(442), statmount(457),
 * listmount(458).
 *
 * Raw syscall numbers + locally declared structs: the guest libc's
 * <linux/mount.h> vintage is not something we control, and the numbers are
 * the ABI (AGENTS.md section 0).  The struct layout is pinned by
 * _Static_assert so a mistake here cannot silently test the wrong thing.
 *
 * Per AGENTS.md section 0a, stdout/stderr are redirected to /dev/ttyS0 (COM1)
 * first: the harness reads QEMU's serial stream, and a normal TtyDevice write
 * does not reach it.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>

/* ── syscall numbers (x86_64) ─────────────────────────────────────────── */
#define NR_OPEN_TREE      428
#define NR_MOVE_MOUNT     429
#define NR_FSOPEN         430
#define NR_FSCONFIG       431
#define NR_FSMOUNT        432
#define NR_FSPICK         433
#define NR_MOUNT_SETATTR  442
#define NR_STATMOUNT      457
#define NR_LISTMOUNT      458

/* ── UAPI constants (Linux 6.8 <linux/mount.h>) ───────────────────────── */
#undef OPEN_TREE_CLONE
#define OPEN_TREE_CLONE      1u
#undef OPEN_TREE_CLOEXEC
#define OPEN_TREE_CLOEXEC    0x80000u

#undef MOVE_MOUNT_F_EMPTY_PATH
#define MOVE_MOUNT_F_EMPTY_PATH 0x4u

#undef FSOPEN_CLOEXEC
#define FSOPEN_CLOEXEC       1u
#undef FSMOUNT_CLOEXEC
#define FSMOUNT_CLOEXEC      1u
#undef FSPICK_CLOEXEC
#define FSPICK_CLOEXEC       1u
#undef FSPICK_EMPTY_PATH
#define FSPICK_EMPTY_PATH    0x8u

#undef FSCONFIG_SET_FLAG
#define FSCONFIG_SET_FLAG      0u
#undef FSCONFIG_SET_STRING
#define FSCONFIG_SET_STRING    1u
#undef FSCONFIG_CMD_CREATE
#define FSCONFIG_CMD_CREATE    6u
#undef FSCONFIG_CMD_RECONFIGURE
#define FSCONFIG_CMD_RECONFIGURE 7u

#undef MOUNT_ATTR_RDONLY
#define MOUNT_ATTR_RDONLY    0x1ull
#undef MOUNT_ATTR_NOSUID
#define MOUNT_ATTR_NOSUID    0x2ull
#undef MOUNT_ATTR_NOEXEC
#define MOUNT_ATTR_NOEXEC    0x8ull

#undef STATMOUNT_SB_BASIC
#define STATMOUNT_SB_BASIC    0x1ull
#undef STATMOUNT_MNT_BASIC
#define STATMOUNT_MNT_BASIC   0x2ull
#undef STATMOUNT_MNT_ROOT
#define STATMOUNT_MNT_ROOT    0x8ull
#undef STATMOUNT_MNT_POINT
#define STATMOUNT_MNT_POINT   0x10ull
#undef STATMOUNT_FS_TYPE
#define STATMOUNT_FS_TYPE     0x20ull

#undef LSMT_ROOT
#define LSMT_ROOT  (~0ull)

#ifndef AT_FDCWD
#define AT_FDCWD (-100)
#endif
#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif

/* ── local ABI structs (pinned below) ─────────────────────────────────── */
struct mnt_id_req_local {
    uint32_t size;
    uint32_t spare;
    uint64_t mnt_id;
    uint64_t param;
};

struct mount_attr_local {
    uint64_t attr_set;
    uint64_t attr_clr;
    uint64_t propagation;
    uint64_t userns_fd;
};

struct statmount_hdr {
    uint32_t size;
    uint32_t mnt_opts;
    uint64_t mask;
    uint32_t sb_dev_major;
    uint32_t sb_dev_minor;
    uint64_t sb_magic;
    uint32_t sb_flags;
    uint32_t fs_type;
    uint64_t mnt_id;
    uint64_t mnt_parent_id;
    uint32_t mnt_id_old;
    uint32_t mnt_parent_id_old;
    uint64_t mnt_attr;
    uint64_t mnt_propagation;
    uint64_t mnt_peer_group;
    uint64_t mnt_master;
    uint64_t propagate_from;
    uint32_t mnt_root;
    uint32_t mnt_point;
    uint64_t spare2[50];
};

_Static_assert(sizeof(struct mnt_id_req_local) == 24, "mnt_id_req is MNT_ID_REQ_SIZE_VER0");
_Static_assert(sizeof(struct mount_attr_local) == 32, "mount_attr is MOUNT_ATTR_SIZE_VER0");
_Static_assert(sizeof(struct statmount_hdr) == 512, "statmount header is 512 bytes on 6.8");
_Static_assert(offsetof(struct statmount_hdr, mnt_id) == 40, "statmount.mnt_id at 40");
_Static_assert(offsetof(struct statmount_hdr, mnt_root) == 104, "statmount.mnt_root at 104");
_Static_assert(offsetof(struct statmount_hdr, mnt_point) == 108, "statmount.mnt_point at 108");

static int failures;

static void check(const char *name, int ok) {
    printf("MOUNTAPI_TEST_%s %s\n", name, ok ? "OK" : "FAIL");
    if (!ok) failures++;
}

/* Compare a statmount result against /proc/self/mountinfo: the legacy id is
 * mountinfo field 1 and the mount point is field 5. */
static int mountinfo_parity(unsigned long id_old, const char *point) {
    FILE *f = fopen("/proc/self/mountinfo", "r");
    if (!f) return 0;
    char line[1024];
    int ok = 0;
    while (fgets(line, sizeof(line), f)) {
        unsigned long id = 0;
        char mp[512] = {0};
        if (sscanf(line, "%lu %*s %*s %*s %511s", &id, mp) == 2 && id == id_old) {
            ok = strcmp(mp, point) == 0;
            break;
        }
    }
    fclose(f);
    return ok;
}

int main(void) {
    /* AGENTS.md section 0a: the harness only sees COM1. */
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        close(sfd);
    }

    printf("MOUNTAPI_TEST_START\n");

    /* Isolate: every mount below is created in a private namespace. */
    check("UNSHARE_NEWNS", unshare(CLONE_NEWNS) == 0);

    check("MKDIR_SRC", mkdir("/tmp/mntapi_src", 0755) == 0 || errno == EEXIST);
    int sf = open("/tmp/mntapi_src/f", O_CREAT | O_WRONLY, 0644);
    if (sf >= 0) close(sf);
    check("MKDIR_DST", mkdir("/tmp/mntapi_dst", 0755) == 0 || errno == EEXIST);

    /* ── 1. open_tree(CLONE) + move_mount(F_EMPTY_PATH) round trip ─────── */
    int tfd = (int)syscall(NR_OPEN_TREE, AT_FDCWD, "/tmp/mntapi_src", OPEN_TREE_CLONE);
    check("OPEN_TREE_CLONE", tfd >= 0);
    if (tfd >= 0) {
        check("MOVE_MOUNT_DETACHED",
              syscall(NR_MOVE_MOUNT, tfd, "", AT_FDCWD, "/tmp/mntapi_dst", MOVE_MOUNT_F_EMPTY_PATH) == 0);
        check("BIND_VISIBLE", access("/tmp/mntapi_dst/f", F_OK) == 0);
        check("BIND_SRC_STILL", access("/tmp/mntapi_src/f", F_OK) == 0);
        check("UMOUNT_BIND", umount2("/tmp/mntapi_dst", 0) == 0);
        close(tfd);
    }

    /* ── 2. no-CLONE open_tree fd behaves as a dirfd ──────────────────── */
    int tfd2 = (int)syscall(NR_OPEN_TREE, AT_FDCWD, "/tmp/mntapi_src", 0);
    check("OPEN_TREE_PATH", tfd2 >= 0);
    if (tfd2 >= 0) {
        int f2 = openat(tfd2, "f", O_RDONLY);
        check("OPEN_TREE_AS_DIRFD", f2 >= 0);
        if (f2 >= 0) close(f2);
        close(tfd2);
    }

    /* ── 3. fsopen(tmpfs) + SET_STRING + CREATE + fsmount + move_mount ── */
    int fsfd = (int)syscall(NR_FSOPEN, "tmpfs", 0);
    check("FSOPEN_TMPFS", fsfd >= 0);
    if (fsfd >= 0) {
        check("FSCONFIG_SIZE",
              syscall(NR_FSCONFIG, fsfd, FSCONFIG_SET_STRING, "size", "1m", 0) == 0);
        check("FSCONFIG_CREATE",
              syscall(NR_FSCONFIG, fsfd, FSCONFIG_CMD_CREATE, (const char *)0, (const void *)0, 0) == 0);
        int mfd = (int)syscall(NR_FSMOUNT, fsfd, 0, MOUNT_ATTR_NOSUID | MOUNT_ATTR_NOEXEC);
        check("FSMOUNT", mfd >= 0);
        if (mfd >= 0) {
            check("MKDIR_FS", mkdir("/tmp/mntapi_fs", 0755) == 0 || errno == EEXIST);
            check("MOVE_MOUNT_FS",
                  syscall(NR_MOVE_MOUNT, mfd, "", AT_FDCWD, "/tmp/mntapi_fs", MOVE_MOUNT_F_EMPTY_PATH) == 0);
            int wf = open("/tmp/mntapi_fs/hello", O_CREAT | O_WRONLY, 0644);
            check("TMPFS_WRITE", wf >= 0);
            if (wf >= 0) {
                check("TMPFS_WRITE_BYTES", write(wf, "hi", 2) == 2);
                close(wf);
            }
            int rf = open("/tmp/mntapi_fs/hello", O_RDONLY);
            char rb[8] = {0};
            check("TMPFS_READ",
                  rf >= 0 && read(rf, rb, sizeof(rb)) == 2 && memcmp(rb, "hi", 2) == 0);
            if (rf >= 0) close(rf);
            check("UMOUNT_FS", umount2("/tmp/mntapi_fs", 0) == 0);
            close(mfd);
        }
        close(fsfd);
    }

    /* fs_context read() is ENODATA (Linux fs/fsopen.c). */
    {
        int rfd = (int)syscall(NR_FSOPEN, "tmpfs", 0);
        char rb2[8];
        errno = 0;
        check("FSCONTEXT_READ_ENODATA", rfd >= 0 && read(rfd, rb2, sizeof(rb2)) == -1 && errno == ENODATA);
        if (rfd >= 0) close(rfd);
    }

    /* ── 4. unknown filesystem ────────────────────────────────────────── */
    errno = 0;
    check("FSOPEN_ENODEV", syscall(NR_FSOPEN, "nosuchfs", 0) == -1 && errno == ENODEV);

    /* ── 5. fspick + RECONFIGURE (ro then rw) ─────────────────────────── */
    check("MKDIR_RO", mkdir("/tmp/mntapi_ro", 0755) == 0 || errno == EEXIST);
    check("MOUNT_RO_TMPFS", mount("tmpfs", "/tmp/mntapi_ro", "tmpfs", 0, "") == 0);
    int pfd = (int)syscall(NR_FSPICK, AT_FDCWD, "/tmp/mntapi_ro", 0);
    check("FSPICK", pfd >= 0);
    if (pfd >= 0) {
        check("FSCONFIG_RO",
              syscall(NR_FSCONFIG, pfd, FSCONFIG_SET_FLAG, "ro", (const void *)0, 0) == 0);
        check("FSCONFIG_RECONF_RO",
              syscall(NR_FSCONFIG, pfd, FSCONFIG_CMD_RECONFIGURE, (const char *)0, (const void *)0, 0) == 0);
        errno = 0;
        int rof = open("/tmp/mntapi_ro/x", O_CREAT | O_WRONLY, 0644);
        check("RECONF_EROFS", rof < 0 && errno == EROFS);
        if (rof >= 0) close(rof);
        check("FSCONFIG_RW",
              syscall(NR_FSCONFIG, pfd, FSCONFIG_SET_FLAG, "rw", (const void *)0, 0) == 0);
        check("FSCONFIG_RECONF_RW",
              syscall(NR_FSCONFIG, pfd, FSCONFIG_CMD_RECONFIGURE, (const char *)0, (const void *)0, 0) == 0);
        int rwf = open("/tmp/mntapi_ro/x", O_CREAT | O_WRONLY, 0644);
        check("RECONF_RW_OK", rwf >= 0);
        if (rwf >= 0) close(rwf);
        close(pfd);
    }
    check("UMOUNT_RO", umount2("/tmp/mntapi_ro", 0) == 0);

    /* ── 6. mount_setattr(RDONLY) on a detached mount fd, then attach ─── */
    check("MKDIR_RO2", mkdir("/tmp/mntapi_ro2", 0755) == 0 || errno == EEXIST);
    int cfd = (int)syscall(NR_OPEN_TREE, AT_FDCWD, "/tmp/mntapi_src", OPEN_TREE_CLONE);
    check("OPEN_TREE_FOR_ATTR", cfd >= 0);
    if (cfd >= 0) {
        struct mount_attr_local attr;
        memset(&attr, 0, sizeof(attr));
        attr.attr_set = MOUNT_ATTR_RDONLY;
        check("MOUNT_SETATTR_FD",
              syscall(NR_MOUNT_SETATTR, cfd, "", AT_EMPTY_PATH, &attr, sizeof(attr)) == 0);
        check("MOVE_MOUNT_RO2",
              syscall(NR_MOVE_MOUNT, cfd, "", AT_FDCWD, "/tmp/mntapi_ro2", MOVE_MOUNT_F_EMPTY_PATH) == 0);
        errno = 0;
        int nf = open("/tmp/mntapi_ro2/newfile", O_CREAT | O_WRONLY, 0644);
        check("CLONE_ATTR_EROFS", nf < 0 && errno == EROFS);
        if (nf >= 0) close(nf);
        check("UMOUNT_RO2", umount2("/tmp/mntapi_ro2", 0) == 0);
        close(cfd);
    }

    /* ── 7. listmount/statmount parity with /proc/self/mountinfo ──────── */
    {
        char buf[4096];
        struct mnt_id_req_local req;
        memset(&req, 0, sizeof(req));
        req.size = sizeof(req);
        req.mnt_id = LSMT_ROOT;
        uint64_t ids[256];
        long n = syscall(NR_LISTMOUNT, &req, ids, 256, 0);
        check("LISTMOUNT_COUNT", n > 0);
        if (n > 0) {
            /* Paginate one id at a time; the total must equal the one-shot
             * count and the pages must be strictly ascending. */
            uint64_t total = 0, last = 0;
            int ascending = 1;
            while (total < 1000) {
                struct mnt_id_req_local preq;
                memset(&preq, 0, sizeof(preq));
                preq.size = sizeof(preq);
                preq.mnt_id = LSMT_ROOT;
                preq.param = last;
                uint64_t one = 0;
                long k = syscall(NR_LISTMOUNT, &preq, &one, 1, 0);
                if (k <= 0) break;
                if (one <= last) ascending = 0;
                last = one;
                total++;
            }
            check("LISTMOUNT_PAGINATE", total == (uint64_t)n);
            check("LISTMOUNT_ASCENDING", ascending);

            /* The requested mount itself (here: the namespace root) is
             * not listed among its children. */
            uint64_t root_id = 0;
            {
                struct mnt_id_req_local rq;
                memset(&rq, 0, sizeof(rq));
                rq.size = sizeof(rq);
                rq.mnt_id = LSMT_ROOT;
                if (syscall(NR_STATMOUNT, &rq, buf, sizeof(buf), 0) == 0) {
                    root_id = ((struct statmount_hdr *)buf)->mnt_id;
                }
            }
            int root_excluded = root_id != 0;
            long i;
            for (i = 0; i < n && i < 256; i++) {
                if (ids[i] == root_id) root_excluded = 0;
            }
            check("LISTMOUNT_EXCLUDES_ROOT", root_excluded);

            int all_ok = 1, root_ok = 0, parity_ok = 1;
            for (i = 0; i < n && i < 256; i++) {
                struct mnt_id_req_local sreq;
                memset(&sreq, 0, sizeof(sreq));
                sreq.size = sizeof(sreq);
                sreq.mnt_id = ids[i];
                sreq.param = STATMOUNT_MNT_BASIC | STATMOUNT_MNT_POINT | STATMOUNT_MNT_ROOT | STATMOUNT_FS_TYPE;
                long r = syscall(NR_STATMOUNT, &sreq, buf, sizeof(buf), 0);
                if (r != 0) { all_ok = 0; continue; }
                struct statmount_hdr *sm = (struct statmount_hdr *)buf;
                const char *point = buf + sm->mnt_point;
                const char *root = buf + sm->mnt_root;
                const char *type = buf + sm->fs_type;
                if (sm->mask != sreq.param) all_ok = 0;
                if (sm->mnt_id != ids[i]) all_ok = 0;
                if (strcmp(root, "/") != 0) all_ok = 0;
                if (type[0] == 0 || point[0] != '/') all_ok = 0;
                if (sm->mnt_id == sm->mnt_parent_id) {
                    root_ok = 1;
                    if (strcmp(point, "/") != 0) all_ok = 0;
                }
                if (!mountinfo_parity((unsigned long)sm->mnt_id_old, point)) parity_ok = 0;
            }
            /* listmount excludes the requested mount (verified on Linux
             * 7.3: LSMT_ROOT list has no self-parent entry), so the root
             * check must address root_id directly via statmount. */
            if (!root_ok && root_id != 0) {
                struct mnt_id_req_local sreq;
                memset(&sreq, 0, sizeof(sreq));
                sreq.size = sizeof(sreq);
                sreq.mnt_id = root_id;
                sreq.param = STATMOUNT_MNT_BASIC | STATMOUNT_MNT_POINT;
                if (syscall(NR_STATMOUNT, &sreq, buf, sizeof(buf), 0) == 0) {
                    struct statmount_hdr *sm = (struct statmount_hdr *)buf;
                    if (sm->mnt_id == sm->mnt_parent_id &&
                        strcmp(buf + sm->mnt_point, "/") == 0)
                        root_ok = 1;
                }
            }
            check("STATMOUNT_FIELDS", all_ok);
            check("STATMOUNT_ROOT_SELF_PARENT", root_ok);
            check("STATMOUNT_MOUNTINFO_PARITY", parity_ok);
        }
    }

    /* ── 8. error cases ──────────────────────────────────────────────── */
    errno = 0;
    check("OPEN_TREE_EMPTY_ENOENT", syscall(NR_OPEN_TREE, AT_FDCWD, "", 0) == -1 && errno == ENOENT);

    {
        int efd = (int)syscall(NR_FSOPEN, "tmpfs", 0);
        errno = 0;
        check("FSMOUNT_BEFORE_CREATE_EBUSY", efd >= 0 && syscall(NR_FSMOUNT, efd, 0, 0) == -1 && errno == EBUSY);
        if (efd >= 0) close(efd);
    }

    {
        struct mnt_id_req_local ereq;
        char small[32];
        char buf[512];
        uint64_t dummy = 0;
        memset(&ereq, 0, sizeof(ereq));
        ereq.size = sizeof(ereq);
        ereq.mnt_id = 999999;
        errno = 0;
        check("STATMOUNT_UNKNOWN_ENOENT",
              syscall(NR_STATMOUNT, &ereq, buf, sizeof(buf), 0) == -1 && errno == ENOENT);
        errno = 0;
        check("LISTMOUNT_UNKNOWN_ENOENT",
              syscall(NR_LISTMOUNT, &ereq, &dummy, 1, 0) == -1 && errno == ENOENT);
        ereq.mnt_id = LSMT_ROOT;
        ereq.size = 0;
        errno = 0;
        check("REQ_SIZE0_EINVAL",
              syscall(NR_STATMOUNT, &ereq, buf, sizeof(buf), 0) == -1 && errno == EINVAL);
        ereq.size = 8192;
        errno = 0;
        check("REQ_SIZE8192_E2BIG",
              syscall(NR_STATMOUNT, &ereq, buf, sizeof(buf), 0) == -1 && errno == E2BIG);
        ereq.size = sizeof(ereq);
        ereq.spare = 1;
        errno = 0;
        check("REQ_SPARE_EINVAL",
              syscall(NR_STATMOUNT, &ereq, buf, sizeof(buf), 0) == -1 && errno == EINVAL);
        ereq.spare = 0;
        ereq.param = STATMOUNT_FS_TYPE;
        errno = 0;
        check("STATMOUNT_EOVERFLOW",
              syscall(NR_STATMOUNT, &ereq, small, sizeof(small), 0) == -1 && errno == EOVERFLOW);
    }

    errno = 0;
    check("MOVE_MOUNT_NOT_MNT_EINVAL",
          syscall(NR_MOVE_MOUNT, AT_FDCWD, "/tmp/mntapi_src", AT_FDCWD, "/tmp/mntapi_dst", 0) == -1
              && errno == EINVAL);

    /* ── cleanup ────────────────────────────────────────────────────── */
    unlink("/tmp/mntapi_src/f");
    rmdir("/tmp/mntapi_src");
    rmdir("/tmp/mntapi_dst");
    rmdir("/tmp/mntapi_fs");
    rmdir("/tmp/mntapi_ro");
    rmdir("/tmp/mntapi_ro2");

    printf("MOUNTAPI_TEST_DONE failures=%d\n", failures);
    return failures ? 1 : 0;
}
