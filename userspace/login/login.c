// login: getty-style console login for DragOS.
//
// Prompts for a user name and a password on the controlling terminal,
// authenticates them against /etc/passwd and /etc/shadow with crypt(3),
// then drops to the account's uid/gid and execs the session program
// (/usr/bin/start-session, or argv[1] when given).
//
// /etc/passwd and /etc/shadow are parsed by hand instead of through
// getpwnam(3)/getspnam(3): a statically linked login must not depend on the
// host's NSS configuration, and the "shadow unreadable -> fall back to the
// passwd field" rule stays explicit instead of being hidden inside libc.
//
// Build: gcc -O2 -static -o login login.c -lcrypt    (libc + libcrypt only)

#include <crypt.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <termios.h>
#include <unistd.h>

#define MAX_TRIES 5

// The parts of a passwd entry that login needs, copied out of the file buffer.
struct account {
    char passwd[256]; // password field; "x" when the hash lives in shadow
    uid_t uid;
    gid_t gid;
    char home[256];
    char shell[256];
};

// Return the next ':'-separated field of *line and advance past the
// separator. Unlike strtok, empty fields come back as "" instead of being
// skipped -- passwd/shadow entries legitimately contain empty fields.
static char *next_field(char **line) {
    char *start = *line, *colon;
    if (start == NULL)
        return NULL;
    colon = strchr(start, ':');
    if (colon != NULL)
        *colon = '\0';
    *line = colon != NULL ? colon + 1 : NULL;
    return start;
}

// Strip the trailing newline (and any CR) left by fgets.
static void chomp(char *s) {
    size_t n = strlen(s);
    while (n > 0 && (s[n - 1] == '\n' || s[n - 1] == '\r'))
        s[--n] = '\0';
}

// Read one line from stdin into buf. An overlong line is drained so its tail
// is not consumed as the answer to the next prompt. Returns 0, or -1 on EOF.
static int read_line(char *buf, size_t len) {
    if (fgets(buf, (int)len, stdin) == NULL)
        return -1;
    if (strchr(buf, '\n') == NULL) { // buffer filled: discard the rest
        int c;
        while ((c = getchar()) != '\n' && c != EOF)
            ;
    }
    chomp(buf);
    return 0;
}

// Copy the first line of `path` whose first ':'-separated field is `name`
// into `line`. Returns 1 on a match, 0 when the file is unreadable or has no
// such entry.
static int read_entry(const char *path, const char *name, char *line,
                      size_t len) {
    FILE *f = fopen(path, "r");
    size_t nlen = strlen(name);
    int found = 0;

    if (f == NULL)
        return 0;
    while (!found && fgets(line, (int)len, f) != NULL) {
        char *colon = strchr(line, ':');
        found = colon != NULL && (size_t)(colon - line) == nlen &&
                memcmp(line, name, nlen) == 0;
    }
    fclose(f);
    return found;
}

// Look `name` up in /etc/passwd. Returns 1 and fills *a on success.
static int lookup_passwd(const char *name, struct account *a) {
    char line[512], *p = line;
    char *pw, *uid, *gid, *home, *shell;

    if (!read_entry("/etc/passwd", name, line, sizeof line))
        return 0;
    (void)next_field(&p); // name
    pw = next_field(&p);
    uid = next_field(&p);
    gid = next_field(&p);
    (void)next_field(&p); // gecos
    home = next_field(&p);
    shell = next_field(&p);
    if (pw == NULL || uid == NULL || gid == NULL || home == NULL)
        return 0;

    chomp(home);
    if (shell != NULL)
        chomp(shell);
    a->uid = (uid_t)strtoul(uid, NULL, 10);
    a->gid = (gid_t)strtoul(gid, NULL, 10);
    snprintf(a->passwd, sizeof a->passwd, "%s", pw);
    snprintf(a->home, sizeof a->home, "%s", home);
    snprintf(a->shell, sizeof a->shell, "%s", shell != NULL ? shell : "");
    return 1;
}

// Fetch `name`'s hash from /etc/shadow. Returns 1 when the file is readable
// and has an entry for the user, 0 otherwise (unreadable file or no entry).
// An entry with an empty hash is returned as-is; check_password treats it as
// locked.
static int shadow_hash(const char *name, char *out, size_t outlen) {
    char line[512], *p = line, *hash;

    if (!read_entry("/etc/shadow", name, line, sizeof line))
        return 0;
    (void)next_field(&p); // name
    hash = next_field(&p);
    if (hash == NULL)
        return 0;
    chomp(hash);
    snprintf(out, outlen, "%s", hash);
    return 1;
}

// Locked hashes never authenticate: "*", "!" (including "!!" and "!$6$...")
// and an empty field all mean "no usable password"; login fails closed.
static int is_locked(const char *hash) {
    return hash[0] == '\0' || hash[0] == '*' || hash[0] == '!';
}

