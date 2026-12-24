/* LTP-derived filesystem probe -- ORIGINAL code modelling LTP semantics.
 *
 * Covers:
 *   openat      O_CREAT|O_EXCL -> EEXIST, O_TRUNC, O_APPEND, ENOENT
 *   pread64/pwrite64  positional I/O preserves file offset
 *   lseek       SEEK_SET, SEEK_CUR, SEEK_END, ESPIPE on pipe
 *   ftruncate/truncate  shrink and extend regular files
 *   stat/fstat/fstatat/lstat  file type, size, symlink following/nofollow
 *   mkdir/rmdir EEXIST, ENOTEMPTY, clean removal
 *   getdents64  directory listing contains created entries
 *   unlink/rename/renameat2  unlink, rename, RENAME_NOREPLACE
 *   symlink/readlink/link  symlink target readback, hardlink persistence
 *   dup/dup2/dup3  shared offset, FD_CLOEXEC, dup3 EINVAL on same fd
 *   getcwd/chdir/fchdir  working directory transitions and restore
 *   umask       previous mask return and mode masking on creation
 *   access/faccessat  F_OK/ENOENT and dirfd-relative lookup
 *   chmod/fchmod  mode bit updates visible in stat/fstat
 *
 * Uses a unique directory under /tmp/ltp_fs_XXXXXX and cleans up before exit.
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <dirent.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>

#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE (1U << 0)
#endif

struct ltp_dirent64 {
    uint64_t d_ino;
    int64_t d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
};

static int make_path(char *out, size_t outsz, const char *dir, const char *name)
{
    int n = snprintf(out, outsz, "%s/%s", dir, name);

    return n > 0 && (size_t)n < outsz;
}

static int write_all(int fd, const char *buf, size_t len)
{
    size_t off = 0;

    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);

        if (n <= 0)
            return -1;
        off += (size_t)n;
    }
    return 0;
}

static int read_file_exact(const char *path, char *buf, size_t cap, ssize_t *out_len)
{
    int fd = open(path, O_RDONLY);
    size_t total = 0;
    ssize_t n;

    if (fd < 0)
        return -1;
    while (total < cap && (n = read(fd, buf + total, cap - total)) > 0)
        total += (size_t)n;
    close(fd);
    if (n < 0)
        return -1;
    *out_len = (ssize_t)total;
    return 0;
}

static void cleanup_dir(const char *dir)
{
    static const char *const files[] = {
        "open_excl", "open_trunc", "open_append", "pio", "seek", "trunc",
        "stat_f", "stat_sym", "gd_a", "gd_b", "ul_f", "ren_src", "ren_dst",
        "ren2_a", "ren2_b", "ren2_c", "sym_tgt", "sym_lnk", "hl_a", "hl_b",
        "dup_f", "umask_f", "acc_f", "chmod_f", "sub/inner", NULL
    };
    char p[256];
    int i;

    for (i = 0; files[i] != NULL; i++) {
        if (make_path(p, sizeof(p), dir, files[i]))
            unlink(p);
    }
    if (make_path(p, sizeof(p), dir, "sub"))
        rmdir(p);
    rmdir(dir);
}

int main(void)
{
    char tmpl[] = "/tmp/ltp_fs_XXXXXX";
    char *base;
    char orig_cwd[256];
    char p1[256], p2[256], p3[256];
    int dirfd = -1;
    int saved_cwd_fd = -1;
    mode_t saved_umask;
    int ok;

    ltp_serial();
    alarm(30);

    orig_cwd[0] = '\0';
    if (getcwd(orig_cwd, sizeof(orig_cwd)) == NULL) {
        errno = errno ? errno : EIO;
        ltp_check("FS_SETUP_GETCWD", 0);
        return ltp_done();
    }
    saved_cwd_fd = open(".", O_RDONLY | O_DIRECTORY);
    saved_umask = umask(0022);

    base = mkdtemp(tmpl);
    if (base == NULL) {
        ltp_check("FS_SETUP_MKDTEMP", 0);
        if (saved_cwd_fd >= 0)
            close(saved_cwd_fd);
        umask(saved_umask);
        return ltp_done();
    }

    dirfd = open(base, O_RDONLY | O_DIRECTORY);
    ok = dirfd >= 0;
    ltp_check("FS_SETUP_DIRFD", ok);
    if (!ok) {
        cleanup_dir(base);
        if (saved_cwd_fd >= 0)
            close(saved_cwd_fd);
        umask(saved_umask);
        return ltp_done();
    }

    /* ---- openat: O_CREAT|O_EXCL -> EEXIST ---- */
    {
        int fd = openat(dirfd, "open_excl", O_RDWR | O_CREAT | O_EXCL, 0644);
        int fd2;

        ok = fd >= 0;
        if (ok) {
            close(fd);
            errno = 0;
            fd2 = openat(dirfd, "open_excl", O_RDWR | O_CREAT | O_EXCL, 0644);
            ok = fd2 == -1 && errno == EEXIST;
            if (fd2 >= 0)
                close(fd2);
        }
        ltp_check("OPENAT_CREAT_EXCL_EEXIST", ok);
    }

    /* ---- openat: O_TRUNC ---- */
    {
        int fd = openat(dirfd, "open_trunc", O_RDWR | O_CREAT | O_TRUNC, 0644);
        struct stat st;

        ok = fd >= 0 && write_all(fd, "0123456789", 10) == 0;
        if (fd >= 0)
            close(fd);
        if (ok) {
            fd = openat(dirfd, "open_trunc", O_WRONLY | O_TRUNC, 0644);
            ok = fd >= 0 && fstat(fd, &st) == 0 && st.st_size == 0;
            if (fd >= 0)
                close(fd);
        }
        ltp_check("OPENAT_TRUNC", ok);
    }

    /* ---- openat: O_APPEND ---- */
    {
        int fd = openat(dirfd, "open_append", O_RDWR | O_CREAT | O_TRUNC, 0644);
        char buf[16] = {0};
        ssize_t n = 0;

        ok = fd >= 0 && write_all(fd, "hello", 5) == 0;
        if (fd >= 0)
            close(fd);
        if (ok) {
            fd = openat(dirfd, "open_append", O_WRONLY | O_APPEND, 0644);
            ok = fd >= 0 && lseek(fd, 0, SEEK_SET) == 0 &&
                 write_all(fd, "world", 5) == 0;
            if (fd >= 0)
                close(fd);
        }
        if (ok && make_path(p1, sizeof(p1), base, "open_append")) {
            ok = read_file_exact(p1, buf, sizeof(buf), &n) == 0 &&
                 n == 10 && memcmp(buf, "helloworld", 10) == 0;
        } else {
            ok = 0;
        }
        ltp_check("OPENAT_APPEND", ok);
    }

    /* ---- openat: ENOENT ---- */
    {
        int fd;

        errno = 0;
        fd = openat(dirfd, "does_not_exist", O_RDONLY, 0);
        ok = fd == -1 && errno == ENOENT;
        if (fd >= 0)
            close(fd);
        ltp_check("OPENAT_ENOENT", ok);
    }

    /* ---- pread64 / pwrite64 offset preservation ---- */
    {
        int fd = openat(dirfd, "pio", O_RDWR | O_CREAT | O_TRUNC, 0644);
        char buf[8] = {0};
        off_t pos_before, pos_after_pw, pos_after_pr;
        ssize_t n;

        ok = fd >= 0 && write_all(fd, "abcdefgh", 8) == 0 &&
             lseek(fd, 2, SEEK_SET) == 2;
        if (ok) {
            pos_before = lseek(fd, 0, SEEK_CUR);
            n = pwrite(fd, "XY", 2, 4);
            pos_after_pw = lseek(fd, 0, SEEK_CUR);
            ok = pos_before == 2 && n == 2 && pos_after_pw == 2;
        }
        if (ok) {
            n = pread(fd, buf, 4, 3);
            pos_after_pr = lseek(fd, 0, SEEK_CUR);
            ok = n == 4 && memcmp(buf, "dXYg", 4) == 0 && pos_after_pr == 2;
        }
        if (fd >= 0)
            close(fd);
        ltp_check("PREAD_PWRITE_OFFSET", ok);
    }

    /* ---- lseek SEEK_SET / SEEK_CUR / SEEK_END ---- */
    {
        int fd = openat(dirfd, "seek", O_RDWR | O_CREAT | O_TRUNC, 0644);
        char c = 0;

        ok = fd >= 0 && write_all(fd, "0123456789", 10) == 0 &&
             lseek(fd, 0, SEEK_SET) == 0 &&
             lseek(fd, 3, SEEK_CUR) == 3 &&
             read(fd, &c, 1) == 1 && c == '3' &&
             lseek(fd, -2, SEEK_END) == 8 &&
             read(fd, &c, 1) == 1 && c == '8' &&
             lseek(fd, 0, SEEK_END) == 10;
        if (fd >= 0)
            close(fd);
        ltp_check("LSEEK_SET_CUR_END", ok);
    }

    /* ---- lseek on pipe -> ESPIPE ---- */
    {
        int pf[2] = {-1, -1};

        ok = pipe(pf) == 0;
        if (ok) {
            errno = 0;
            ok = lseek(pf[0], 0, SEEK_SET) == -1 && errno == ESPIPE;
            close(pf[0]);
            close(pf[1]);
        }
        ltp_check("LSEEK_PIPE_ESPIPE", ok);
    }

    /* ---- ftruncate / truncate ---- */
    {
        int fd = openat(dirfd, "trunc", O_RDWR | O_CREAT | O_TRUNC, 0644);
        struct stat st;
        char c = 0;

        ok = fd >= 0 && make_path(p1, sizeof(p1), base, "trunc") &&
             write_all(fd, "abcdef", 6) == 0 &&
             ftruncate(fd, 3) == 0 &&
             fstat(fd, &st) == 0 && st.st_size == 3 &&
             ftruncate(fd, 8) == 0 &&
             fstat(fd, &st) == 0 && st.st_size == 8 &&
             pread(fd, &c, 1, 7) == 1 && c == '\0';
        if (fd >= 0)
            close(fd);
        if (ok) {
            ok = truncate(p1, 2) == 0 &&
                 stat(p1, &st) == 0 && st.st_size == 2;
        }
        ltp_check("FTRUNCATE_TRUNCATE", ok);
    }

    /* ---- stat / fstat / fstatat / lstat ---- */
    {
        int fd = openat(dirfd, "stat_f", O_RDWR | O_CREAT | O_TRUNC, 0644);
        struct stat st1, st2, st3, st4;

        ok = fd >= 0 && make_path(p1, sizeof(p1), base, "stat_f") &&
             make_path(p2, sizeof(p2), base, "stat_sym") &&
             write_all(fd, "12345", 5) == 0 &&
             fstat(fd, &st1) == 0 && S_ISREG(st1.st_mode) && st1.st_size == 5 &&
             stat(p1, &st2) == 0 && st2.st_size == 5 &&
             fstatat(dirfd, "stat_f", &st3, 0) == 0 && st3.st_size == 5;
        if (fd >= 0)
            close(fd);
        if (ok) {
            ok = symlink(p1, p2) == 0 &&
                 lstat(p2, &st1) == 0 && S_ISLNK(st1.st_mode) &&
                 fstatat(dirfd, "stat_sym", &st2, AT_SYMLINK_NOFOLLOW) == 0 &&
                 S_ISLNK(st2.st_mode) &&
                 stat(p2, &st3) == 0 && S_ISREG(st3.st_mode) && st3.st_size == 5 &&
                 fstatat(dirfd, "stat_sym", &st4, 0) == 0 &&
                 S_ISREG(st4.st_mode) && st4.st_size == 5;
        }
        ltp_check("STAT_FSTAT_FSTATAT_LSTAT", ok);
    }

    /* ---- mkdir / rmdir (EEXIST, ENOTEMPTY) ---- */
    {
        int fd;

        ok = make_path(p1, sizeof(p1), base, "sub") &&
             make_path(p2, sizeof(p2), base, "sub/inner") &&
             mkdir(p1, 0755) == 0;
        if (ok) {
            errno = 0;
            ok = mkdir(p1, 0755) == -1 && errno == EEXIST;
        }
        if (ok) {
            fd = open(p2, O_RDWR | O_CREAT | O_TRUNC, 0644);
            ok = fd >= 0;
            if (fd >= 0)
                close(fd);
        }
        if (ok) {
            errno = 0;
            ok = rmdir(p1) == -1 && errno == ENOTEMPTY;
        }
        if (ok) {
            ok = unlink(p2) == 0 && rmdir(p1) == 0;
        }
        ltp_check("MKDIR_RMDIR_ERRORS", ok);
    }

    /* ---- getdents64 ---- */
    {
        int fda = openat(dirfd, "gd_a", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        int fdb = openat(dirfd, "gd_b", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        int dfd = -1;
        char buf[4096];
        int found_dot = 0, found_dotdot = 0, found_a = 0, found_b = 0;
        long nread;

        if (fda >= 0)
            close(fda);
        if (fdb >= 0)
            close(fdb);
        ok = fda >= 0 && fdb >= 0;
        if (ok) {
            dfd = open(base, O_RDONLY | O_DIRECTORY);
            ok = dfd >= 0;
        }
        if (ok) {
            while ((nread = syscall(SYS_getdents64, dfd, buf, sizeof(buf))) > 0) {
                long pos = 0;

                while (pos < nread) {
                    struct ltp_dirent64 *d = (struct ltp_dirent64 *)(buf + pos);

                    if (d->d_reclen == 0)
                        break;
                    if (strcmp(d->d_name, ".") == 0)
                        found_dot = 1;
                    else if (strcmp(d->d_name, "..") == 0)
                        found_dotdot = 1;
                    else if (strcmp(d->d_name, "gd_a") == 0)
                        found_a = 1;
                    else if (strcmp(d->d_name, "gd_b") == 0)
                        found_b = 1;
                    pos += d->d_reclen;
                }
            }
            close(dfd);
            ok = nread == 0 && found_dot && found_dotdot && found_a && found_b;
        }
        ltp_check("GETDENTS64_LISTING", ok);
    }

    /* ---- unlink ---- */
    {
        int fd = openat(dirfd, "ul_f", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        struct stat st;

        if (fd >= 0)
            close(fd);
        ok = fd >= 0 && make_path(p1, sizeof(p1), base, "ul_f") &&
             unlink(p1) == 0;
        if (ok) {
            errno = 0;
            ok = stat(p1, &st) == -1 && errno == ENOENT;
        }
        ltp_check("UNLINK_ENOENT", ok);
    }

    /* ---- rename ---- */
    {
        int fd = openat(dirfd, "ren_src", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        char buf[16] = {0};
        ssize_t n = 0;
        struct stat st;

        ok = fd >= 0 && write_all(fd, "moved", 5) == 0;
        if (fd >= 0)
            close(fd);
        if (ok && make_path(p1, sizeof(p1), base, "ren_src") &&
            make_path(p2, sizeof(p2), base, "ren_dst")) {
            ok = rename(p1, p2) == 0;
            if (ok) {
                errno = 0;
                ok = stat(p1, &st) == -1 && errno == ENOENT &&
                     read_file_exact(p2, buf, sizeof(buf), &n) == 0 &&
                     n == 5 && memcmp(buf, "moved", 5) == 0;
            }
        } else {
            ok = 0;
        }
        ltp_check("RENAME_BASIC", ok);
    }

    /* ---- renameat2 (RENAME_NOREPLACE) ---- */
    {
        int fda = openat(dirfd, "ren2_a", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        int fdb = openat(dirfd, "ren2_b", O_WRONLY | O_CREAT | O_TRUNC, 0644);

        if (fda >= 0)
            close(fda);
        if (fdb >= 0)
            close(fdb);
        ok = fda >= 0 && fdb >= 0;
        if (ok) {
            errno = 0;
            ok = renameat2(dirfd, "ren2_a", dirfd, "ren2_b",
                           RENAME_NOREPLACE) == -1 && errno == EEXIST;
        }
        if (ok) {
            ok = renameat2(dirfd, "ren2_a", dirfd, "ren2_c",
                           RENAME_NOREPLACE) == 0;
        }
        ltp_check("RENAMEAT2_NOREPLACE", ok);
    }

    /* ---- symlink / readlink ---- */
    {
        char target[] = "sym_tgt";
        char rbuf[64];
        ssize_t n;

        ok = make_path(p1, sizeof(p1), base, "sym_lnk");
        if (ok) {
            memset(rbuf, 0, sizeof(rbuf));
            ok = symlink(target, p1) == 0;
        }
        if (ok) {
            n = readlink(p1, rbuf, sizeof(rbuf) - 1);
            ok = n == (ssize_t)strlen(target) &&
                 memcmp(rbuf, target, strlen(target)) == 0;
        }
        ltp_check("SYMLINK_READLINK", ok);
    }

    /* ---- link (hard link) ---- */
    {
        int fd = openat(dirfd, "hl_a", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        char buf[16] = {0};
        ssize_t n = 0;
        struct stat st;

        ok = fd >= 0 && write_all(fd, "linked", 6) == 0;
        if (fd >= 0)
            close(fd);
        if (ok && make_path(p1, sizeof(p1), base, "hl_a") &&
            make_path(p2, sizeof(p2), base, "hl_b")) {
            ok = link(p1, p2) == 0 &&
                 stat(p2, &st) == 0 && st.st_nlink >= 2 &&
                 unlink(p1) == 0 &&
                 read_file_exact(p2, buf, sizeof(buf), &n) == 0 &&
                 n == 6 && memcmp(buf, "linked", 6) == 0;
        } else {
            ok = 0;
        }
        ltp_check("LINK_HARDLINK", ok);
    }

    /* ---- dup / dup2 / dup3 (O_CLOEXEC) ---- */
    {
        int fd = openat(dirfd, "dup_f", O_RDWR | O_CREAT | O_TRUNC, 0644);
        int fd_dup = -1, fd_dup2 = -1, fd_dup3 = -1;
        int flags;
        char c = 0;

        ok = fd >= 0 && write_all(fd, "012345", 6) == 0 &&
             lseek(fd, 0, SEEK_SET) == 0;
        if (ok) {
            fd_dup = dup(fd);
            ok = fd_dup >= 0 && read(fd_dup, &c, 1) == 1 && c == '0' &&
                 lseek(fd, 0, SEEK_CUR) == 1;
        }
        if (ok) {
            int want = fd_dup + 5;

            fd_dup2 = dup2(fd, want);
            flags = fd_dup2 >= 0 ? fcntl(fd_dup2, F_GETFD) : -1;
            ok = fd_dup2 == want && flags >= 0 && (flags & FD_CLOEXEC) == 0 &&
                 dup2(fd_dup2, fd_dup2) == fd_dup2;
        }
        if (ok) {
            int want3 = fd_dup2 + 1;

            fd_dup3 = dup3(fd, want3, O_CLOEXEC);
            flags = fd_dup3 >= 0 ? fcntl(fd_dup3, F_GETFD) : -1;
            errno = 0;
            ok = fd_dup3 == want3 && flags >= 0 && (flags & FD_CLOEXEC) != 0 &&
                 dup3(fd_dup3, fd_dup3, O_CLOEXEC) == -1 && errno == EINVAL;
        }
        if (fd_dup3 >= 0)
            close(fd_dup3);
        if (fd_dup2 >= 0)
            close(fd_dup2);
        if (fd_dup >= 0)
            close(fd_dup);
        if (fd >= 0)
            close(fd);
        ltp_check("DUP_DUP2_DUP3_CLOEXEC", ok);
    }

    /* ---- getcwd / chdir / fchdir ---- */
    {
        char cur[256] = {0};

        ok = saved_cwd_fd >= 0 && chdir(base) == 0 &&
             getcwd(cur, sizeof(cur)) != NULL && strcmp(cur, base) == 0 &&
             fchdir(saved_cwd_fd) == 0 &&
             getcwd(cur, sizeof(cur)) != NULL && strcmp(cur, orig_cwd) == 0;
        ltp_check("GETCWD_CHDIR_FCHDIR", ok);
    }

    /* ---- umask ---- */
    {
        mode_t prev;
        int fd;
        struct stat st;

        umask(0077);
        prev = umask(0022);
        fd = openat(dirfd, "umask_f", O_WRONLY | O_CREAT | O_TRUNC, 0666);
        ok = prev == 0077 && fd >= 0 && fstat(fd, &st) == 0 &&
             (st.st_mode & 0777) == 0644;
        if (fd >= 0)
            close(fd);
        umask(saved_umask);
        ltp_check("UMASK_CREATE_MODE", ok);
    }

    /* ---- access / faccessat ---- */
    {
        int fd = openat(dirfd, "acc_f", O_WRONLY | O_CREAT | O_TRUNC, 0644);

        if (fd >= 0)
            close(fd);
        ok = fd >= 0 && make_path(p1, sizeof(p1), base, "acc_f") &&
             make_path(p3, sizeof(p3), base, "acc_missing") &&
             access(p1, F_OK) == 0 &&
             faccessat(dirfd, "acc_f", F_OK, 0) == 0;
        if (ok) {
            errno = 0;
            ok = access(p3, F_OK) == -1 && errno == ENOENT;
        }
        ltp_check("ACCESS_FACCESSAT", ok);
    }

    /* ---- chmod / fchmod ---- */
    {
        int fd = openat(dirfd, "chmod_f", O_RDWR | O_CREAT | O_TRUNC, 0644);
        struct stat st;

        ok = fd >= 0 && make_path(p1, sizeof(p1), base, "chmod_f") &&
             chmod(p1, 0640) == 0 &&
             stat(p1, &st) == 0 && (st.st_mode & 0777) == 0640 &&
             fchmod(fd, 0600) == 0 &&
             fstat(fd, &st) == 0 && (st.st_mode & 0777) == 0600;
        if (fd >= 0)
            close(fd);
        ltp_check("CHMOD_FCHMOD", ok);
    }

    close(dirfd);
    if (saved_cwd_fd >= 0) {
        (void)fchdir(saved_cwd_fd);
        close(saved_cwd_fd);
    }
    umask(saved_umask);
    cleanup_dir(base);

    return ltp_done();
}
