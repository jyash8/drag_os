/*
 * vfat_probe -- end-to-end probe for the DragOS VFAT driver.
 *
 * The build stages a FAT32 image (default /disk2.img, or argv[1]); the probe
 * mounts it through mount(2) and walks the FileNode surface the way a real
 * user would:
 *
 *   mount root stat + readdir
 *   create file -> write 3000-byte pattern -> fsync -> close
 *   reopen -> read back -> compare -> EOF
 *   stat (type/size/mtime/mode)
 *   long file name (>8.3, spaces) create/read/stat
 *   mkdir -> file inside -> rename across directories -> content at new path
 *   rename over an existing target -> target replaced
 *   truncate down -> verify tail gone
 *   truncate up -> grown tail must read back as zeros
 *   unlink -> ENOENT; rmdir non-empty -> ENOTEMPTY; rmdir empty
 *   sync -> umount -> remount -> read back -> umount
 *
 * Output contract (test_runner.rs asserts these):
 *   VFAT_OK <step>                    step passed
 *   VFAT_FAIL step=<name> errno=<n>    step failed (errno 0 = data mismatch)
 *   VFAT_SKIP step=<name>             step not reached
 *   VFAT_DONE failures=<n>
 *
 * A read-only mount (file-backed image without a write path) fails at
 * create_file with EROFS; everything after it is skipped.
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#define MNT "/mnt/vf"
#define T1 MNT "/t1.dat"
#define LFN_NAME "a very long file name with spaces.dat"
#define LFN MNT "/" LFN_NAME
#define SUB MNT "/subdir"
#define SUB2 MNT "/subdir2"
#define INNER SUB "/inner.dat"
#define RENAMED MNT "/renamed.dat"
#define PERSIST MNT "/persist.dat"

#define PAT_LEN 3000

static int failures;
static unsigned char wbuf[8192];
static unsigned char rbuf[8192];

static void ok(const char *step)
{
    printf("VFAT_OK %s\n", step);
}

static void fail(const char *step)
{
    printf("VFAT_FAIL step=%s errno=%d (%s)\n", step, errno, strerror(errno));
    failures++;
}

/* Boolean check: pass/fail; errno is printed as-is (0 for data mismatches). */
static int check(int cond, const char *step)
{
    if (cond) {
        ok(step);
        return 1;
    }
    fail(step);
    return 0;
}

/* Deterministic pattern so a torn/stale read is distinguishable. */
static unsigned char pat(size_t i)
{
    return (unsigned char)((i * 31u + 7u) & 0xffu);
}