// Check `password` against the shadow hash, falling back to the passwd field
// when shadow is unreadable or has no entry. Returns 1 only on an exact
// crypt(3) match.
static int check_password(const char *name, const char *password,
                          const struct account *a) {
    char hash[256];
    int from_passwd = 0;

    if (!shadow_hash(name, hash, sizeof hash)) {
        snprintf(hash, sizeof hash, "%s", a->passwd);
        from_passwd = 1;
    }
    if (is_locked(hash))
        return 0;
    // "x" is the placeholder meaning "see /etc/shadow"; with no shadow entry
    // it cannot authenticate. Compare the whole field: 'x' is also a legal
    // first character of a real DES hash.
    if (from_passwd && strcmp(hash, "x") == 0)
        return 0;

    char *computed = crypt(password, hash);
    return computed != NULL && strcmp(computed, hash) == 0;
}

static struct termios tty_orig;
static int tty_saved;

// The controlling terminal once the session is established, and the
// foreground group it had before login claimed it (so a failed session
// start can hand it back). -1 means "not acquired / nothing to restore".
static int ctty_fd = -1;
static pid_t ctty_prev_pgrp = -1;

// Put the terminal back the way it was. Idempotent, and safe to call from a
// signal handler (tcsetattr is async-signal-safe).
static void restore_tty(void) {
    if (tty_saved) {
        tcsetattr(STDIN_FILENO, TCSANOW, &tty_orig);
        tty_saved = 0;
    }
}

// Put the terminal into the conventional canonical mode. A crashed
// full-screen program can leave the VT raw with echo off, and login must
// never hand that state to the next program (or read a password in it).
// The bit values are the Linux x86-64 termios ABI, which is exactly what
// the kernel's line discipline reads.
static void sane_tty(void) {
    struct termios t;
    int fd = ctty_fd >= 0 ? ctty_fd : STDIN_FILENO;

    if (tcgetattr(fd, &t) != 0)
        return;
    t.c_iflag |= ICRNL | IXON;
    t.c_iflag &= ~(IGNCR | INLCR | ISTRIP);
    t.c_oflag |= OPOST | ONLCR;
    t.c_lflag |= ISIG | ICANON | ECHO | ECHOE | ECHOK;
    // A raw-mode leftover can have zeroed the special characters too;
    // restore the usual ones where they are unset, leaving the rest.
    if (t.c_cc[VINTR] == 0)
        t.c_cc[VINTR] = 3; // ^C
    if (t.c_cc[VQUIT] == 0)
        t.c_cc[VQUIT] = 28; // ^\ (VQUIT)
    if (t.c_cc[VERASE] == 0)
        t.c_cc[VERASE] = 127; // DEL
    if (t.c_cc[VKILL] == 0)
        t.c_cc[VKILL] = 21; // ^U
    if (t.c_cc[VEOF] == 0)
        t.c_cc[VEOF] = 4; // ^D
    if (t.c_cc[VSTART] == 0)
        t.c_cc[VSTART] = 17; // ^Q
    if (t.c_cc[VSTOP] == 0)
        t.c_cc[VSTOP] = 19; // ^S
    if (t.c_cc[VSUSP] == 0)
        t.c_cc[VSUSP] = 26; // ^Z
    (void)tcsetattr(fd, TCSANOW, &t);
}

// Fatal-signal path: restore the terminal before dying, otherwise a login
// killed at the password prompt leaves the console with echo off forever.
static void signal_exit(int sig) {
    restore_tty();
    signal(sig, SIG_DFL);
    raise(sig);
    _exit(128 + sig);
}

