/* LTP-derived fcntl probe -- ORIGINAL code modelling LTP semantics.
 *
 * Models (reference sources under artifacts/ltp-port/ltp-ref/):
 *   fcntl01  F_GETLK/F_SETLK/F_SETLKW on a regular file
 *   fcntl05  POSIX (F_SETLK) record locks are per-process: a second fd of
 *            the same process re-locks the range without conflict
 *   fcntl07  F_GETLK reports the pid of the process holding the lock
 *   fcntl11  F_SETLKW blocks while the range is locked and is woken by
 *            the holder's unlock (the child measures its own wait)
 *   fcntl15  F_OFD_SETLK/F_OFD_GETLK: locks belong to the open file
 *            description, so two fds of one process conflict (the
 *            reported l_pid is not asserted -- Linux reports -1, this
 *            kernel reports 0; see artifacts/abi/LTP-EXPANSION.md)
 *   fcntl16  a partial unlock splits a held range: the unlocked hole is
 *            free while the remnants still conflict
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <time.h>

#ifndef F_OFD_GETLK
#define F_OFD_GETLK 36
#define F_OFD_SETLK 37
#define F_OFD_SETLKW 38
#endif

#define LOCKFILE "/tmp/ltp_fcntl_file"

static void set_flock(struct flock *fl, short type, off_t start, off_t len)
{
    memset(fl, 0, sizeof(*fl));
    fl->l_type = type;
    fl->l_whence = SEEK_SET;
    fl->l_start = start;
    fl->l_len = len;
}

static long ms_between(const struct timespec *a, const struct timespec *b)
{
    return (b->tv_sec - a->tv_sec) * 1000 +
           (b->tv_nsec - a->tv_nsec) / 1000000;
}

int main(void)
{
    struct flock fl;
    int fd1, fd2;
    int ok;

    ltp_serial();
    alarm(30); /* watchdog: every blocking wait is bounded */

    fd1 = open(LOCKFILE, O_RDWR | O_CREAT | O_TRUNC, 0666);
    fd2 = fd1 >= 0 ? open(LOCKFILE, O_RDWR) : -1;
    if (fd1 >= 0) {
        char page[4096];

        memset(page, 'L', sizeof(page));
        write(fd1, page, sizeof(page));
    }

    /* ---- fcntl05: POSIX locks are per-process ---- */
    ok = fd1 >= 0 && fd2 >= 0;
    if (ok) {
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd1, F_SETLK, &fl) == 0;
        errno = 0;
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = ok && fcntl(fd2, F_SETLK, &fl) == 0;
        set_flock(&fl, F_UNLCK, 0, 100);
        fcntl(fd1, F_SETLK, &fl);
    }
    ltp_check("FCNTL_POSIX_SAME_PROCESS", ok);

    /* ---- fcntl01: F_GETLK ignores the caller's own lock ---- */
    ok = fd1 >= 0 && fd2 >= 0;
    if (ok) {
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd1, F_SETLK, &fl) == 0;
        errno = 0;
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = ok && fcntl(fd2, F_GETLK, &fl) == 0 && fl.l_type == F_UNLCK;
        set_flock(&fl, F_UNLCK, 0, 100);
        fcntl(fd1, F_SETLK, &fl);
    }
    ltp_check("FCNTL_POSIX_GETLK_SELF", ok);

    /* ---- fcntl15: OFD locks are per open file description ---- */
    ok = fd1 >= 0 && fd2 >= 0;
    if (ok) {
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd1, F_OFD_SETLK, &fl) == 0;
        errno = 0;
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = ok && fcntl(fd2, F_OFD_SETLK, &fl) == -1 && errno == EAGAIN;
    }
    ltp_check("FCNTL_OFD_CONFLICT", ok);

    /* ---- fcntl15: F_OFD_GETLK sees the conflict from the other fd ----
     * l_pid is deliberately not asserted: Linux reports -1 for OFD locks
     * (no owning process) while this kernel reports 0; both are
     * documented in artifacts/abi/LTP-EXPANSION.md. The conflict itself
     * (type/range) is the semantics under test. */
    ok = fd2 >= 0;
    if (ok) {
        errno = 0;
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd2, F_OFD_GETLK, &fl) == 0 && fl.l_type == F_WRLCK &&
             fl.l_start == 0 && fl.l_len == 100;
    }
    ltp_check("FCNTL_OFD_GETLK_CONFLICT", ok);
    if (fd1 >= 0) { /* release the OFD lock taken by the two checks above */
        set_flock(&fl, F_UNLCK, 0, 100);
        fcntl(fd1, F_OFD_SETLK, &fl);
    }

    /* ---- fcntl07: F_GETLK reports the holder's pid ---- */
    ok = fd1 >= 0;
    if (ok) {
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd1, F_SETLK, &fl) == 0;
    }
    if (ok) {
        pid_t pid = fork();

        if (pid == 0) {
            struct flock cfl;
            int cfd = open(LOCKFILE, O_RDWR);
            int r;

            alarm(10);
            set_flock(&cfl, F_WRLCK, 0, 100);
            r = cfd >= 0 ? fcntl(cfd, F_GETLK, &cfl) : -1;
            _exit(r == 0 && cfl.l_type == F_WRLCK &&
                          cfl.l_pid == getppid()
                      ? 0
                      : 1);
        } else if (pid > 0) {
            int sig = 0;

            ok = ltp_wait_child(pid, &sig) == 0;
        } else {
            ok = 0;
        }
    }
    ltp_check("FCNTL_GETLK_PID", ok);
    if (fd1 >= 0) {
        set_flock(&fl, F_UNLCK, 0, 100);
        fcntl(fd1, F_SETLK, &fl);
    }

    /* ---- fcntl16: a partial unlock splits the held range ---- */
    ok = fd1 >= 0 && fd2 >= 0;
    if (ok) {
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd1, F_OFD_SETLK, &fl) == 0;
        errno = 0;
        set_flock(&fl, F_WRLCK, 30, 10);
        ok = ok && fcntl(fd2, F_OFD_SETLK, &fl) == -1 && errno == EAGAIN;
        set_flock(&fl, F_UNLCK, 20, 30);
        ok = ok && fcntl(fd1, F_OFD_SETLK, &fl) == 0;
        set_flock(&fl, F_WRLCK, 30, 10);
        ok = ok && fcntl(fd2, F_OFD_SETLK, &fl) == 0;
        errno = 0;
        set_flock(&fl, F_WRLCK, 5, 5);
        ok = ok && fcntl(fd2, F_OFD_SETLK, &fl) == -1 && errno == EAGAIN;
    }
    ltp_check("FCNTL_PARTIAL_UNLOCK_SPLIT", ok);
    if (fd1 >= 0) {
        set_flock(&fl, F_UNLCK, 0, 100);
        fcntl(fd1, F_OFD_SETLK, &fl);
    }
    if (fd2 >= 0) {
        set_flock(&fl, F_UNLCK, 0, 100);
        fcntl(fd2, F_OFD_SETLK, &fl);
    }

    /* ---- fcntl11: F_SETLKW blocks, then wakes on the holder's unlock ---- */
    ok = fd1 >= 0;
    if (ok) {
        set_flock(&fl, F_WRLCK, 0, 100);
        ok = fcntl(fd1, F_SETLK, &fl) == 0;
    }
    if (ok) {
        int sync[2] = {-1, -1};
        pid_t pid = -1;

        ok = pipe(sync) == 0;
        if (ok)
            pid = fork();
        if (pid == 0) {
            struct timespec t0, t1;
            struct flock cfl;
            int cfd = open(LOCKFILE, O_RDWR);
            int r;

            alarm(10);
            close(sync[0]);
            set_flock(&cfl, F_WRLCK, 0, 100);
            if (write(sync[1], "g", 1) != 1)
                _exit(2);
            clock_gettime(CLOCK_MONOTONIC, &t0);
            r = cfd >= 0 ? fcntl(cfd, F_SETLKW, &cfl) : -1;
            clock_gettime(CLOCK_MONOTONIC, &t1);
            _exit(r == 0 && ms_between(&t0, &t1) >= 100 ? 0 : 1);
        }
        if (pid > 0) {
            char c;
            int sig = 0;

            close(sync[1]);
            ok = read(sync[0], &c, 1) == 1; /* child is at F_SETLKW */
            close(sync[0]);
            usleep(300000); /* let it park on the held lock */
            set_flock(&fl, F_UNLCK, 0, 100);
            ok = ok && fcntl(fd1, F_SETLK, &fl) == 0;
            ok = ok && ltp_wait_child(pid, &sig) == 0;
        } else if (pid < 0) {
            close(sync[0]);
            close(sync[1]);
            ok = 0;
        }
    }
    ltp_check("FCNTL_SETLKW_WAKE", ok);

    if (fd1 >= 0)
        close(fd1);
    if (fd2 >= 0)
        close(fd2);
    unlink(LOCKFILE);
    return ltp_done();
}