static int write_full(int fd, const void *buf, size_t n)
{
    const unsigned char *p = buf;
    size_t done = 0;

    while (done < n) {
        ssize_t w = write(fd, p + done, n - done);
        if (w < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (w == 0) {
            errno = EIO;
            return -1;
        }
        done += (size_t)w;
    }
    return 0;
}

static ssize_t read_full(int fd, void *buf, size_t n)
{
    unsigned char *p = buf;
    size_t done = 0;

    while (done < n) {
        ssize_t r = read(fd, p + done, n - done);
        if (r < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (r == 0)
            break;
        done += (size_t)r;
    }
    return (ssize_t)done;
}

int main(int argc, char **argv)
{
    const char *img = argc > 1 ? argv[1] : "/disk2.img";
    int mounted = 0;
    int fd = -1;
    int i;
    ssize_t n;
    struct stat st;
    DIR *d;
    struct dirent *de;

    /* AGENTS.md §0a: our stdout must reach COM1 for the harness. */
    int sfd = open("/dev/ttyS0", O_WRONLY);
    if (sfd >= 0) {
        dup2(sfd, 1);
        dup2(sfd, 2);
        close(sfd);
    }

    printf("VFAT_PROBE start img=%s\n", img);

    if (mkdir("/mnt", 0755) != 0 && errno != EEXIST)
        fail("mkdir_mnt");
    else
        ok("mkdir_mnt");
    if (mkdir(MNT, 0755) != 0 && errno != EEXIST)
        fail("mkdir_mountpoint");
    else
        ok("mkdir_mountpoint");

    if (mount(img, MNT, "vfat", 0, NULL) != 0) {
        fail("mount");
        goto out;
    }
    mounted = 1;
    ok("mount");

    /* ── Mount root ─────────────────────────────────────────────────────── */
    if (stat(MNT, &st) != 0)
        fail("stat_root");
    else {
        ok("stat_root");
        check(S_ISDIR(st.st_mode), "root_is_dir");
    }

    d = opendir(MNT);
    if (!d)
        fail("opendir_root");
    else {
        int entries = 0;
        while ((de = readdir(d)) != NULL)
            if (strcmp(de->d_name, ".") != 0 && strcmp(de->d_name, "..") != 0)
                entries++;
        closedir(d);
        printf("VFAT_ROOT_ENTRIES %d\n", entries);
        ok("readdir_root");
    }

    /* ── Create / write / fsync ─────────────────────────────────────────── */
    for (i = 0; i < PAT_LEN; i++)
        wbuf[i] = pat((size_t)i);
    fd = open(T1, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) {
        /* Read-only mount: no write path (file-backed image, MS_RDONLY). */
        fail("create_file");
        goto out;
    }
    ok("create_file");
    if (write_full(fd, wbuf, PAT_LEN) != 0)
        fail("write_pattern");
    else
        ok("write_pattern");
    if (fsync(fd) != 0)
        fail("fsync");
    else
        ok("fsync");
    if (close(fd) != 0)
        fail("close");
    else
        ok("close");
    fd = -1;

    /* ── Read back ──────────────────────────────────────────────────────── */
    fd = open(T1, O_RDONLY);
    if (fd < 0)
        fail("reopen");
    else {
        ok("reopen");
        n = read_full(fd, rbuf, PAT_LEN);
        if (n != PAT_LEN)
            fail("read_back_len");
        else
            check(memcmp(rbuf, wbuf, PAT_LEN) == 0, "read_back_data");
        errno = 0;
        check(read(fd, rbuf, 1) == 0, "read_eof");
        close(fd);
        fd = -1;
    }

    /* ── stat ───────────────────────────────────────────────────────────── */
    errno = 0;
    if (stat(T1, &st) != 0)
        fail("stat_file");
    else {
        ok("stat_file");
        check(S_ISREG(st.st_mode), "stat_isreg");
        check(st.st_size == PAT_LEN, "stat_size");
        check(st.st_mtime > 1600000000, "stat_mtime");
        check((st.st_mode & 0777) == 0777, "stat_mode");
        printf("VFAT_STAT size=%ld mtime=%ld mode=0%o\n", (long)st.st_size,
               (long)st.st_mtime, st.st_mode & 07777);
    }

    /* ── Long file name (>8.3, spaces) ───────────────────────────────────── */
    fd = open(LFN, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0)
        fail("create_lfn");
    else {
        ok("create_lfn");
        if (write_full(fd, "LFN-CONTENT", 11) != 0)
            fail("write_lfn");
        else
            ok("write_lfn");
        close(fd);
        fd = -1;
        fd = open(LFN, O_RDONLY);
        n = fd >= 0 ? read_full(fd, rbuf, 11) : -1;
        if (fd >= 0) {
            close(fd);
            fd = -1;
        }
        errno = 0;
        check(n == 11 && memcmp(rbuf, "LFN-CONTENT", 11) == 0, "read_lfn");
        errno = 0;
        check(stat(LFN, &st) == 0 && st.st_size == 11, "stat_lfn");
    }

    /* ── mkdir + file inside ────────────────────────────────────────────── */
    if (mkdir(SUB, 0755) != 0)
        fail("mkdir");
    else
        ok("mkdir");
    fd = open(INNER, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0)
        fail("create_inner");
    else {
        ok("create_inner");
        if (write_full(fd, "INNER", 5) != 0)
            fail("write_inner");
        else
            ok("write_inner");
        close(fd);
        fd = -1;
    }

    /* ── Rename across directories ──────────────────────────────────────── */
    if (rename(INNER, RENAMED) != 0)
        fail("rename_crossdir");
    else
        ok("rename_crossdir");
    errno = 0;
    check(stat(INNER, &st) == -1 && errno == ENOENT, "rename_old_gone");
    fd = open(RENAMED, O_RDONLY);
    n = fd >= 0 ? read_full(fd, rbuf, 5) : -1;
    if (fd >= 0) {
        close(fd);
        fd = -1;
    }
    errno = 0;
    check(n == 5 && memcmp(rbuf, "INNER", 5) == 0, "rename_content");

    /* ── Rename over an existing target (replace) ───────────────────────── */
    if (rename(RENAMED, T1) != 0)
        fail("rename_replace");
    else
        ok("rename_replace");
    errno = 0;
    check(stat(T1, &st) == 0 && st.st_size == 5, "rename_replace_size");

    /* ── Truncate down, then up (grown tail must read as zeros) ─────────── */
    fd = open(T1, O_RDWR);
    if (fd < 0)
        fail("open_trunc");
    else {
        ok("open_trunc");
        if (ftruncate(fd, 2) != 0)
            fail("truncate_down");
        else
            ok("truncate_down");
        errno = 0;
        check(lseek(fd, 0, SEEK_SET) == 0 && read(fd, rbuf, 8) == 2 &&
                  memcmp(rbuf, "IN", 2) == 0,
              "truncate_down_data");
        errno = 0;
        check(fstat(fd, &st) == 0 && st.st_size == 2, "truncate_down_size");
        if (ftruncate(fd, 1000) != 0)
            fail("truncate_up");
        else
            ok("truncate_up");
        n = lseek(fd, 0, SEEK_SET) == 0 ? read_full(fd, rbuf, 1000) : -1;
        if (n != 1000)
            fail("truncate_up_read");
        else {
            int zeros = 1;
            for (i = 2; i < 1000; i++)
                if (rbuf[i] != 0) {
                    zeros = 0;
                    break;
                }
            errno = 0;
            check(memcmp(rbuf, "IN", 2) == 0 && zeros, "truncate_up_zeros");
        }
        errno = 0;
        check(fstat(fd, &st) == 0 && st.st_size == 1000, "truncate_up_size");
        close(fd);
        fd = -1;
    }

    /* ── unlink ─────────────────────────────────────────────────────────── */
    if (unlink(T1) != 0)
        fail("unlink");
    else
        ok("unlink");
    errno = 0;
    check(stat(T1, &st) == -1 && errno == ENOENT, "unlink_gone");

    /* ── rmdir: non-empty -> ENOTEMPTY, then empty ──────────────────────── */
    if (mkdir(SUB2, 0755) != 0)
        fail("mkdir2");
    else {
        ok("mkdir2");
        fd = open(SUB2 "/x.dat", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (fd < 0)
            fail("create_sub2_file");
        else {
            ok("create_sub2_file");
            close(fd);
            fd = -1;
        }
        errno = 0;
        check(rmdir(SUB2) == -1 && errno == ENOTEMPTY, "rmdir_enotempty");
        if (unlink(SUB2 "/x.dat") != 0)
            fail("unlink_sub2_file");
        else
            ok("unlink_sub2_file");
        if (rmdir(SUB2) != 0)
            fail("rmdir");
        else
            ok("rmdir");
    }
    if (rmdir(SUB) != 0)
        fail("rmdir_subdir");
    else
        ok("rmdir_subdir");

    /* ── unlink long name ──────────────────────────────────────────────── */
    if (unlink(LFN) != 0)
        fail("unlink_lfn");
    else
        ok("unlink_lfn");

    /* ── sync, umount, remount, persistence ─────────────────────────────── */
    fd = open(PERSIST, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0)
        fail("create_persist");
    else {
        ok("create_persist");
        if (write_full(fd, "PERSIST", 7) != 0)
            fail("write_persist");
        else
            ok("write_persist");
        close(fd);
        fd = -1;
    }
    sync(); /* void: the write-through fsync above already surfaced errors */
    ok("sync");
    if (umount2(MNT, 0) != 0) {
        fail("umount");
        goto out;
    }
    mounted = 0;
    ok("umount");

    if (mount(img, MNT, "vfat", 0, NULL) != 0) {
        fail("remount");
        goto out;
    }
    mounted = 1;
    ok("remount");
    fd = open(PERSIST, O_RDONLY);
    n = fd >= 0 ? read_full(fd, rbuf, 7) : -1;
    if (fd >= 0) {
        close(fd);
        fd = -1;
    }
    errno = 0;
    check(n == 7 && memcmp(rbuf, "PERSIST", 7) == 0, "remount_readback");
    if (unlink(PERSIST) != 0)
        fail("unlink_persist");
    else
        ok("unlink_persist");
    if (umount2(MNT, 0) != 0)
        fail("umount_final");
    else {
        mounted = 0;
        ok("umount_final");
    }

out:
    if (fd >= 0)
        close(fd);
    if (mounted) {
        if (umount2(MNT, 0) != 0)
            fail("umount_cleanup");
    }
    printf("VFAT_DONE failures=%d\n", failures);
    return failures ? 1 : 0;
}