// Prompt for and read a password with echo off. The terminal state is
// restored on every path out of here, including the signal paths below.
static int read_password(char *buf, size_t len) {
    struct termios noecho;
    struct sigaction sa, old_int, old_quit, old_tstp, old_hup, old_term;
    int rc = -1, tries;

    // Start from a known-good mode: noecho must be derived from sane state,
    // not from whatever a crashed program left behind.
    sane_tty();
    if (tcgetattr(STDIN_FILENO, &tty_orig) == 0) {
        noecho = tty_orig;
        noecho.c_lflag &= ~ECHO;
        if (tcsetattr(STDIN_FILENO, TCSAFLUSH, &noecho) == 0)
            tty_saved = 1;
    }

    // While the password is typed, ignore the interactive signals (as
    // getpass(3) does) and restore the terminal before dying on the fatal
    // ones. SIGKILL cannot be handled; nothing can fix that case.
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = SIG_IGN;
    sigaction(SIGINT, &sa, &old_int);
    sigaction(SIGQUIT, &sa, &old_quit);
    sigaction(SIGTSTP, &sa, &old_tstp);
    sa.sa_handler = signal_exit;
    sigaction(SIGHUP, &sa, &old_hup);
    sigaction(SIGTERM, &sa, &old_term);

    fputs("Password: ", stdout);
    fflush(stdout);
    // A tty read can come back empty-handed when a signal interrupts it;
    // retry a bounded number of times instead of treating EINTR as EOF.
    // The terminal is restored on every path out below.
    for (tries = 0; tries < 3; tries++) {
        errno = 0;
        rc = read_line(buf, len);
        if (rc == 0 || errno != EINTR)
            break;
        clearerr(stdin);
    }

    // Restore the terminal before the handlers: a fatal signal in between is
    // still caught by signal_exit, whose restore is idempotent.
    restore_tty();
    sigaction(SIGINT, &old_int, NULL);
    sigaction(SIGQUIT, &old_quit, NULL);
    sigaction(SIGTSTP, &old_tstp, NULL);
    sigaction(SIGHUP, &old_hup, NULL);
    sigaction(SIGTERM, &old_term, NULL);
    fputc('\n', stdout); // the Enter the user pressed was not echoed
    fflush(stdout);
    return rc;
}

// Undo the session takeover on a failing exit path: sane terminal state and
// the previous foreground group. Registered with atexit() once the session
// exists, so every `exit` in start_session() runs it; a successful execv()
// discards the handler, which is exactly right -- the session keeps the
// terminal.
static void session_cleanup(void) {
    restore_tty();
    sane_tty();
    if (ctty_fd >= 0) {
        // Hand the terminal back: the group it had before, or "no
        // foreground group" when there was none (tcgetpgrp()'s fallback
        // made an unset group look like ours).
        (void)tcsetpgrp(ctty_fd, ctty_prev_pgrp > 0 ? ctty_prev_pgrp : 0);
    }
}

// Establish the login session on the terminal, the way getty/login do on
// Linux: a fresh session with no controlling terminal, then acquire the
// tty, then make the session's process group its foreground group. Without
// this the VT keeps fg_pgid == 0 (every ^C/^Z/^\ is dropped) and the shell
// we exec has no job control.
static void acquire_session(void) {
    int fd = STDIN_FILENO;
    pid_t fg;

    // setsid(2) makes us session and process-group leader. It fails with
    // EPERM when we are already a group leader; that is not fatal -- the
    // ioctls below still work as root, and refusing to log in over it
    // would be worse than a best-effort session.
    if (setsid() == -1 && errno != EPERM)
        fprintf(stderr, "login: setsid: %s\n", strerror(errno));

    // In the normal getty setup stdin is the terminal (the unit redirects
    // from /dev/tty0). If it is not, reopen the console so the ioctls have
    // a tty to act on; CLOEXEC keeps the extra fd out of the session.
    if (!isatty(fd)) {
        fd = open("/dev/tty0", O_RDWR);
        if (fd < 0)
            fd = open("/dev/tty", O_RDWR);
        if (fd < 0)
            return; // no terminal at all: nothing to acquire
        (void)fcntl(fd, F_SETFD, FD_CLOEXEC);
    }
    ctty_fd = fd;

    // TIOCSCTTY: make it the session's controlling terminal (0 = never
    // steal one owned by another session). This is the userland path that
    // stands in for the kernel's set_open_pgid(), which has no callers: it
    // records the VT on the process, and TIOCSPGRP below supplies the
    // foreground group.
    if (ioctl(fd, TIOCSCTTY, 0) != 0) {
        fprintf(stderr, "login: TIOCSCTTY: %s\n", strerror(errno));
        ctty_fd = -1;
        return;
    }
    // tcgetpgrp() falls back to the caller's pid when no foreground group
    // is recorded, so a value equal to our own group means "unset".
    fg = tcgetpgrp(fd);
    if (fg > 0 && fg != getpgrp())
        ctty_prev_pgrp = fg;
    // Foreground group = ours (TIOCSPGRP), so ISIG signals go to us and the
    // shell we exec starts as the terminal's owner.
    (void)tcsetpgrp(fd, getpgrp());
    atexit(session_cleanup);
}

#ifndef NSIG
#define NSIG 32 // no signal-count macro in this libc: cover the classic range
#endif

// Hand the session a clean signal state across execv(): reset every
// disposition we may change to SIG_DFL and clear the mask. Ignored
// dispositions survive exec -- draginit is Rust std, which ignores SIGPIPE
// at startup, so without this every writer in the session gets EPIPE
// instead of dying on a closed pipe -- and so does the mask. SIGKILL and
// SIGSTOP cannot be changed; sigaction() fails harmlessly for them.
static void reset_signals(void) {
    struct sigaction dfl;
    sigset_t empty;
    int sig;

    memset(&dfl, 0, sizeof dfl);
    dfl.sa_handler = SIG_DFL;
    sigemptyset(&dfl.sa_mask);
    for (sig = 1; sig < NSIG; sig++)
        (void)sigaction(sig, &dfl, NULL);
    sigemptyset(&empty);
    (void)sigprocmask(SIG_SETMASK, &empty, NULL);
}

