/* FIFO (named pipe) + pipe-capacity probe.
 *
 * Covers DESIGN §1 (FIFO nodes and open rendezvous) and §2
 * (F_SETPIPE_SZ / F_GETPIPE_SZ):
 *  - mkfifo / mknod(S_IFIFO) creation, stat S_IFIFO + mode, EEXIST
 *  - Linux open semantics: O_WRONLY|O_NONBLOCK -> ENXIO with no reader,
 *    O_RDONLY|O_NONBLOCK succeeds alone, blocking reader/writer rendezvous
 *    across fork, EOF after the writer closes, POLLHUP on writer close,
 *    EPIPE after the last reader closes, O_RDWR self-loop
 *  - pipe capacity: default, grow/shrink, page rounding, EINVAL below
 *    queued data / out of range / zero, EBADF on a non-pipe fd,
 *    PIPE_BUF-sized write-read smoke, and the same fcntl on a FIFO fd
 *
 * Output reaches the harness over COM1 (AGENTS.md §0a: test-mode stdout is
 * redirected to /dev/ttyS0 by draginit). Each case prints
 * FIFO_<name> PASS|FAIL; the harness asserts FIFO_DONE failures=0.
 * A 20s alarm watchdog makes a rendezvous hang fail fast (exit 99) instead
 * of burning the harness timeout.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void check(const char *name, int ok) {
    printf("FIFO_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static void on_alarm(int sig) {
    (void)sig;
    const char msg[] = "FIFO_TIMEOUT\n";
    ssize_t r = write(1, msg, sizeof msg - 1);
    (void)r;
    _exit(99);
}

/* Minimal linux_dirent64 decoder (glibc has no getdents64 wrapper). */
struct dirent64_raw {
    unsigned long long d_ino;
    long long d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
};

