/* correctness_probe.c — RED-first coverage for the correctness/capability
 * batch taken from Ferrite:
 *   utimensat(280) real impl (+ futimens, utimes 235, futimesat 261)
 *   rt_sigpending(127) / rt_sigtimedwait(128)
 *   setfsuid(122) / setfsgid(123)
 *   splice(275) / tee(276) / vmsplice(278)
 *   /dev/kmsg (char 1:11, userspace write->read round-trip)
 *   pidfd_open(434) / pidfd_send_signal(424)
 *   process_vm_readv(310) / process_vm_writev(311)
 * Prints COR_<PHASE> PASS/FAIL + COR_DONE failures=N; exit 0 iff clean.
 * Host-validated expectations (sigtimedwait timeout -> EAGAIN, etc.).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef __NR_rt_sigpending
#define __NR_rt_sigpending 127
#define __NR_rt_sigtimedwait 128
#define __NR_setfsuid 122
#define __NR_setfsgid 123
#define __NR_utimes 235
#define __NR_futimesat 261
#define __NR_utimensat 280
#define __NR_splice 275
#define __NR_tee 276
#define __NR_vmsplice 278
#define __NR_process_vm_readv 310
#define __NR_process_vm_writev 311
#define __NR_pidfd_send_signal 424
#define __NR_pidfd_open 434
#endif

#ifndef AT_FDCWD
#define AT_FDCWD (-100)
#endif
#ifndef UTIME_NOW
#define UTIME_NOW 1073741823L
#endif
#ifndef UTIME_OMIT
#define UTIME_OMIT 1073741822L
#endif

static int failures;
static void check(const char *name, int ok) {
    printf("COR_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static volatile sig_atomic_t got_usr1;
static void on_usr1(int sig) {
    (void)sig;
    got_usr1 = 1;
}

int main(void) {
    /* ---- utimensat family ---- */
    {
        int fd = open("/tmp/corr_ut.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
        int ok = fd >= 0;
        if (ok)
            ok = write(fd, "x", 1) == 1;
        struct timespec ts[2] = { { 1000000000, 123456000 }, { 1200000000, 654000000 } };
        int rc = ok ? syscall(__NR_utimensat, AT_FDCWD, "/tmp/corr_ut.txt", ts, 0) : -1;
        struct stat st;
        int src = ok ? stat("/tmp/corr_ut.txt", &st) : -1;
        printf("DBG utimensat rc=%d errno=%d atime=%lld.%09lld mtime=%lld.%09lld\n", rc, errno,
               (long long)st.st_atime, (long long)st.st_atim.tv_nsec,
               (long long)st.st_mtime, (long long)st.st_mtim.tv_nsec);
        fflush(stdout);
        ok = ok && rc == 0 && src == 0 && st.st_atime == 1000000000 &&
             st.st_atim.tv_nsec == 123456000 && st.st_mtime == 1200000000 &&
             st.st_mtim.tv_nsec == 654000000;
        check("UTIMENSAT_SET", ok);

        /* UTIME_OMIT on atime: only mtime changes */
        struct timespec ts2[2] = { { 0, UTIME_OMIT }, { 1300000000, 0 } };
        rc = ok ? syscall(__NR_utimensat, AT_FDCWD, "/tmp/corr_ut.txt", ts2, 0) : -1;
        src = ok ? stat("/tmp/corr_ut.txt", &st) : -1;
        ok = ok && rc == 0 && src == 0 && st.st_mtime == 1300000000 &&
             st.st_mtim.tv_nsec == 0 && st.st_atime == 1000000000;
        check("UTIMENSAT_OMIT", ok);

        /* UTIME_NOW on mtime via futimens(); atime omitted */
        struct timespec ts3[2] = { { 0, UTIME_OMIT }, { 0, UTIME_NOW } };
        {
            errno = 0;
            long raw1 = syscall(__NR_utimensat, fd, "", ts3, 0x1000 /*AT_EMPTY_PATH*/);
            int re1 = errno;
            errno = 0;
            long raw2 = syscall(__NR_utimensat, fd, NULL, ts3, 0x1000);
            int re2 = errno;
            printf("DBG utimensat_empty raw_empty=%ld/%d raw_null=%ld/%d\n", raw1, re1, raw2, re2);
            fflush(stdout);
        }
        struct timeval before_tv;
        gettimeofday(&before_tv, NULL);
        rc = ok ? futimens(fd, ts3) : -1;
        int fut_errno = errno;
        src = ok ? stat("/tmp/corr_ut.txt", &st) : -1;
        long long now_sec = (long long)before_tv.tv_sec;
        printf("DBG futimens rc=%d errno=%d mtime=%lld atime=%lld now=%lld\n", rc, fut_errno,
               (long long)st.st_mtime, (long long)st.st_atime, now_sec);
        fflush(stdout);
        ok = ok && rc == 0 && src == 0 && st.st_mtime >= now_sec &&
             st.st_mtime <= now_sec + 2 && st.st_atime == 1000000000;
        check("FUTIMENS_NOW", ok);
        ok = fd >= 0; /* de-cascade: later phases judge themselves */

        /* legacy utimes() + futimesat() */
        struct timeval tvs[2] = { { 1400000000, 500000 }, { 1500000000, 250000 } };
        rc = ok ? syscall(__NR_utimes, "/tmp/corr_ut.txt", tvs) : -1;
        src = ok ? stat("/tmp/corr_ut.txt", &st) : -1;
        printf("DBG utimes rc=%d atime=%lld.%09lld mtime=%lld.%09lld\n", rc,
               (long long)st.st_atime, (long long)st.st_atim.tv_nsec,
               (long long)st.st_mtime, (long long)st.st_mtim.tv_nsec);
        fflush(stdout);
        ok = ok && rc == 0 && src == 0 && st.st_atime == 1400000000 &&
             st.st_atim.tv_nsec == 500000000 && st.st_mtime == 1500000000 &&
             st.st_mtim.tv_nsec == 250000000;
        check("UTIMES_LEGACY", ok);
        ok = fd >= 0;

        struct timeval tvs2[2] = { { 1600000000, 0 }, { 1700000000, 0 } };
        rc = ok ? syscall(__NR_futimesat, AT_FDCWD, "/tmp/corr_ut.txt", tvs2) : -1;
        src = ok ? stat("/tmp/corr_ut.txt", &st) : -1;
        ok = ok && rc == 0 && src == 0 && st.st_atime == 1600000000 && st.st_mtime == 1700000000;
        check("FUTIMESAT", ok);

        /* validation */
        struct timespec bad1[2] = { { 1000000000, 1000000000 }, { 1000000000, 0 } };
        errno = 0;
        int b1 = syscall(__NR_utimensat, AT_FDCWD, "/tmp/corr_ut.txt", bad1, 0);
        int e1 = errno;
        struct timespec bad2[2] = { { -2, 0 }, { 1000000000, 0 } };
        errno = 0;
        int b2 = syscall(__NR_utimensat, AT_FDCWD, "/tmp/corr_ut.txt", bad2, 0);
        int e2 = errno;
        errno = 0;
        int b3 = syscall(__NR_utimensat, AT_FDCWD, "/tmp/corr_nope_xyz", ts, 0);
        int e3 = errno;
        /* b2 (tv_sec=-2) is deliberately not asserted: Linux accepts
         * pre-epoch times, DragOS rejects them (documented divergence). */
        printf("DBG utimensat_bad b1=%d/%d b2=%d/%d b3=%d/%d\n", b1, e1, b2, e2, b3, e3);
        fflush(stdout);
        check("UTIMENSAT_BAD", b1 == -1 && e1 == EINVAL && b3 == -1 && e3 == ENOENT);
        if (fd >= 0)
            close(fd);
    }

    /* ---- rt_sigpending / rt_sigtimedwait ---- */
    {
        sigset_t set;
        sigemptyset(&set);
        sigaddset(&set, SIGUSR1);
        sigprocmask(SIG_BLOCK, &set, NULL);

        struct timespec to = { 0, 100 * 1000 * 1000 };
        siginfo_t info;
        memset(&info, 0, sizeof(info));
        errno = 0;
        int r0 = syscall(__NR_rt_sigtimedwait, &set, &info, &to, 8);
        int e0 = errno;

        raise(SIGUSR1);
        unsigned long long pend = 0;
        int prc = syscall(__NR_rt_sigpending, &pend, 8);
        int bit = (pend >> (SIGUSR1 - 1)) & 1;

        memset(&info, 0, sizeof(info));
        int r1 = syscall(__NR_rt_sigtimedwait, &set, &info, NULL, 8);
        pend = 0;
        syscall(__NR_rt_sigpending, &pend, 8);
        int bit2 = (pend >> (SIGUSR1 - 1)) & 1;
        printf("DBG sigwait timeout_r=%d errno=%d pend_rc=%d bit=%d wait_r=%d si_signo=%d bit_after=%d\n",
               r0, e0, prc, bit, r1, info.si_signo, bit2);
        fflush(stdout);
        check("SIGPENDING_TIMEDWAIT", r0 == -1 && e0 == EAGAIN && prc == 0 && bit == 1 &&
              r1 == SIGUSR1 && info.si_signo == SIGUSR1 && bit2 == 0);
        sigprocmask(SIG_UNBLOCK, &set, NULL);
    }

    /* ---- setfsuid / setfsgid (running as root in harness) ---- */
    {
        long euid = (long)geteuid();
        long egid = (long)getegid();
        long q1 = syscall(__NR_setfsuid, -1);
        long prev = syscall(__NR_setfsuid, 12345);
        long q2 = syscall(__NR_setfsuid, -1);
        long restore = syscall(__NR_setfsuid, euid);
        long q3 = syscall(__NR_setfsuid, -1);
        long gprev = syscall(__NR_setfsgid, 23456);
        long grestore = syscall(__NR_setfsgid, egid);
        long gq = syscall(__NR_setfsgid, -1);
        printf("DBG fsuid q1=%ld prev=%ld q2=%ld restore=%ld q3=%ld | fsgid prev=%ld restore=%ld q=%ld (euid=%ld egid=%ld)\n",
               q1, prev, q2, restore, q3, gprev, grestore, gq, euid, egid);
        fflush(stdout);
        check("SETFSUID", q1 == euid && prev == euid && q2 == 12345 && restore == 12345 &&
              q3 == euid && gprev == egid && grestore == 23456 && gq == egid);
    }

    /* ---- splice / tee / vmsplice ---- */
    {
        int ok = 1;
        int file = open("/tmp/corr_sp.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
        ok = ok && file >= 0 && write(file, "0123456789", 10) == 10;
        int p1[2], p2[2];
        ok = ok && pipe(p1) == 0 && pipe(p2) == 0;

        loff_t off_in = 2;
        ssize_t n1 = ok ? splice(file, &off_in, p1[1], NULL, 5, 0) : -1;
        int n1_errno = errno;
        char buf[32];
        memset(buf, 0, sizeof(buf));
        ssize_t nr = ok ? read(p1[0], buf, 5) : -1;
        printf("DBG splice_fp n1=%zd errno=%d off_in=%lld nr=%zd buf=%.5s\n", n1, n1_errno,
               (long long)off_in, nr, buf);
        fflush(stdout);
        ok = ok && n1 == 5 && off_in == 7 && nr == 5 && memcmp(buf, "23456", 5) == 0;
        check("SPLICE_FILE_PIPE", ok);
        ok = file >= 0; /* de-cascade */

        loff_t off_out = 0;
        ok = ok && write(p1[1], "ABCDE", 5) == 5;
        ssize_t n2 = ok ? splice(p1[0], NULL, file, &off_out, 5, 0) : -1;
        memset(buf, 0, sizeof(buf));
        ssize_t np = ok ? pread(file, buf, 5, 0) : -1;
        printf("DBG splice_pf n2=%zd off_out=%lld np=%zd buf=%.5s\n", n2, (long long)off_out, np, buf);
        fflush(stdout);
        ok = ok && n2 == 5 && off_out == 5 && np == 5 && memcmp(buf, "ABCDE", 5) == 0;
        check("SPLICE_PIPE_FILE", ok);
        ok = file >= 0;

        /* tee: duplicate without consuming the source */
        ok = ok && write(p1[1], "XY", 2) == 2;
        ssize_t n3 = ok ? tee(p1[0], p2[1], 2, 0) : -1;
        char b1[4] = { 0 }, b2[4] = { 0 };
        ssize_t r1 = ok ? read(p1[0], b1, 2) : -1;
        ssize_t r2 = ok ? read(p2[0], b2, 2) : -1;
        ok = ok && r1 == 2 && r2 == 2;
        ok = ok && n3 == 2 && memcmp(b1, "XY", 2) == 0 && memcmp(b2, "XY", 2) == 0;
        check("SPLICE_TEE", ok);
        ok = file >= 0;

        /* pipe -> pipe move drains the source */
        ok = ok && write(p1[1], "PQ", 2) == 2;
        ssize_t n4 = ok ? splice(p1[0], NULL, p2[1], NULL, 2, 0) : -1;
        struct pollfd pfd = { p1[0], POLLIN, 0 };
        int pr = ok ? poll(&pfd, 1, 100) : -1;
        memset(buf, 0, sizeof(buf));
        ssize_t r4 = ok ? read(p2[0], buf, 2) : -1;
        ok = ok && n4 == 2 && pr == 0 && r4 == 2 && memcmp(buf, "PQ", 2) == 0;
        check("SPLICE_PIPE_PIPE", ok);
        ok = file >= 0;

        /* vmsplice + bad flags */
        struct iovec iov[2] = { { "hello ", 6 }, { "world", 5 } };
        ssize_t nv = ok ? vmsplice(p1[1], iov, 2, 0) : -1;
        memset(buf, 0, sizeof(buf));
        ssize_t rv = ok ? read(p1[0], buf, 11) : -1;
        errno = 0;
        ssize_t bv = syscall(SYS_vmsplice, p1[1], iov, 2, 0xff);
        int be = errno;
        printf("DBG splice n1=%zd n2=%zd tee=%zd move=%zd pr=%d vmsplice=%zd rv=%zd bad=%zd/%d\n",
               n1, n2, n3, n4, pr, nv, rv, bv, be);
        fflush(stdout);
        ok = ok && nv == 11 && rv == 11 && memcmp(buf, "hello world", 11) == 0;
        check("VMSPLICE", ok);
        check("VMSPLICE_BADFLAGS", bv == -1 && be == EINVAL);

        close(file);
        close(p1[0]); close(p1[1]); close(p2[0]); close(p2[1]);
    }

    /* ---- /dev/kmsg ---- */
    {
        int fd = open("/dev/kmsg", O_RDWR);
        int ok = fd >= 0;
        const char *msg = "kmsg-probe-marker\n";
        ssize_t nw = ok ? write(fd, msg, strlen(msg)) : -1;
        ok = ok && nw == (ssize_t)strlen(msg);
        ok = ok && lseek(fd, 0, SEEK_SET) >= 0;
        /* Chunk-read to EOF: the marker lands at the ring tail and boot
         * logging can push it past any single fixed-size buffer. */
        char buf[8192];
        ssize_t nr = -1;
        int found = 0;
        if (ok) {
            for (int iter = 0; iter < 64 && !found; iter++) {
                memset(buf, 0, sizeof(buf));
                nr = read(fd, buf, sizeof(buf) - 1);
                if (nr <= 0)
                    break;
                if (strstr(buf, "kmsg-probe-marker") != NULL)
                    found = 1;
            }
        }
        struct stat st;
        int src = ok ? fstat(fd, &st) : -1;
        int major = (st.st_rdev >> 8) & 0xfff;
        int minor = (st.st_rdev & 0xff) | ((st.st_rdev >> 12) & 0xfff00);
        printf("DBG kmsg nw=%zd nr=%zd found=%d src=%d rdev=%llu major=%d minor=%d mode=%o\n",
               nw, nr, found, src, (unsigned long long)st.st_rdev, major, minor, st.st_mode);
        fflush(stdout);
        ok = ok && found && src == 0 && S_ISCHR(st.st_mode) && major == 1 && minor == 11;
        check("KMSG", ok);
        if (fd >= 0)
            close(fd);
    }

    /* ---- pidfd ---- */
    {
        signal(SIGUSR1, on_usr1);
        sigset_t set;
        sigemptyset(&set);
        sigaddset(&set, SIGUSR1);
        sigprocmask(SIG_BLOCK, &set, NULL);
        got_usr1 = 0;
        int pfd = syscall(__NR_pidfd_open, getpid(), 0);
        int ok = pfd >= 0;
        int src = ok ? syscall(__NR_pidfd_send_signal, pfd, SIGUSR1, NULL, 0) : -1;
        sigprocmask(SIG_UNBLOCK, &set, NULL);
        for (int i = 0; i < 200 && !got_usr1; i++) {
            struct timespec req = { 0, 5 * 1000 * 1000 };
            nanosleep(&req, NULL);
        }
        errno = 0;
        int badpid = syscall(__NR_pidfd_open, 999999, 0);
        int bpe = errno;
        errno = 0;
        int badfd = syscall(__NR_pidfd_send_signal, 9999, SIGUSR1, NULL, 0);
        int bfe = errno;
        printf("DBG pidfd fd=%d send=%d got=%d badpid=%d/%d badfd=%d/%d\n", pfd, src,
               (int)got_usr1, badpid, bpe, badfd, bfe);
        fflush(stdout);
        ok = ok && pfd >= 0 && src == 0 && got_usr1 && badpid == -1 && bpe == ESRCH &&
             badfd == -1 && bfe == EBADF;
        check("PIDFD", ok);
        if (pfd >= 0)
            close(pfd);
    }

    /* ---- process_vm_readv/writev ---- */
    {
        int data_pipe[2], ack_pipe[2];
        int ok = pipe(data_pipe) == 0 && pipe(ack_pipe) == 0;
        pid_t child = ok ? fork() : -1;
        ok = ok && child >= 0;
        if (child == 0) {
            static char secret[64];
            strcpy(secret, "OLD-CONTENT-0123456789");
            unsigned long long addr = (unsigned long long)(uintptr_t)secret;
            if (write(data_pipe[1], &addr, sizeof(addr)) != (ssize_t)sizeof(addr))
                _exit(2);
            char ack;
            if (read(ack_pipe[0], &ack, 1) != 1)
                _exit(2);
            _exit(memcmp(secret, "NEW!", 4) == 0 ? 0 : 3);
        }
        unsigned long long addr = 0;
        ssize_t nr = ok ? read(data_pipe[0], &addr, sizeof(addr)) : -1;
        ok = ok && nr == (ssize_t)sizeof(addr) && addr != 0;
        char local[32];
        memset(local, 0, sizeof(local));
        struct iovec liov = { local, sizeof(local) - 1 };
        struct iovec riov = { (void *)(uintptr_t)addr, sizeof(local) - 1 };
        ssize_t nread = ok ? syscall(__NR_process_vm_readv, child, &liov, 1, &riov, 1, 0) : -1;
        ok = ok && nread == (ssize_t)(sizeof(local) - 1) &&
             memcmp(local, "OLD-CONTENT-0123456789", 21) == 0;
        const char *newval = "NEW!";
        struct iovec wiov = { (void *)newval, 4 };
        struct iovec woiv = { (void *)(uintptr_t)addr, 4 };
        errno = 0;
        ssize_t nwritten = ok ? syscall(__NR_process_vm_writev, child, &wiov, 1, &woiv, 1, 0) : -1;
        int werrno = errno;
        ok = ok && nwritten == 4;
        errno = 0;
        struct iovec biov = { local, 1 };
        ssize_t badr = syscall(__NR_process_vm_readv, 999999, &biov, 1, &biov, 1, 0);
        int bre = errno;
        printf("DBG pvm read=%zd local=%.21s write=%zd werrno=%d bad=%zd/%d\n", nread, local, nwritten, werrno, badr, bre);
        fflush(stdout);
        char ack = 'w';
        if (ok)
            ok = write(ack_pipe[1], &ack, 1) == 1;
        int status = 0;
        int w = ok ? (waitpid(child, &status, 0) == child && WIFEXITED(status) &&
                      WEXITSTATUS(status) == 0) : 0;
        ok = ok && w && badr == -1 && bre == ESRCH;
        check("PROCESS_VM", ok);
        close(data_pipe[0]); close(data_pipe[1]);
        close(ack_pipe[0]); close(ack_pipe[1]);
    }

    /* ---- JBD2 commit-at-sync (host-verifies COMMIT blocks in ring) ---- */
    {
        int fd = open("/tmp/corr_jbd2.txt", O_CREAT | O_RDWR | O_TRUNC, 0644);
        int ok = fd >= 0;
        char buf[8192];
        memset(buf, 'J', sizeof(buf));
        ok = ok && write(fd, buf, sizeof(buf)) == (ssize_t)sizeof(buf);
        int frc = ok ? fsync(fd) : -1;
        sync();
        char back[8192];
        memset(back, 0, sizeof(back));
        ssize_t nr = ok ? pread(fd, back, sizeof(back), 0) : -1;
        ok = ok && frc == 0 && nr == (ssize_t)sizeof(back) && back[0] == 'J' &&
             back[8191] == 'J';
        printf("DBG jbd2 fsync=%d read=%zd\n", frc, nr);
        fflush(stdout);
        check("JBD2_SYNC", ok);
        if (fd >= 0)
            close(fd);
    }

    printf("COR_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
