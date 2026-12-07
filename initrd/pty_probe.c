/* pty_probe: PTY/TTY Linux-parity checks.
 *
 * Covers the Unix98 pty contract: locked-slave open, canonical line
 * discipline (withhold, one-line reads, erase/kill/VEOF), echo modes,
 * raw VMIN/VTIME semantics, output processing (ONLCR), input flag
 * mapping (ICRNL), ISIG delivery and suppression, packet mode,
 * FIONREAD/TIOCOUTQ, winsize + SIGWINCH, isatty/ttyname, ENOTTY on
 * non-terminals, hangup semantics both directions, SIGHUP to the
 * session leader on master close, and TIOCSTI.
 *
 * Expectations were validated against host Linux before being baked
 * in here (same source, dynamic build). Output to /dev/ttyS0 in the
 * guest (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <termios.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <signal.h>
#include <poll.h>
#include <time.h>
#include <stdint.h>

#ifndef TIOCGPTN
#define TIOCGPTN 0x80045430
#endif
#ifndef TIOCSPTLCK
#define TIOCSPTLCK 0x40045431
#endif
#ifndef TIOCGPTLCK
#define TIOCGPTLCK 0x80045439
#endif
#ifndef TIOCPKT
#define TIOCPKT 0x5420
#endif
#ifndef TIOCGPKT
#define TIOCGPKT 0x80045438
#endif
#ifndef TIOCOUTQ
#define TIOCOUTQ 0x5411
#endif
#ifndef TIOCSTI
#define TIOCSTI 0x5412
#endif

static int failures;
static void check(const char *name, int ok) {
    printf("PTY_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

static int wr(int fd, const char *s) {
    size_t len = strlen(s), done = 0;
    while (done < len) {
        ssize_t n = write(fd, s + done, len - done);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        done += (size_t)n;
    }
    return 0;
}

static ssize_t read_poll(int fd, void *buf, size_t cap, int timeout_ms) {
    struct pollfd p = {.fd = fd, .events = POLLIN};
    int r;
    do {
        r = poll(&p, 1, timeout_ms);
    } while (r < 0 && errno == EINTR);
    if (r == 0) {
        errno = EAGAIN;
        return -1;
    }
    if (r < 0)
        return -1;
    return read(fd, buf, cap);
}

/* Drain whatever is readable within timeout, NUL-terminating.
 * Returns total bytes (or -1), resetting errno=EAGAIN when empty. */
static ssize_t drain(int fd, char *buf, size_t cap, int timeout_ms) {
    size_t total = 0;
    for (;;) {
        struct pollfd p = {.fd = fd, .events = POLLIN | POLLHUP | POLLERR};
        int r;
        do {
            r = poll(&p, 1, total == 0 ? timeout_ms : 50);
        } while (r < 0 && errno == EINTR);
        if (r <= 0)
            break;
        if (total >= cap - 1)
            break;
        ssize_t n = read(fd, buf + total, cap - 1 - total);
        if (n < 0)
            break;
        if (n == 0)
            break;
        total += (size_t)n;
    }
    buf[total] = 0;
    if (total == 0) {
        errno = EAGAIN;
        return -1;
    }
    return (ssize_t)total;
}

static int set_nonblock(int fd, int on) {
    int fl = fcntl(fd, F_GETFL);
    if (fl < 0)
        return -1;
    return fcntl(fd, F_SETFL, on ? (fl | O_NONBLOCK) : (fl & ~O_NONBLOCK));
}

/* Open a fresh pair. Returns master fd; *slave_out set, or -1. */
static int open_pair(int *slave_out) {
    int m = open("/dev/ptmx", O_RDWR);
    if (m < 0)
        return -1;
    unsigned int n = 0;
    if (ioctl(m, TIOCGPTN, &n) < 0) {
        close(m);
        return -1;
    }
    int locked = 1;
    ioctl(m, TIOCSPTLCK, &locked); /* ensure locked first for determinism */
    locked = 0;
    if (ioctl(m, TIOCSPTLCK, &locked) < 0) {
        close(m);
        return -1;
    }
    char path[64];
    snprintf(path, sizeof(path), "/dev/pts/%u", n);
    int s = open(path, O_RDWR);
    if (s < 0) {
        close(m);
        return -1;
    }
    *slave_out = s;
    return m;
}

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000;
}