// Authenticated: become the user and exec the session program. Never
// returns (exit(1) if the exec fails).
static void start_session(const struct account *a, const char *name,
                          const char *prog) {
    char runtime[64];

    // Own the terminal before dropping privileges: this is the last root
    // phase, and acquiring the session needs the tty ioctls. Login's own
    // group becomes the terminal's foreground group, so the shell (same
    // pid, same session after exec) inherits a working job-control setup.
    acquire_session();
    sane_tty(); // the session starts canonical whatever was left behind

    if (chdir(a->home) != 0)
        (void)chdir("/"); // still start with a valid cwd

    // What pam_systemd does on Linux: XDG_RUNTIME_DIR must exist and belong
    // to the user, or the compositor cannot create its Wayland socket.
    // Best effort -- never block the login on it.
    snprintf(runtime, sizeof runtime, "/run/user/%u", (unsigned)a->uid);
    (void)mkdir("/run/user", 0755);
    (void)mkdir(runtime, 0700);
    (void)chown(runtime, a->uid, a->gid);

    // Supplementary groups before the gid/uid drop: setgid/setuid leave
    // root's groups in place, and a leftover group 0 can still read
    // /etc/shadow (root:root 0640). Prefer the account's own groups from
    // /etc/group; if that lookup fails, an empty list is the safe fallback.
    if (initgroups(name, a->gid) != 0 && setgroups(0, NULL) != 0) {
        fprintf(stderr, "login: cannot drop supplementary groups: %s\n",
                strerror(errno));
        exit(1);
    }

    // Group first: after setuid the process may no longer be allowed to
    // change its gid.
    if (setgid(a->gid) != 0 || setuid(a->uid) != 0) {
        fprintf(stderr, "login: cannot drop privileges: %s\n", strerror(errno));
        exit(1);
    }

    setenv("HOME", a->home, 1);
    setenv("USER", name, 1);
    setenv("LOGNAME", name, 1);
    setenv("SHELL", a->shell[0] != '\0' ? a->shell : "/bin/sh", 1);
    setenv("PATH", "/usr/local/bin:/usr/bin:/bin", 1);
    if (getenv("TERM") == NULL) // keep the terminal type when already set
        setenv("TERM", "linux", 1);
    setenv("XDG_RUNTIME_DIR", runtime, 1);

    // pam_umask's job (login.defs UMASK): do not inherit draginit's umask
    // by accident.
    (void)umask(022);

    // Leave a clean signal state and terminal behind for the session.
    // reset_signals() must be last: nothing below may install a handler.
    reset_signals();

    const char *session = prog != NULL ? prog : "/usr/bin/start-session";
    char *const args[] = {(char *)session, NULL};
    execv(session, args);
    fprintf(stderr, "login: %s: %s\n", session, strerror(errno));
    exit(1); // atexit(session_cleanup) restores termios and the old pgrp
}

int main(int argc, char **argv) {
    // getty installs sane modes before login prompts; do the same so a
    // leftover raw VT cannot swallow the user name either.
    sane_tty();

    for (int tries = 0; tries < MAX_TRIES; tries++) {
        char name[64];
        char password[256];
        struct account acct;

        fputs("DragOS login: ", stdout);
        fflush(stdout);
        if (read_line(name, sizeof name) != 0)
            return 1; // EOF: nobody left to log in

        if (name[0] == '\0' || !lookup_passwd(name, &acct)) {
            puts("Login incorrect");
            continue;
        }

        // The password line is still racy: /dev/tty0 is root:root 0666 and
        // the tty open path bypasses DAC for TtyDevice nodes, so any process
        // can open the console and compete for what is typed. Fixing that is
        // kernel-side (enforce DAC in open, 0620 root:tty) plus a chown of
        // the tty to the user after auth -- login must not chmod the console
        // itself. What login can do, it does: bounded retries and a termios
        // state restored on every path.
        // TODO(tty-permissions): enforce DAC for TtyDevice opens in the
        // kernel (see H2 in artifacts/session-audit/REPORT.md).
        if (read_password(password, sizeof password) != 0)
            return 1;
        if (!check_password(name, password, &acct)) {
            puts("Login incorrect");
            continue;
        }

        start_session(&acct, name, argc > 1 ? argv[1] : NULL);
    }
    return 1; // too many failures
}