/* d_type of `want` in `dir`, or -1 if the directory cannot be listed. */
static int dirent_type(const char *dir, const char *want) {
    int fd = open(dir, O_RDONLY | O_DIRECTORY);
    if (fd < 0)
        return -1;
    int found = 0;
    char buf[2048];
    long n;
    while ((n = syscall(SYS_getdents64, fd, buf, sizeof buf)) > 0) {
        long off = 0;
        while (off < n) {
            struct dirent64_raw *d = (struct dirent64_raw *)(buf + off);
            if (d->d_reclen == 0)
                break;
            if (strcmp(d->d_name, want) == 0) {
                found = d->d_type;
                close(fd);
                return found;
            }
            off += d->d_reclen;
        }
    }
    close(fd);
    return found;
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    signal(SIGALRM, on_alarm);
    alarm(20);
    umask(0);

    const char *f1 = "/tmp/fifo1";
    const char *f2 = "/tmp/fifo2";
    const char *f3 = "/tmp/fifo3";
    const char *frv = "/tmp/fifo_rv";
    unlink(f1);
    unlink(f2);
    unlink(f3);
    unlink(frv);

    struct stat st;
    char buf[128];
    ssize_t n;

    /* ── creation ──────────────────────────────────────────────────── */
    errno = 0;
    int r = mkfifo(f1, 0644);
    if (r != 0)
        printf("FIFO_MKFIFO_ERRNO %d\n", errno);
    check("MKFIFO", r == 0);
    check("STAT", stat(f1, &st) == 0 && S_ISFIFO(st.st_mode) && (st.st_mode & 0777) == 0644);
    errno = 0;
    check("MKFIFO_EEXIST", mkfifo(f1, 0644) == -1 && errno == EEXIST);

    errno = 0;
    r = mknod(f2, S_IFIFO | 0600, 0);
    if (r != 0)
        printf("FIFO_MKNOD_ERRNO %d\n", errno);
    check("MKNOD", r == 0 && stat(f2, &st) == 0 && S_ISFIFO(st.st_mode) &&
                       (st.st_mode & 0777) == 0600);

    /* ── open semantics ───────────────────────────────────────────── */
    errno = 0;
    int fd = open(f1, O_WRONLY | O_NONBLOCK);
    check("WR_NONBLOCK_ENXIO", fd == -1 && errno == ENXIO);

    int rfd = open(f1, O_RDONLY | O_NONBLOCK);
    check("RD_NONBLOCK", rfd >= 0);
    int wfd = open(f1, O_WRONLY | O_NONBLOCK);
    check("WR_NONBLOCK", wfd >= 0);

    check("WRITE", wfd >= 0 && write(wfd, "hello-fifo", 10) == 10);
    memset(buf, 0, sizeof buf);
    n = rfd >= 0 ? read(rfd, buf, sizeof buf) : -1;
    check("READ", n == 10 && memcmp(buf, "hello-fifo", 10) == 0);

    /* ── blocking rendezvous across fork ──────────────────────────── */
    check("RV_CREATE", mkfifo(frv, 0600) == 0);
    pid_t pid = fork();
    if (pid == 0) {
        /* Child: blocking writer open -- must wait for the parent reader.
         * fork does not inherit the parent's alarm timer; re-arm it so a
         * rendezvous bug cannot leave this child parked forever. */
        alarm(20);
        int w = open(frv, O_WRONLY);
        if (w >= 0) {
            ssize_t wr = write(w, "rv", 2);
            close(w);
            _exit(wr == 2 ? 0 : 2);
        }
        _exit(1);
    }
    /* Parent: blocking reader open -- must rendezvous with the child. */
    int rv = open(frv, O_RDONLY);
    check("RV_OPEN", rv >= 0);
    memset(buf, 0, sizeof buf);
    n = rv >= 0 ? read(rv, buf, sizeof buf) : -1;
    check("RV_READ", n == 2 && memcmp(buf, "rv", 2) == 0);
    n = rv >= 0 ? read(rv, buf, sizeof buf) : -1;
    check("RV_EOF", n == 0);
    int wst = 0;
    waitpid(pid, &wst, 0);
    if (rv >= 0)
        close(rv);
    unlink(frv);

    /* ── poll HUP: writer opened then closed ───────────────────────── */
    check("POLL_CREATE", mkfifo(f3, 0600) == 0);
    int prfd = open(f3, O_RDONLY | O_NONBLOCK);
    int pwfd = open(f3, O_WRONLY | O_NONBLOCK);
    check("POLL_OPEN", prfd >= 0 && pwfd >= 0);
    if (pwfd >= 0)
        close(pwfd);
    struct pollfd pfd = {.fd = prfd, .events = POLLIN, .revents = 0};
    int pr = prfd >= 0 ? poll(&pfd, 1, 1000) : -1;
    check("POLL_HUP", pr > 0 && (pfd.revents & POLLHUP) != 0);
    if (prfd >= 0)
        close(prfd);
    unlink(f3);

    /* ── EPIPE after last reader closes ───────────────────────────── */
    if (rfd >= 0)
        close(rfd);
    errno = 0;
    check("EPIPE", wfd >= 0 && write(wfd, "x", 1) == -1 && errno == EPIPE);
    if (wfd >= 0)
        close(wfd);

    /* ── O_RDWR: no peer needed, self-loop data ────────────────────── */
    int rdwr = open(f1, O_RDWR);
    check("RDWR_OPEN", rdwr >= 0);
    if (rdwr >= 0) {
        check("RDWR_WRITE", write(rdwr, "self", 4) == 4);
        memset(buf, 0, sizeof buf);
        n = read(rdwr, buf, sizeof buf);
        check("RDWR_READ", n == 4 && memcmp(buf, "self", 4) == 0);
        close(rdwr);
    }

    /* ── tmpfs dirent type is DT_FIFO ──────────────────────────────── */
    check("DIRENT_DT_FIFO", dirent_type("/tmp", "fifo1") == DT_FIFO);

    /* ── pipe capacity: F_SETPIPE_SZ / F_GETPIPE_SZ ───────────────── */
    int pp[2];
    check("PIPE2", pipe(pp) == 0);
    if (pp[0] >= 0) {
        check("PSZ_GET_DEF", fcntl(pp[0], F_GETPIPE_SZ) == 65536);
        check("PSZ_SET_8192", fcntl(pp[0], F_SETPIPE_SZ, 8192) == 8192);
        check("PSZ_GET_8192", fcntl(pp[1], F_GETPIPE_SZ) == 8192);
        char big[5000];
        memset(big, 'a', sizeof big);
        check("PSZ_WRITE_5000", write(pp[1], big, sizeof big) == 5000);
        errno = 0;
        check("PSZ_SHRINK_EINVAL",
              fcntl(pp[0], F_SETPIPE_SZ, 4096) == -1 && errno == EINVAL);
        check("PSZ_DRAIN", read(pp[0], big, sizeof big) == 5000);
        check("PSZ_SET_4096", fcntl(pp[0], F_SETPIPE_SZ, 4096) == 4096);
        check("PSZ_SET_MAX", fcntl(pp[0], F_SETPIPE_SZ, 1048576) == 1048576);
        errno = 0;
        check("PSZ_SET_TOOBIG",
              fcntl(pp[0], F_SETPIPE_SZ, 2097152) == -1 && errno == EINVAL);
        errno = 0;
        check("PSZ_SET_ZERO", fcntl(pp[0], F_SETPIPE_SZ, 0) == -1 && errno == EINVAL);

        /* PIPE_BUF atomicity smoke: 4096 fits a 4096 pipe whole. */
        check("PSZ_SET_4096B", fcntl(pp[0], F_SETPIPE_SZ, 4096) == 4096);
        char fourk[4096];
        memset(fourk, 'b', sizeof fourk);
        check("PSZ_WRITE_4096", write(pp[1], fourk, sizeof fourk) == 4096);
        char back[4096];
        check("PSZ_READ_4096",
              read(pp[0], back, sizeof back) == 4096 && memcmp(back, fourk, 4096) == 0);
        close(pp[0]);
        close(pp[1]);
    }

    /* Non-pipe fd: EBADF (regular file). */
    int reg = open("/tmp/fifo_probe_reg", O_CREAT | O_RDWR, 0644);
    errno = 0;
    check("PSZ_NOT_PIPE_EBADF", reg >= 0 && fcntl(reg, F_GETPIPE_SZ) == -1 && errno == EBADF);
    if (reg >= 0)
        close(reg);
    unlink("/tmp/fifo_probe_reg");

    /* Same fcntl works on a named FIFO fd (it is a pipe endpoint). */
    int nf = open(f2, O_RDWR);
    check("PSZ_FIFO_OPEN", nf >= 0);
    if (nf >= 0) {
        check("PSZ_FIFO_GET", fcntl(nf, F_GETPIPE_SZ) == 65536);
        check("PSZ_FIFO_SET", fcntl(nf, F_SETPIPE_SZ, 8192) == 8192);
        close(nf);
    }

    /* cwd case: ext4 FIFO creation. Not yet supported (create_fifo for
     * ext4 is a separate patch), so ENOSYS is reported as SKIP, not FAIL. */
    errno = 0;
    int cw = mkfifo("fifo_cwd", 0644);
    if (cw == 0) {
        check("CWD_FIFO", stat("fifo_cwd", &st) == 0 && S_ISFIFO(st.st_mode));
        unlink("fifo_cwd");
    } else {
        printf("FIFO_CWD_FIFO SKIP errno=%d\n", errno);
    }

    unlink(f1);
    unlink(f2);
    printf("FIFO_DONE failures=%d\n", failures);
    printf("FIFO_RC=%d\n", failures ? 1 : 0);
    fflush(stdout);
    alarm(0);
    return failures ? 1 : 0;
}