/* Wait for child with timeout (ms). Returns wait status, or -1 on timeout (child killed). */
static int wait_child_tmo(pid_t pid, int timeout_ms, int *sig_out) {
    long deadline = now_ms() + timeout_ms;
    int st = 0;
    while (now_ms() < deadline) {
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid) {
            if (sig_out)
                *sig_out = WIFSIGNALED(st) ? WTERMSIG(st) : 0;
            return WIFEXITED(st) ? WEXITSTATUS(st) : -2;
        }
        if (r < 0)
            return -1;
        usleep(20000);
    }
    kill(pid, SIGKILL);
    waitpid(pid, &st, 0);
    return -1;
}

static int winch_wfd = -1;
static void on_winch(int sig) {
    (void)sig;
    if (winch_wfd >= 0) {
        char c = 'W';
        ssize_t r = write(winch_wfd, &c, 1);
        (void)r;
    }
}
static int hup_wfd = -1;
static void on_hup(int sig) {
    (void)sig;
    if (hup_wfd >= 0) {
        char c = 'H';
        ssize_t r = write(hup_wfd, &c, 1);
        (void)r;
    }
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    printf("PTY_START\n");
    fflush(stdout);
    int ok;
    char buf[512];

    /* ── Locked slave open ────────────────────────────────────────────── */
    {
        int m = open("/dev/ptmx", O_RDWR);
        unsigned int n = 0;
        ok = m >= 0 && ioctl(m, TIOCGPTN, &n) == 0;
        char path[64];
        snprintf(path, sizeof(path), "/dev/pts/%u", n);
        errno = 0;
        int s = ok ? open(path, O_RDWR) : -1;
        int e = errno;
        printf("PTY_LOCKED errno=%d\n", e);
        fflush(stdout);
        /* Linux: EIO. Hard requirement here is failure; we record errno. */
        check("OPEN_LOCKED_FAILS", ok && s < 0);
        int lk = -1;
        errno = 0;
        int have_lock_ioctl = ioctl(m, TIOCGPTLCK, &lk) == 0;
        printf("PTY_LOCKSTATE ioctl_ok=%d lk=%d errno=%d cmd=%lx\n", have_lock_ioctl, lk, errno,
               (unsigned long)TIOCGPTLCK);
        fflush(stdout);
        check("TIOCGPTLCK_LOCKED", ok && have_lock_ioctl && lk == 1);
        int zero = 0;
        ioctl(m, TIOCSPTLCK, &zero);
        lk = -1;
        ok = ioctl(m, TIOCGPTLCK, &lk) == 0 && lk == 0;
        check("TIOCGPTLCK_UNLOCKED", ok);
        s = open(path, O_RDWR);
        check("OPEN_AFTER_UNLOCK", s >= 0);
        if (s >= 0)
            close(s);
        close(m);
    }

    /* ── Winsize defaults + set/get across master/slave ───────────────── */
    {
        int s;
        int m = open_pair(&s);
        struct winsize ws;
        memset(&ws, 0xAA, sizeof(ws));
        ok = m >= 0 && ioctl(s, TIOCGWINSZ, &ws) == 0;
        printf("PTY_WINSZ_DEFAULT rows=%u cols=%u x=%u y=%u\n", ws.ws_row, ws.ws_col,
               ws.ws_xpixel, ws.ws_ypixel);
        fflush(stdout);
        check("WINSZ_DEFAULT_ZERO", ok && ws.ws_row == 0 && ws.ws_col == 0 &&
                                         ws.ws_xpixel == 0 && ws.ws_ypixel == 0);
        struct winsize in = {.ws_row = 40, .ws_col = 100, .ws_xpixel = 800, .ws_ypixel = 600};
        ok = ioctl(s, TIOCSWINSZ, &in) == 0;
        struct winsize out;
        memset(&out, 0, sizeof(out));
        ok = ok && ioctl(m, TIOCGWINSZ, &out) == 0 && out.ws_row == 40 && out.ws_col == 100 &&
             out.ws_xpixel == 800 && out.ws_ypixel == 600;
        check("WINSZ_SET_GET", ok);
        close(s);
        close(m);
    }

    /* ── Termios defaults ─────────────────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        struct termios t;
        ok = m >= 0 && tcgetattr(s, &t) == 0;
        if (ok) {
            char ccintr = t.c_cc[VINTR], ccquit = t.c_cc[VQUIT], cceof = t.c_cc[VEOF],
                 ccerase = t.c_cc[VERASE], cckill = t.c_cc[VKILL], ccvmin = t.c_cc[VMIN],
                 ccvtime = t.c_cc[VTIME];
            printf("PTY_TERMIOS iflag=%o oflag=%o cflag=%o lflag=%o cc intr=%d quit=%d eof=%d erase=%d kill=%d vmin=%d vtime=%d\n",
                   t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, (unsigned char)ccintr,
                   (unsigned char)ccquit, (unsigned char)cceof, (unsigned char)ccerase,
                   (unsigned char)cckill, (unsigned char)ccvmin, (unsigned char)ccvtime);
            fflush(stdout);
            ok = (t.c_lflag & ICANON) && (t.c_lflag & ECHO) && (t.c_lflag & ISIG) &&
                 (t.c_iflag & ICRNL) && (t.c_iflag & IXON) && (t.c_oflag & OPOST) &&
                 (t.c_oflag & ONLCR) && (unsigned char)ccintr == 3 && (unsigned char)ccquit == 28 &&
                 (unsigned char)cceof == 4 && (unsigned char)ccerase == 127 &&
                 (unsigned char)cckill == 21 && (unsigned char)ccvmin == 1 &&
                 (unsigned char)ccvtime == 0;
        }
        check("TERMIOS_DEFAULT", ok);
        close(s);
        close(m);
    }

    /* ── Canonical mode: withhold, one-line reads, erase, kill, VEOF ──── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        set_nonblock(s, 1);
        /* partial line withheld */
        wr(m, "ab");
        errno = 0;
        ssize_t n = read(s, buf, sizeof(buf));
        ok = ok && n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK);
        wr(m, "\n");
        /* drain echo on master so it cannot confuse later reads */
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = ok && n == 3 && memcmp(buf, "ab\n", 3) == 0;
        check("CANON_WITHHOLD", ok);

        /* one line per read */
        wr(m, "one\ntwo\n");
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = n == 4 && memcmp(buf, "one\n", 4) == 0;
        check("CANON_ONE_LINE", ok);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = n == 4 && memcmp(buf, "two\n", 4) == 0;
        check("CANON_ONE_LINE2", ok);

        /* VERASE */
        wr(m, "abc\x7f" "d\n");
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = n == 4 && memcmp(buf, "abd\n", 4) == 0;
        check("CANON_ERASE", ok);

        /* VKILL */
        wr(m, "abc\x15" "def\n");
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = n == 4 && memcmp(buf, "def\n", 4) == 0;
        check("CANON_KILL", ok);

        /* VEOF on empty line -> read returns 0 exactly once */
        wr(m, "\x04");
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf));
        ok = n == 0;
        errno = 0;
        n = read(s, buf, sizeof(buf));
        ok = ok && n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK);
        check("CANON_VEOF_EMPTY", ok);

        /* VEOF with partial line delivers it without newline */
        wr(m, "ab\x04");
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = n == 2 && memcmp(buf, "ab", 2) == 0;
        check("CANON_VEOF_PARTIAL", ok);

        /* ICRNL: CR terminates line as NL */
        wr(m, "xy\r");
        drain(m, buf, sizeof(buf), 100);
        n = read(s, buf, sizeof(buf) - 1);
        if (n >= 0)
            buf[n] = 0;
        ok = n == 3 && memcmp(buf, "xy\n", 3) == 0;
        check("CANON_ICRNL", ok);
        close(s);
        close(m);
    }

    /* ── Echo on/off ──────────────────────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        /* ECHO on (default): typed chars echoed to master */
        wr(m, "hi\n");
        ssize_t n = drain(m, buf, sizeof(buf), 300);
        ok = ok && n >= 2 && memcmp(buf, "hi", 2) == 0;
        check("ECHO_ON", ok);
        drain(s, buf, sizeof(buf), 50); /* consume the line */
        struct termios t;
        tcgetattr(s, &t);
        t.c_lflag &= ~ECHO;
        tcsetattr(s, TCSANOW, &t);
        wr(m, "zz\n");
        n = drain(m, buf, sizeof(buf), 250);
        check("ECHO_OFF", ok && n < 0);
        close(s);
        close(m);
    }

    /* ── Output processing ONLCR on slave writes ──────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0 && wr(s, "a\nb") == 0;
        ssize_t n = drain(m, buf, sizeof(buf), 300);
        ok = ok && n == 4 && memcmp(buf, "a\r\nb", 4) == 0;
        check("ONLCR", ok);
        struct termios t;
        tcgetattr(s, &t);
        t.c_oflag &= ~OPOST;
        tcsetattr(s, TCSANOW, &t);
        wr(s, "c\nd");
        n = drain(m, buf, sizeof(buf), 300);
        ok = n == 3 && memcmp(buf, "c\nd", 3) == 0;
        check("OPOST_OFF", ok);
        close(s);
        close(m);
    }

    /* ── Raw VMIN: blocking read waits for VMIN bytes ─────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        struct termios t;
        tcgetattr(s, &t);
        cfmakeraw(&t);
        t.c_cc[VMIN] = 4;
        t.c_cc[VTIME] = 0;
        tcsetattr(s, TCSANOW, &t);
        pid_t pid = fork();
        if (pid == 0) {
            char rb[16];
            ssize_t n = read(s, rb, sizeof(rb));
            _exit(n == 4 && memcmp(rb, "abcd", 4) == 0 ? 0 : 3);
        }
        usleep(150000);
        wr(m, "ab");
        usleep(300000);
        int st = 0;
        pid_t r = waitpid(pid, &st, WNOHANG);
        int still_blocked = (r == 0);
        wr(m, "cd");
        int rc = wait_child_tmo(pid, 5000, NULL);
        ok = ok && still_blocked && rc == 0;
        check("RAW_VMIN4", ok);
        close(s);
        close(m);
    }

    /* ── VMIN=0,VTIME=0: immediate 0 (poll semantics) ─────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        struct termios t;
        tcgetattr(s, &t);
        cfmakeraw(&t);
        t.c_cc[VMIN] = 0;
        t.c_cc[VTIME] = 0;
        tcsetattr(s, TCSANOW, &t);
        char rb[8];
        ssize_t n = read(s, rb, sizeof(rb));
        printf("PTY_VMIN0VTIME0 n=%zd errno=%d\n", n, errno);
        fflush(stdout);
        ok = ok && n == 0;
        check("RAW_VMIN0_VTIME0", ok);
        close(s);
        close(m);
    }

    /* ── VMIN=0, VTIME>0: timeout return 0 after ~VTIME ───────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        struct termios t;
        tcgetattr(s, &t);
        cfmakeraw(&t);
        t.c_cc[VMIN] = 0;
        t.c_cc[VTIME] = 10; /* 1.0 s */
        tcsetattr(s, TCSANOW, &t);
        char rb[8];
        long t0 = now_ms();
        ssize_t n = read(s, rb, sizeof(rb));
        long elapsed = now_ms() - t0;
        printf("PTY_VTIME n=%zd elapsed=%ld\n", n, elapsed);
        fflush(stdout);
        ok = ok && n == 0 && elapsed >= 700 && elapsed < 4000;
        check("RAW_VTIME_TIMEOUT", ok);
        close(s);
        close(m);
    }

    /* ── ISIG: ^C kills fg child; ISIG off delivers byte ───────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        int ready[2];
        pipe(ready);
        pid_t pid = fork();
        if (pid == 0) {
            close(ready[0]);
            signal(SIGINT, SIG_DFL);
            setsid();
            ioctl(s, TIOCSCTTY, 0);
            /* fg pgrp: our own pgid */
            tcsetpgrp(s, getpgrp());
            write(ready[1], "r", 1);
            /* default SIGINT: die */
            pause();
            _exit(0);
        }
        close(ready[1]);
        char c;
        (void)!read(ready[0], &c, 1);
        close(ready[0]);
        usleep(100000);
        wr(m, "\x03");
        int sig = 0;
        int rc = wait_child_tmo(pid, 5000, &sig);
        printf("PTY_ISIG rc=%d sig=%d\n", rc, sig);
        fflush(stdout);
        ok = ok && rc == -2 && sig == SIGINT;
        check("ISIG_INTR", ok);
        close(s);
        close(m);
    }
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        struct termios t;
        tcgetattr(s, &t);
        cfmakeraw(&t); /* ISIG off */
        tcsetattr(s, TCSANOW, &t);
        set_nonblock(s, 1);
        wr(m, "\x03");
        usleep(100000);
        char rb[4];
        ssize_t n = read(s, rb, sizeof(rb));
        ok = ok && n == 1 && (unsigned char)rb[0] == 3;
        check("ISIG_OFF_BYTE", ok);
        close(s);
        close(m);
    }

    /* ── Packet mode ──────────────────────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        int on = 1;
        ok = ok && ioctl(m, TIOCPKT, &on) == 0;
        int pk = -1;
        ok = ok && ioctl(m, TIOCGPKT, &pk) == 0 && pk == 1;
        check("PACKET_ENABLE", ok);
        wr(s, "xy");
        char rb[16];
        ssize_t n = read_poll(m, rb, sizeof(rb), 1000);
        printf("PTY_PACKET n=%zd b0=%d\n", n, n > 0 ? (unsigned char)rb[0] : -1);
        fflush(stdout);
        /* First byte is the packet byte (TIOCPKT_DATA == 0), then data. */
        ok = n == 3 && (unsigned char)rb[0] == 0 && memcmp(rb + 1, "xy", 2) == 0;
        check("PACKET_DATA", ok);
        close(s);
        close(m);
    }

    /* ── FIONREAD / TIOCOUTQ ──────────────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        wr(m, "hello\n");
        usleep(100000);
        int navail = -1;
        ok = ok && ioctl(s, FIONREAD, &navail) == 0 && navail == 6;
        check("FIONREAD_SLAVE", ok);
        char drainbuf[16];
        (void)!read(s, drainbuf, sizeof(drainbuf));
        drain(m, drainbuf, sizeof(drainbuf), 150); /* discard echo */
        wr(s, "abc");
        usleep(100000);
        int nout = -1;
        ioctl(s, TIOCOUTQ, &nout);
        int nav2 = -1;
        ioctl(m, FIONREAD, &nav2);
        printf("PTY_OUTQ slave=%d master_fionread=%d\n", nout, nav2);
        fflush(stdout);
        ok = nout == 0 && nav2 == 3;
        check("TIOCOUTQ", ok);
        close(s);
        close(m);
    }

    /* ── isatty / ttyname / ENOTTY ────────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0 && isatty(s) == 1;
        char *nm = ttyname(s);
        printf("PTY_TTYNAME %s\n", nm ? nm : "(null)");
        fflush(stdout);
        ok = ok && nm && strncmp(nm, "/dev/pts/", 9) == 0;
        check("ISATTY_TTYNAME", ok);
        int f = open("/tmp/pty_probe_file", O_CREAT | O_RDWR | O_TRUNC, 0644);
        struct termios t;
        errno = 0;
        int r = tcgetattr(f, &t);
        int e = errno;
        printf("PTY_NONTYY tcgetattr r=%d errno=%d isatty=%d\n", r, e, isatty(f));
        fflush(stdout);
        ok = ok && r < 0 && e == ENOTTY && isatty(f) == 0;
        check("TCGETS_NONTYY_ENOTTY", ok);
        close(f);
        close(s);
        close(m);
    }

    /* ── TIOCSTI ──────────────────────────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        struct termios t;
        tcgetattr(s, &t);
        cfmakeraw(&t);
        tcsetattr(s, TCSANOW, &t);
        set_nonblock(s, 1);
        char ch = 'q';
        errno = 0;
        int r = ioctl(s, TIOCSTI, &ch);
        printf("PTY_TIOCSTI r=%d errno=%d\n", r, errno);
        fflush(stdout);
        ok = ok && r == 0;
        char rb[4];
        ssize_t n = read(s, rb, sizeof(rb));
        ok = ok && n == 1 && rb[0] == 'q';
        check("TIOCSTI", ok);
        close(s);
        close(m);
    }

    /* ── SIGWINCH on size change only ─────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        int pfd2[2];
        pipe(pfd2);
        pid_t pid = fork();
        if (pid == 0) {
            close(pfd2[0]);
            winch_wfd = pfd2[1];
            setsid();
            ioctl(s, TIOCSCTTY, 0);
            tcsetpgrp(s, getpgrp());
            signal(SIGWINCH, on_winch);
            char c = 'R';
            ssize_t w = write(pfd2[1], &c, 1);
            (void)w;
            for (;;)
                pause();
        }
        close(pfd2[1]);
        char c = 0;
        (void)!read(pfd2[0], &c, 1); /* ready */
        set_nonblock(pfd2[0], 1);
        struct winsize ws1 = {.ws_row = 33, .ws_col = 111};
        ioctl(m, TIOCSWINSZ, &ws1);
        usleep(600000);
        char rb2[16];
        ssize_t n = read(pfd2[0], rb2, sizeof(rb2));
        int wcount1 = 0;
        for (ssize_t i = 0; i < n; i++)
            if (rb2[i] == 'W')
                wcount1++;
        int got_winch = wcount1 >= 1;
        /* unchanged size: no second SIGWINCH */
        ioctl(m, TIOCSWINSZ, &ws1);
        usleep(600000);
        n = read(pfd2[0], rb2, sizeof(rb2));
        int no_second = (n <= 0);
        printf("PTY_WINCH got=%d second=%d\n", got_winch, !no_second);
        fflush(stdout);
        kill(pid, SIGKILL);
        wait_child_tmo(pid, 3000, NULL);
        close(pfd2[0]);
        ok = ok && got_winch && no_second;
        check("SIGWINCH", ok);
        close(s);
        close(m);
    }

    /* ── Master close: slave read/write behaviour ─────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        set_nonblock(s, 1);
        close(m);
        usleep(100000);
        char rb[8];
        errno = 0;
        ssize_t n1 = read(s, rb, sizeof(rb));
        int e1 = errno;
        errno = 0;
        ssize_t n2 = read(s, rb, sizeof(rb));
        int e2 = errno;
        errno = 0;
        ssize_t nw = write(s, "x", 1);
        int ew = errno;
        struct pollfd p = {.fd = s, .events = POLLIN};
        poll(&p, 1, 200);
        printf("PTY_MCLOSE r1=%zd e1=%d r2=%zd e2=%d w=%zd ew=%d poll=%x\n", n1, e1, n2,
               e2, nw, ew, (unsigned)p.revents);
        fflush(stdout);
        ok = ok && n1 == 0 && n2 == 0 && nw < 0 && ew == EIO;
        check("MASTER_CLOSE_SLAVE", ok);
        close(s);
    }

    /* ── Slave close: master read/write behaviour ─────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        set_nonblock(m, 1);
        close(s);
        usleep(100000);
        char rb[8];
        errno = 0;
        ssize_t n1 = read(m, rb, sizeof(rb));
        int e1 = errno;
        errno = 0;
        ssize_t nw = write(m, "x", 1);
        int ew = errno;
        struct pollfd p = {.fd = m, .events = POLLIN};
        poll(&p, 1, 200);
        printf("PTY_SCLOSE r=%zd e=%d w=%zd ew=%d poll=%x\n", n1, e1, nw, ew,
               (unsigned)p.revents);
        fflush(stdout);
        ok = ok && n1 < 0 && e1 == EIO && nw == 1;
        check("SLAVE_CLOSE_MASTER", ok);
        close(m);
    }

    /* ── SIGHUP to session leader when master closes ──────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        {
            struct termios t;
            tcgetattr(s, &t);
            t.c_cflag |= HUPCL;
            tcsetattr(s, TCSANOW, &t);
        }
        int hp[2];
        pipe(hp);
        pid_t pid = fork();
        if (pid == 0) {
            close(hp[0]);
            hup_wfd = hp[1];
            setsid();
            ioctl(s, TIOCSCTTY, 0);
            tcsetpgrp(s, getpgrp());
            signal(SIGHUP, on_hup);
            close(m);
            char c = 'R';
            ssize_t w = write(hp[1], &c, 1);
            (void)w;
            for (;;)
                pause();
        }
        close(hp[1]);
        char c = 0;
        (void)!read(hp[0], &c, 1);
        close(m);
        set_nonblock(hp[0], 1);
        int got = 0;
        for (int i = 0; i < 30 && !got; i++) {
            char rb[4];
            ssize_t n = read(hp[0], rb, sizeof(rb));
            if (n > 0 && memchr(rb, 'H', (size_t)n))
                got = 1;
            if (!got)
                usleep(100000);
        }
        printf("PTY_SIGHUP got=%d\n", got);
        fflush(stdout);
        kill(pid, SIGKILL);
        wait_child_tmo(pid, 3000, NULL);
        close(hp[0]);
        ok = ok && got;
        check("SIGHUP_MASTER_CLOSE", ok);
        close(s);
    }

    /* ── Poll readiness transitions ───────────────────────────────────── */
    {
        int s;
        int m = open_pair(&s);
        ok = m >= 0;
        struct pollfd p = {.fd = s, .events = POLLIN};
        poll(&p, 1, 0);
        int before = (p.revents & POLLIN) != 0;
        wr(m, "abc\n");
        usleep(50000);
        poll(&p, 1, 0);
        int after = (p.revents & POLLIN) != 0;
        printf("PTY_POLL before=%d after=%d\n", before, after);
        fflush(stdout);
        ok = ok && !before && after;
        check("POLL_SLAVE", ok);
        close(s);
        close(m);
    }

    printf("PTY_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
