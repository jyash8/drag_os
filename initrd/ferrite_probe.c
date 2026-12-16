/* ferrite_probe.c — coverage for the syscall batch ported from Ferrite:
 *
 *   227 clock_settime / 164 settimeofday / 201 time
 *   36 getitimer / 37 alarm / 38 setitimer (SIGALRM delivery)
 *   135 personality
 *   295/296 preadv/pwritev, 327/328 preadv2/pwritev2
 *   326 copy_file_range, 221 fadvise64
 *   85 creat, 133 mknod, 94 lchown, 265 linkat
 *   322 execveat (dirfd-relative and AT_EMPTY_PATH forms)
 *
 * Prints FRB_<PHASE> PASS/FAIL per phase and FRB_DONE failures=N.
 * Exit code 0 iff no failures. Raw syscall numbers are used throughout so
 * the result does not depend on glibc wrappers.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef __NR_fcntl
#define __NR_fcntl 72
#define __NR_flock 73
#define __NR_getdents 78
#define __NR_utime 132
#define __NR_faccessat2 439
#endif
#ifndef __NR_getitimer
#define __NR_getitimer 36
#define __NR_alarm 37
#define __NR_setitimer 38
#define __NR_creat 85
#define __NR_lchown 94
#define __NR_mknod 133
#define __NR_personality 135
#define __NR_settimeofday 164
#define __NR_time 201
#define __NR_fadvise64 221
#define __NR_linkat 265
#define __NR_preadv 295
#define __NR_pwritev 296
#define __NR_execveat 322
#define __NR_copy_file_range 326
#define __NR_preadv2 327
#define __NR_pwritev2 328
#endif

static int failures;
static void check(const char *name, int ok) {
    printf("FRB_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static volatile sig_atomic_t got_alrm;
static void on_alrm(int sig) {
    (void)sig;
    got_alrm = 1;
}

int main(void) {
    /* ---- clock_settime / settimeofday / time -------------------------- */
    {
        struct timeval tv0, tv1;
        gettimeofday(&tv0, NULL);
        struct timespec ts = { tv0.tv_sec + 2, (long)tv0.tv_usec * 1000 };
        int rc = syscall(__NR_clock_settime, 0, &ts);
        gettimeofday(&tv1, NULL);
        long delta_ms = (tv1.tv_sec - tv0.tv_sec) * 1000 + (tv1.tv_usec - tv0.tv_usec) / 1000;
        check("CLOCK_SETTIME", rc == 0 && delta_ms >= 1500);
        /* restore wall clock via settimeofday */
        struct timeval back = { tv0.tv_sec, tv0.tv_usec };
        rc = syscall(__NR_settimeofday, &back, NULL);
        int badclk = syscall(__NR_clock_settime, 7, &ts);
        check("SETTIMEOFDAY", rc == 0 && badclk == -1 && errno == EINVAL);

        time_t stored = 0;
        time_t t = syscall(__NR_time, &stored);
        struct timeval tv2;
        gettimeofday(&tv2, NULL);
        long diff = (long)tv2.tv_sec - (long)t;
        check("TIME", t > 0 && stored == t && diff >= -1 && diff <= 1);
    }

    /* ---- alarm / getitimer / setitimer -------------------------------- */
    {
        signal(SIGALRM, on_alrm);
        got_alrm = 0;
        long prev = syscall(__NR_alarm, 1);
        struct itimerval it;
        memset(&it, 0, sizeof(it));
        long rc = syscall(__NR_getitimer, 0, &it); /* ITIMER_REAL */
        int armed = rc == 0 && it.it_value.tv_sec + it.it_value.tv_usec > 0 &&
                    it.it_value.tv_sec <= 1;
        /* wait (in user mode, via short sleeps) for SIGALRM delivery */
        for (int i = 0; i < 300 && !got_alrm; i++) {
            struct timespec req = { 0, 10 * 1000 * 1000 };
            nanosleep(&req, NULL);
        }
        long left = syscall(__NR_alarm, 0); /* disarm */
        check("ALARM", prev == 0 && armed && got_alrm);
        (void)left;

        /* setitimer with an old-value report, then disarm via zero value */
        struct itimerval nv = { { 0, 0 }, { 5, 0 } };
        struct itimerval ov;
        memset(&ov, 0x5a, sizeof(ov));
        rc = syscall(__NR_setitimer, 0, &nv, &ov);
        int old_ok = rc == 0 && ov.it_value.tv_sec == 0 && ov.it_value.tv_usec == 0;
        struct itimerval zero = { { 0, 0 }, { 0, 0 } };
        syscall(__NR_setitimer, 0, &zero, NULL);
        memset(&it, 0x5a, sizeof(it));
        syscall(__NR_getitimer, 0, &it);
        int disarmed = it.it_value.tv_sec == 0 && it.it_value.tv_usec == 0;
        check("SETITIMER", old_ok && disarmed);
        int bad = syscall(__NR_getitimer, 9, &it);
        check("GETITIMER_BAD", bad == -1 && errno == EINVAL);
    }

    /* ---- personality --------------------------------------------------- */
    {
        long q = syscall(__NR_personality, 0xffffffffUL);
        long s = syscall(__NR_personality, 0);
        errno = 0;
        long bad = syscall(__NR_personality, 0x1234);
        check("PERSONALITY", q >= 0 && s >= 0 && bad == -1 && errno == EINVAL);
    }

    /* ---- preadv / pwritev (+2 variants) -------------------------------- */
    {
        int fd = open("/tmp/frv.dat", O_CREAT | O_RDWR | O_TRUNC, 0644);
        int ok = fd >= 0;
        struct iovec wv[2] = { { "AB", 2 }, { "CDEF", 4 } };
        ssize_t nw = ok ? syscall(__NR_pwritev, fd, wv, 2, 3) : -1;
        ok = ok && nw == 6;
        char buf[16];
        memset(buf, 0, sizeof(buf));
        struct iovec rv[2] = { { buf, 2 }, { buf + 2, 4 } };
        ssize_t nr = ok ? syscall(__NR_preadv, fd, rv, 2, 3) : -1;
        ok = ok && nr == 6 && memcmp(buf, "ABCDEF", 6) == 0;
        /* preadv2/pwritev2: pos_l, pos_h, flags; unknown flag bits EOPNOTSUPP */
        struct iovec wv2[1] = { { "Z", 1 } };
        ssize_t nw2 = ok ? syscall(__NR_pwritev2, fd, wv2, 1, 0, 0, 0) : -1;
        ssize_t bad = syscall(__NR_pwritev2, fd, wv2, 1, 0, 0, 0x40000000UL);
        ok = ok && nw2 == 1 && bad == -1 && errno == EOPNOTSUPP;
        char b0 = 0;
        struct iovec rv2[1] = { { &b0, 1 } };
        ssize_t nr2 = syscall(__NR_preadv2, fd, rv2, 1, 0, 0, 0);
        ok = ok && nr2 == 1 && b0 == 'Z';
        check("PREADV_PWRITEV", ok);
        if (fd >= 0)
            close(fd);
    }

    /* ---- copy_file_range + fadvise64 ----------------------------------- */
    {
        int src = open("/tmp/fr_src.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
        int dst = open("/tmp/fr_dst.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
        int ok = src >= 0 && dst >= 0;
        if (ok)
            ok = write(src, "0123456789", 10) == 10;
        loff_t oi = 2, oo = 0;
        ssize_t n = ok ? syscall(__NR_copy_file_range, src, &oi, dst, &oo, 5, 0) : -1;
        ok = ok && n == 5 && oi == 7 && oo == 5;
        char buf[8] = { 0 };
        ok = ok && pread(dst, buf, 5, 0) == 5 && memcmp(buf, "23456", 5) == 0;
        check("COPY_FILE_RANGE", ok);
        /* fadvise: good advice succeeds on a live fd, junk advice EINVAL */
        int adv = syscall(__NR_fadvise64, src, (off_t)0, (off_t)0, 1 /* SEQUENTIAL */);
        errno = 0;
        int bad = syscall(__NR_fadvise64, src, (off_t)0, (off_t)0, 99);
        check("FADVISE64", adv == 0 && bad == -1 && errno == EINVAL);
        if (src >= 0)
            close(src);
        if (dst >= 0)
            close(dst);
    }

    /* ---- creat / mknod / lchown / linkat ------------------------------- */
    {
        int fd = syscall(__NR_creat, "/tmp/fr_creat.txt", 0644);
        int ok = fd >= 0;
        if (fd >= 0)
            close(fd);
        struct stat st;
        ok = ok && stat("/tmp/fr_creat.txt", &st) == 0 && S_ISREG(st.st_mode);

        int mk = syscall(__NR_mknod, "/tmp/fr_mknod.txt", S_IFREG | 0644, 0);
        ok = ok && mk == 0 && stat("/tmp/fr_mknod.txt", &st) == 0;

        int lc = syscall(__NR_lchown, "/tmp/fr_creat.txt", (unsigned)getuid(),
                         (unsigned)getgid());
        ok = ok && lc == 0;

        int dfd = open("/tmp", O_DIRECTORY | O_RDONLY);
        int lk = syscall(__NR_linkat, dfd, "fr_creat.txt", dfd, "fr_link.txt", 0);
        struct stat s1, s2;
        ok = ok && dfd >= 0 && lk == 0 && stat("/tmp/fr_creat.txt", &s1) == 0 &&
             stat("/tmp/fr_link.txt", &s2) == 0 && s1.st_ino == s2.st_ino &&
             s1.st_nlink == 2;
        check("CREAT_MKNOD_LINKAT", ok);
        if (dfd >= 0)
            close(dfd);
    }

    /* ---- execveat ------------------------------------------------------- */
    {
        int ok = 1;
        pid_t pid = fork();
        if (pid == 0) {
            int dfd = open("/bin", O_DIRECTORY | O_RDONLY);
            char *argv[] = { "bash", "-c", "exit 42", NULL };
            char *envp[] = { NULL };
            syscall(__NR_execveat, dfd, "bash", argv, envp, 0);
            _exit(127);
        }
        int status = 0;
        ok = pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
             WEXITSTATUS(status) == 42;
        check("EXECVEAT_DIRFD", ok);

        ok = 1;
        pid = fork();
        if (pid == 0) {
            int fd = open("/bin/bash", O_RDONLY);
            char *argv[] = { "bash", "-c", "exit 7", NULL };
            char *envp[] = { NULL };
            syscall(__NR_execveat, fd, "", argv, envp, 0x1000 /* AT_EMPTY_PATH */);
            _exit(127);
        }
        ok = pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
             WEXITSTATUS(status) == 7;
        check("EXECVEAT_EMPTY", ok);
    }

    /* ---- utime (132) ------------------------------------------------------ */
    {
        int fd = creat("/tmp/frb_utime.txt", 0644);
        if (fd >= 0)
            close(fd);
        struct {
            long actime;
            long modtime;
        } ub = { 1000000000L, 1234567890L };
        long rc = syscall(__NR_utime, "/tmp/frb_utime.txt", &ub);
        struct stat st;
        int ok = fd >= 0 && rc == 0 && stat("/tmp/frb_utime.txt", &st) == 0 &&
                 st.st_atime == 1000000000 && st.st_mtime == 1234567890;
        long rc_null = syscall(__NR_utime, "/tmp/frb_utime.txt", (void *)0);
        check("UTIME", ok && rc_null == 0);
    }

    /* ---- legacy getdents (78) ---------------------------------------------- */
    {
        mkdir("/tmp/frbdir", 0755);
        int cfd = creat("/tmp/frbdir/inner.txt", 0644);
        if (cfd >= 0)
            close(cfd);
        unsigned char buf[4096];
        int fd = open("/tmp/frbdir", O_RDONLY | O_DIRECTORY);
        long rc = fd >= 0 ? syscall(__NR_getdents, fd, buf, sizeof(buf)) : -1;
        int ok = rc > 19;
        char legacy_name[64] = "";
        if (ok) {
            unsigned reclen = buf[16] | (buf[17] << 8);
            unsigned char typ = buf[reclen - 1];
            ok = reclen >= 24 && (reclen % 8) == 0 &&
                 (typ == 0 || typ == 1 || typ == 2 || typ == 4 || typ == 6 ||
                  typ == 8 || typ == 10 || typ == 12);
            if (ok) {
                memcpy(legacy_name, buf + 18, sizeof(legacy_name) - 1);
                legacy_name[sizeof(legacy_name) - 1] = 0;
                ok = legacy_name[0] != 0;
            }
        }
        if (fd >= 0)
            close(fd);
        /* Cross-check: first name must match getdents64 on a fresh fd. */
        fd = open("/tmp/frbdir", O_RDONLY | O_DIRECTORY);
        long rc64 = fd >= 0 ? syscall(217, fd, buf, sizeof(buf)) : -1;
        if (ok && rc64 > 19) {
            ok = strcmp(legacy_name, (char *)buf + 19) == 0;
        } else {
            ok = 0;
        }
        if (fd >= 0)
            close(fd);
        check("GETDENTS_LEGACY", ok);
    }

    /* ---- faccessat mode checks ---------------------------------------------- */
    {
        int fd = creat("/tmp/frb_access.txt", 0644);
        if (fd >= 0) {
            fchmod(fd, 0000);
            close(fd);
        }
        /* Root: X_OK on a 0000 non-dir must fail EACCES; R_OK passes.
           F_OK on a missing path is ENOENT; bad flags are EINVAL. */
        long x = syscall(__NR_faccessat2, AT_FDCWD, "/tmp/frb_access.txt", 1, 0);
        int x_errno = errno;
        long r = syscall(__NR_faccessat2, AT_FDCWD, "/tmp/frb_access.txt", 4, 0);
        long miss = syscall(__NR_faccessat2, AT_FDCWD, "/tmp/frb_missing_xyz", 0, 0);
        int miss_errno = errno;
        long badf = syscall(__NR_faccessat2, AT_FDCWD, "/tmp/frb_access.txt", 4, 0x8000);
        int badf_errno = errno;
        check("FACCESSAT",
              fd >= 0 && x == -1 && x_errno == EACCES && r == 0 && miss == -1 &&
                  miss_errno == ENOENT && badf == -1 && badf_errno == EINVAL);
    }

    /* ---- byte-range locks: OFD, POSIX any-close, flock ---------------------- */
    {
        struct flock_z {
            short l_type;
            short l_whence;
            int _pad0;
            long long l_start;
            long long l_len;
            int l_pid;
            int _pad1;
        };
        enum { F_R = 0, F_W = 1, F_U = 2, OFD_SETLK = 37, OFD_GETLK = 36 };
        int ok = 1;
        int fd = creat("/tmp/frb_lock.txt", 0644);
        if (fd < 0)
            ok = 0;
        struct flock_z fl = { F_W, 0, 0, 0, 0, 0, 0 };
        long rc = ok ? syscall(__NR_fcntl, fd, OFD_SETLK, &fl) : -1;
        ok = ok && rc == 0;
        /* Child with a fresh OFD must conflict (EAGAIN). */
        pid_t pid = ok ? fork() : -1;
        if (pid == 0) {
            int cfd = open("/tmp/frb_lock.txt", O_RDWR);
            struct flock_z cfl = { F_W, 0, 0, 0, 0, 0, 0 };
            long crc = cfd >= 0 ? syscall(__NR_fcntl, cfd, OFD_SETLK, &cfl) : -2;
            _exit(crc == -1 && errno == EAGAIN ? 0 : 1);
        }
        int status = 0;
        ok = ok && pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
             WEXITSTATUS(status) == 0;
        /* OFD GETLK in parent (same OFD): no conflict. */
        fl.l_type = F_W;
        rc = ok ? syscall(__NR_fcntl, fd, OFD_GETLK, &fl) : -1;
        ok = ok && rc == 0 && fl.l_type == F_U;
        /* Unlock OFD, then POSIX via a second fd; any-close drops it. */
        fl.l_type = F_U;
        rc = ok ? syscall(__NR_fcntl, fd, OFD_SETLK, &fl) : -1;
        ok = ok && rc == 0;
        int fd2 = ok ? open("/tmp/frb_lock.txt", O_RDWR) : -1;
        struct flock_z pfl = { F_W, 0, 0, 0, 0, 0, 0 };
        rc = fd2 >= 0 ? syscall(__NR_fcntl, fd2, 6 /* F_SETLK */, &pfl) : -1;
        ok = ok && fd2 >= 0 && rc == 0;
        if (fd2 >= 0)
            close(fd2); /* any-close: drops parent POSIX lock on the inode */
        pid = ok ? fork() : -1;
        if (pid == 0) {
            int cfd = open("/tmp/frb_lock.txt", O_RDWR);
            struct flock_z cfl = { F_W, 0, 0, 0, 0, 0, 0 };
            long crc = cfd >= 0 ? syscall(__NR_fcntl, cfd, 6, &cfl) : -2;
            _exit(crc == 0 ? 0 : 1);
        }
        ok = ok && pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
             WEXITSTATUS(status) == 0;
        /* flock(2): EX|NB held by parent blocks child; UN releases. */
        ok = ok && fd >= 0 && flock(fd, LOCK_EX | LOCK_NB) == 0;
        pid = ok ? fork() : -1;
        if (pid == 0) {
            int cfd = open("/tmp/frb_lock.txt", O_RDWR);
            int frc = cfd >= 0 ? flock(cfd, LOCK_EX | LOCK_NB) : -2;
            _exit(frc == -1 && errno == EAGAIN ? 0 : 1);
        }
        ok = ok && pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
             WEXITSTATUS(status) == 0;
        ok = ok && flock(fd, LOCK_UN) == 0;
        if (fd >= 0)
            close(fd);
        check("OFD_LOCKS", ok);
    }

    printf("FRB_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
