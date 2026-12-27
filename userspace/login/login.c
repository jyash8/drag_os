// login: getty-style console login for DragOS, with a DRM/KMS full-screen
// backend and mouse support.
//
// Two front ends share one authentication core:
//
//  - KMS backend (default when stdin is a terminal): opens /dev/dri/card0
//    and runs the legacy modeset sequence proven by initrd/kms_player.c
//    (GETRESOURCES -> GETCONNECTOR -> CREATE_DUMB/MAP_DUMB -> ADDFB ->
//    SETCRTC), then double-buffered PAGE_FLIP renders a full-screen UI:
//    two fields (user name, password) with click-to-focus, a software
//    arrow cursor fed by /dev/input/mice, and an 8x8-font screen. SET_MASTER
//    is deliberately never called, so the post-login compositor (mywima, via
//    start-session) acquires master uncontested.
//
//  - Console backend (the original getty-style path): prompts on the
//    controlling terminal. Used whenever stdin is not a tty (pipe-stdin
//    harness tests, scripts) or KMS init fails, or when LOGIN_CONSOLE=1.
//
// Both authenticate against /etc/passwd and /etc/shadow with crypt(3), then
// drop to the account's uid/gid and exec the session program
// (/usr/bin/start-session, or argv[1] when given).
//
// /etc/passwd and /etc/shadow are parsed by hand instead of through
// getpwnam(3)/getspnam(3): a statically linked login must not depend on the
// host's NSS configuration, and the "shadow unreadable -> fall back to the
// passwd field" rule stays explicit instead of being hidden inside libc.
//
// Build (dynamic; no static libcrypt on this host -- see INTEGRATION.md):
//   gcc -O2 -I<repo>/initrd -o login login.c -lcrypt
// The -I makes the generated DRM ioctl numbers (initrd/drm_ioctls.h, from
// crates/drm-uapi via scripts/generate-drm-ioctls.sh) available; AGENTS.md
// section 0 forbids hand-copied ioctl numbers.

#include <crypt.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

// DRM ioctl numbers: generated from crates/drm-uapi (scripts/generate-drm-
// ioctls.sh). Struct layouts below mirror the kernel's uapi exactly (the
// same definitions initrd/kms_player.c has proven against this kernel).
#include "drm_ioctls.h"
#include "font8x8_basic.h"
#include "kms_mouse.h"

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

// ═══════════════════════ KMS/DRM full-screen backend ═══════════════════════
//
// Legacy-KMS display + evdev/PS-2 mouse + raw-tty keyboard. Every failure
// path returns -1 so main() falls back to the console backend; the only
// exits that are not fallbacks are "authenticated" (execs the session) and
// "give up" (MAX_TRIES / tty gone, exit 1).

// Wire-format structs for the legacy KMS ioctls -- identical to the ones
// initrd/kms_player.c proves against this kernel (field order matters:
// AGENTS.md section 0, probe structs are part of the ABI).
struct kms_mode_modeinfo {
    uint32_t clock;
    uint16_t hdisplay, hsync_start, hsync_end, htotal, hskew;
    uint16_t vdisplay, vsync_start, vsync_end, vtotal, vscan;
    uint32_t vrefresh, flags, type;
    char name[32];
};
struct kms_mode_card_res {
    uint64_t fb_id_ptr, crtc_id_ptr, connector_id_ptr, encoder_id_ptr;
    uint32_t count_fbs, count_crtcs, count_connectors, count_encoders;
    uint32_t min_width, max_width, min_height, max_height;
};
struct kms_mode_get_connector {
    uint64_t encoders_ptr, modes_ptr, props_ptr, prop_values_ptr;
    uint32_t count_modes, count_props, count_encoders, encoder_id;
    uint32_t connector_id, connector_type, connector_type_id, connection;
    uint32_t mm_width, mm_height, subpixel, pad;
};
struct kms_mode_fb_cmd {
    uint32_t fb_id, width, height, pitch, bpp, depth, handle, pad;
};
struct kms_mode_crtc {
    uint64_t set_connectors_ptr;
    uint32_t count_connectors, crtc_id, fb_id, x, y, gamma_size, mode_valid;
    struct kms_mode_modeinfo mode;
};
struct kms_mode_create_dumb {
    uint32_t height, width, bpp, flags, handle, pitch;
    uint64_t size;
};
struct kms_mode_map_dumb {
    uint32_t handle, pad;
    uint64_t offset;
};
struct kms_mode_destroy_dumb {
    uint32_t handle;
};
struct kms_mode_page_flip {
    uint32_t crtc_id, fb_id, flags, reserved;
    uint64_t user_data;
};
struct kms_mode_rmfb {
    uint32_t fb_id;
    uint32_t pad;
};

// evdev ioctl numbers (linux/input.h): EVIOCGABS(n) and EVIOCGBIT(0, len).
// Hand-computed from the _IOWR encoding because these are not in the DRM
// uapi header; the kernel's input_evdev_ioctl (syscalls/fsio/tty.rs)
// decodes exactly (type 'E', nr, size) like this.
#define KMS_EVIOCGABS(n) (0x80184540u + (unsigned)(n)) // _IOWR('E',0x40+n,absinfo[24])
#define KMS_EVIOCGBIT0_8 0x80084520u                   // _IOWR('E',0x20,unsigned char[8])

// struct input_absinfo (24 bytes): value, minimum, maximum, fuzz, flat,
// resolution -- all i32, little-endian.
struct kms_absinfo {
    int32_t value, minimum, maximum, fuzz, flat, resolution;
};

struct kms_screen {
    int drm; // /dev/dri/card0 (CLOEXEC: the session must not inherit it)
    uint32_t crtc_id;
    struct kms_mode_modeinfo mode;
    uint32_t w, h, pitch;
    uint32_t fb[2];     // framebuffers (double buffered)
    uint32_t handle[2]; // dumb-buffer GEM handles
    void *map[2];       // mmap'd scanout memory
    size_t maplen[2];
    int front; // index of the framebuffer being scanned out
};

struct mouse_dev {
    int fd; // /dev/input/mice or /dev/input/eventN (CLOEXEC)
    kms_cursor_t cur;
};

struct login_field {
    int x, y, w, h; // box rect on screen
    char text[256];
    size_t len;
    int password; // render as '*'
};

struct kms_ui {
    struct login_field fields[2];
    int focus;
    int tries;
    char status[128];
    // Filled when the password check passes, so start_session() gets the
    // resolved account and the exact user name that was typed. Sized like
    // the field text so the copy can never truncate.
    struct account acct;
    char name[256];
};

static void kms_screen_free(struct kms_screen *k) {
    for (int i = 0; i < 2; i++) {
        if (k->map[i] != NULL && k->map[i] != MAP_FAILED) {
            munmap(k->map[i], k->maplen[i]);
            k->map[i] = NULL;
        }
    }
    if (k->drm >= 0) {
        for (int i = 0; i < 2; i++) {
            if (k->fb[i] != 0) {
                struct kms_mode_rmfb rm = {.fb_id = k->fb[i]};
                (void)ioctl(k->drm, DRM_IOCTL_MODE_RMFB, &rm);
                k->fb[i] = 0;
            }
            if (k->handle[i] != 0) {
                struct kms_mode_destroy_dumb dd = {.handle = k->handle[i]};
                (void)ioctl(k->drm, DRM_IOCTL_MODE_DESTROY_DUMB, &dd);
                k->handle[i] = 0;
            }
        }
        close(k->drm);
        k->drm = -1;
    }
}

// Modeset /dev/dri/card0 and create two dumb-buffer framebuffers. Never
// calls SET_MASTER (AGENTS/INTEGRATION: mywima must acquire master after
// login execs the session). Returns 0 on success, -1 on any failure (the
// caller falls back to the console backend).
static int kms_screen_init(struct kms_screen *k) {
    memset(k, 0, sizeof *k);
    k->drm = -1;
    k->drm = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (k->drm < 0)
        return -1;

    // Resource counts, then ids (two-pass, as in kms_player).
    struct kms_mode_card_res res;
    memset(&res, 0, sizeof res);
    if (ioctl(k->drm, DRM_IOCTL_MODE_GETRESOURCES, &res) < 0)
        goto fail;
    uint32_t crtc_ids[8] = {0}, connector_ids[8] = {0};
    res.crtc_id_ptr = (uint64_t)(uintptr_t)crtc_ids;
    res.connector_id_ptr = (uint64_t)(uintptr_t)connector_ids;
    if (ioctl(k->drm, DRM_IOCTL_MODE_GETRESOURCES, &res) < 0)
        goto fail;
    if (res.count_crtcs == 0 || res.count_connectors == 0 ||
        crtc_ids[0] == 0 || connector_ids[0] == 0)
        goto fail;
    k->crtc_id = crtc_ids[0];

    // Display mode from the first connector's first mode.
    struct kms_mode_modeinfo modes[8];
    memset(modes, 0, sizeof modes);
    struct kms_mode_get_connector conn;
    memset(&conn, 0, sizeof conn);
    conn.connector_id = connector_ids[0];
    conn.modes_ptr = (uint64_t)(uintptr_t)modes;
    conn.count_modes = 8;
    if (ioctl(k->drm, DRM_IOCTL_MODE_GETCONNECTOR, &conn) < 0)
        goto fail;
    if (conn.count_modes == 0 || modes[0].hdisplay == 0 ||
        modes[0].vdisplay == 0)
        goto fail;
    k->mode = modes[0];
    k->w = modes[0].hdisplay;
    k->h = modes[0].vdisplay;

    // Two dumb buffers -> two framebuffers, double buffered.
    for (int i = 0; i < 2; i++) {
        struct kms_mode_create_dumb creq;
        memset(&creq, 0, sizeof creq);
        creq.width = k->w;
        creq.height = k->h;
        creq.bpp = 32;
        if (ioctl(k->drm, DRM_IOCTL_MODE_CREATE_DUMB, &creq) < 0)
            goto fail;
        k->handle[i] = creq.handle;
        k->pitch = creq.pitch;
        struct kms_mode_map_dumb mreq;
        memset(&mreq, 0, sizeof mreq);
        mreq.handle = creq.handle;
        if (ioctl(k->drm, DRM_IOCTL_MODE_MAP_DUMB, &mreq) < 0)
            goto fail;
        k->maplen[i] = creq.size;
        k->map[i] = mmap(NULL, creq.size, PROT_READ | PROT_WRITE, MAP_SHARED,
                         k->drm, (off_t)mreq.offset);
        if (k->map[i] == MAP_FAILED) {
            k->map[i] = NULL;
            goto fail;
        }
        memset(k->map[i], 0, creq.size);
        struct kms_mode_fb_cmd fb;
        memset(&fb, 0, sizeof fb);
        fb.width = k->w;
        fb.height = k->h;
        fb.pitch = creq.pitch;
        fb.bpp = 32;
        fb.depth = 24;
        fb.handle = creq.handle;
        if (ioctl(k->drm, DRM_IOCTL_MODE_ADDFB, &fb) < 0)
            goto fail;
        k->fb[i] = fb.fb_id;
    }

    // Put fb0 on the screen.
    struct kms_mode_crtc set;
    memset(&set, 0, sizeof set);
    set.crtc_id = k->crtc_id;
    set.fb_id = k->fb[0];
    set.mode_valid = 1;
    set.mode = k->mode;
    if (ioctl(k->drm, DRM_IOCTL_MODE_SETCRTC, &set) < 0)
        goto fail;
    k->front = 0;
    return 0;

fail:
    kms_screen_free(k);
    return -1;
}

// Commit the back buffer to the scanout. Returns the ioctl result; on a
// failed flip (e.g. EBUSY while the previous one is pending) the caller
// keeps the same front index and simply redraws next time.
static int kms_flip(struct kms_screen *k) {
    struct kms_mode_page_flip flip;
    memset(&flip, 0, sizeof flip);
    int back = k->front ^ 1;
    flip.crtc_id = k->crtc_id;
    flip.fb_id = k->fb[back];
    int rc = ioctl(k->drm, DRM_IOCTL_MODE_PAGE_FLIP, &flip);
    if (rc == 0)
        k->front = back;
    return rc;
}

// ── drawing (all into the back buffer) ──

static unsigned char *kms_back(struct kms_screen *k) {
    return (unsigned char *)k->map[k->front ^ 1];
}

static void kms_pixel(struct kms_screen *k, int x, int y, uint32_t c) {
    if ((unsigned)x >= k->w || (unsigned)y >= k->h)
        return;
    unsigned char *p =
        kms_back(k) + (size_t)y * k->pitch + (size_t)x * 4;
    p[0] = (unsigned char)(c & 0xFF);        // B
    p[1] = (unsigned char)((c >> 8) & 0xFF); // G
    p[2] = (unsigned char)((c >> 16) & 0xFF); // R
    p[3] = 0xFF;
}

static void kms_fill(struct kms_screen *k, int x, int y, int w, int h,
                     uint32_t c) {
    if (x < 0) {
        w += x;
        x = 0;
    }
    if (y < 0) {
        h += y;
        y = 0;
    }
    if (x + w > (int)k->w)
        w = (int)k->w - x;
    if (y + h > (int)k->h)
        h = (int)k->h - y;
    if (w <= 0 || h <= 0)
        return;
    unsigned char *b = kms_back(k);
    unsigned char rb = (unsigned char)(c & 0xFF);
    unsigned char gb = (unsigned char)((c >> 8) & 0xFF);
    unsigned char bb = (unsigned char)((c >> 16) & 0xFF);
    for (int yy = 0; yy < h; yy++) {
        unsigned char *row = b + (size_t)(y + yy) * k->pitch + (size_t)x * 4;
        for (int xx = 0; xx < w; xx++) {
            row[xx * 4 + 0] = rb;
            row[xx * 4 + 1] = gb;
            row[xx * 4 + 2] = bb;
            row[xx * 4 + 3] = 0xFF;
        }
    }
}

static void kms_rect_outline(struct kms_screen *k, int x, int y, int w, int h,
                             uint32_t c) {
    kms_fill(k, x, y, w, 1, c);
    kms_fill(k, x, y + h - 1, w, 1, c);
    kms_fill(k, x, y, 1, h, c);
    kms_fill(k, x + w - 1, y, 1, h, c);
}

static void kms_glyph(struct kms_screen *k, int x, int y, unsigned char ch,
                      uint32_t fg, int scale) {
    if (ch >= 128)
        ch = '?';
    const unsigned char *g = font8x8_basic[ch];
    for (int row = 0; row < 8; row++) {
        unsigned char bits = g[row];
        for (int col = 0; col < 8; col++) {
            if (bits & (0x80 >> col)) {
                if (scale == 1)
                    kms_pixel(k, x + col, y + row, fg);
                else
                    kms_fill(k, x + col * scale, y + row * scale, scale,
                             scale, fg);
            }
        }
    }
}

static void kms_text(struct kms_screen *k, int x, int y, const char *s,
                     uint32_t fg, int scale) {
    int cx = x;
    for (const char *p = s; *p != '\0'; p++) {
        if (*p == '\n') {
            cx = x;
            y += 8 * scale;
            continue;
        }
        kms_glyph(k, cx, y, (unsigned char)*p, fg, scale);
        cx += 8 * scale;
    }
}

static int kms_text_w(const char *s, int scale) {
    int w = 0;
    for (const char *p = s; *p != '\0' && *p != '\n'; p++)
        w++;
    return w * 8 * scale;
}

static void kms_text_center(struct kms_screen *k, int y, const char *s,
                            uint32_t fg, int scale) {
    kms_text(k, ((int)k->w - kms_text_w(s, scale)) / 2, y, s, fg, scale);
}

// 16x17 arrow cursor, one 16-bit mask per row, bit 15 = leftmost pixel:
// rows 0..10 a growing triangle, rows 11..16 the tail at x=4..6.
static const uint16_t kms_cursor_sprite[17] = {
    0x8000, 0xC000, 0xE000, 0xF000, 0xF800, 0xFC00, 0xFE00, 0xFF00,
    0xFF80, 0xFFC0, 0xFFE0,
    0x0E00, 0x0E00, 0x0E00, 0x0E00, 0x0E00, 0x0E00,
};

static void kms_draw_cursor(struct kms_screen *k, int x, int y) {
    // Two passes: a black drop shadow at (+1,+1), then white on top.
    for (int pass = 0; pass < 2; pass++) {
        uint32_t c = pass == 0 ? 0x000000u : 0xFFFFFFu;
        int ox = pass, oy = pass;
        for (int row = 0; row < 17; row++) {
            uint16_t m = kms_cursor_sprite[row];
            for (int col = 0; col < 16; col++) {
                if (m & (0x8000u >> col))
                    kms_pixel(k, x + ox + col, y + oy + row, c);
            }
        }
    }
}

// ── mouse ──

// Open the pointer device: /dev/input/mice first, else the first
// /dev/input/eventN advertising REL or ABS capability. Fills the cursor
// state (abs maxima from EVIOCGABS when available). Returns the fd or -1.
static int mouse_open(kms_cursor_t *cur, int screen_w, int screen_h) {
    kms_cursor_init(cur, screen_w, screen_h);
    int fd = open("/dev/input/mice", O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        for (int i = 0; i < 16 && fd < 0; i++) {
            char path[64];
            snprintf(path, sizeof path, "/dev/input/event%d", i);
            fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
            if (fd < 0)
                continue;
            unsigned char types[8];
            memset(types, 0, sizeof types);
            // EVIOCGBIT(0, 8): bitmap of event types present (bit n = type
            // n). A pointer device has EV_REL (bit 2) or EV_ABS (bit 3).
            if (ioctl(fd, KMS_EVIOCGBIT0_8, types) == 0 &&
                (types[0] & ((1u << KMS_EV_REL) | (1u << KMS_EV_ABS))) != 0)
                break;
            close(fd);
            fd = -1;
        }
    }
    if (fd < 0)
        return -1;
    struct kms_absinfo ai;
    for (int axis = 0; axis < 2; axis++) {
        memset(&ai, 0, sizeof ai);
        if (ioctl(fd, KMS_EVIOCGABS(axis), &ai) == 0) {
            if (axis == 0)
                cur->absmax_x = ai.maximum;
            else
                cur->absmax_y = ai.maximum;
        }
    }
    return fd;
}

// Drain whatever the pointer device has queued. Returns 1 exactly on a
// left-button press edge (a click). Handles both wire formats: DragOS
// serves 24-byte evdev records (mice and eventN nodes alike); real Linux
// /dev/input/mice serves 3/4-byte PS/2 packets.
static int mouse_poll(struct mouse_dev *m) {
    int click = 0;
    unsigned char buf[64];
    for (;;) {
        ssize_t n = read(m->fd, buf, sizeof buf);
        if (n <= 0)
            return click; // EAGAIN (non-blocking), EOF or error
        if (n >= 24 && n % 24 == 0) {
            for (ssize_t i = 0; i < n; i += 24) {
                int kind, a, b;
                if (kms_mouse_decode_evdev(buf + i, &kind, &a, &b))
                    click |= kms_cursor_event(&m->cur, kind, a, b);
            }
        } else if (n == 3 || n == 4) {
            int dx, dy, buttons;
            if (kms_mouse_decode_ps2(buf, (int)n, &dx, &dy, &buttons))
                click |= kms_cursor_ps2(&m->cur, dx, dy, buttons);
        }
        // Any other size: drop and resynchronize on the next read.
    }
}

// ── UI ──

static void kms_render(struct kms_screen *k, struct kms_ui *ui,
                       const kms_cursor_t *cur, int caret_on) {
    kms_fill(k, 0, 0, (int)k->w, (int)k->h, 0x101828u); // background

    int cx = (int)k->w / 2;
    int cy = (int)k->h / 2;

    // Title + accent bar.
    kms_text_center(k, cy - 280, "DragOS", 0xE8EAEDu, 3);
    kms_fill(k, cx - 60, cy - 280 + 24 + 12, 120, 3, 0x3584E4u);

    // Fields.
    for (int i = 0; i < 2; i++) {
        struct login_field *f = &ui->fields[i];
        const char *label = i == 0 ? "Username" : "Password";
        kms_text(k, f->x, f->y - 22, label, 0x9AA4B0u, 2);
        kms_fill(k, f->x, f->y, f->w, f->h, 0x1C2738u);
        kms_rect_outline(k, f->x, f->y, f->w, f->h,
                         i == ui->focus ? 0x6FA8DCu : 0x4A5A70u);
        char shown[256];
        if (f->password) {
            size_t n = f->len < sizeof shown - 1 ? f->len : sizeof shown - 1;
            for (size_t j = 0; j < n; j++)
                shown[j] = '*';
            shown[n] = '\0';
        } else {
            snprintf(shown, sizeof shown, "%s", f->text);
        }
        int tx = f->x + 10;
        int ty = f->y + (f->h - 8) / 2;
        kms_text(k, tx, ty, shown, 0xE8EAEDu, 1);
        if (i == ui->focus && caret_on) {
            int cw = kms_text_w(shown, 1);
            kms_fill(k, tx + cw + 2, f->y + 6, 2, f->h - 12, 0xE8EAEDu);
        }
    }

    // Status line (errors), then the hint.
    if (ui->status[0] != '\0')
        kms_text_center(k, cy + 10, ui->status, 0xE06C75u, 1);
    kms_text_center(k, (int)k->h - 40,
                    "Click a field or press Tab to switch - Enter to submit",
                    0x6B7684u, 1);

    // Software cursor on top of everything.
    kms_draw_cursor(k, cur->x, cur->y);
}

static int kms_in_box(const struct login_field *f, int x, int y) {
    return x >= f->x && x < f->x + f->w && y >= f->y && y < f->y + f->h;
}

// Put stdin into the raw mode the KMS keyboard loop wants. The saved state
// is wired into the console path's restore mechanism (tty_orig/tty_saved),
// so signal_exit() and session_cleanup() leave the tty sane on every path.
static void kms_tty_raw(void) {
    struct termios t;
    if (tcgetattr(STDIN_FILENO, &t) != 0)
        return;
    tty_orig = t;
    tty_saved = 1;
    t.c_iflag &= ~(ICRNL | IGNCR | INLCR | ISTRIP | IXON | IXOFF | BRKINT);
    t.c_oflag &= ~OPOST;
    // ISIG stays on: ^C/^Z/^\ still terminate login, and signal_exit()
    // restores the terminal through the same tty_orig wiring.
    t.c_lflag &= ~(ECHO | ICANON | IEXTEN);
    t.c_cc[VMIN] = 1;
    t.c_cc[VTIME] = 0;
    (void)tcsetattr(STDIN_FILENO, TCSANOW, &t);
}

static long kms_ms_since(const struct timespec *a, const struct timespec *b) {
    return (b->tv_sec - a->tv_sec) * 1000L +
           (b->tv_nsec - a->tv_nsec) / 1000000L;
}

// Set the on-screen status line, mirroring it to stdout as well: the KMS
// UI owns the screen, but the tty (console, serial log, or the probe's pty)
// is where an operator -- or initrd/login_kms_probe.c -- watches progress.
static void kms_set_status(struct kms_ui *ui, const char *msg) {
    snprintf(ui->status, sizeof ui->status, "%s", msg);
    if (ui->status[0] != '\0') {
        fputs(ui->status, stdout);
        fputc('\n', stdout);
        fflush(stdout);
    }
}

// Handle one keyboard byte against the focused field. `submit` is set to 1
// when the password was accepted (caller starts the session) or -1 when
// login must give up.
static void kms_key(struct kms_ui *ui, unsigned char c, int *submit) {
    struct login_field *f = &ui->fields[ui->focus];

    if (c == '\r' || c == '\n') {
        f->text[f->len] = '\0';
        if (ui->focus == 0) {
            // User name: resolve it, then move to the password field.
            if (f->len == 0) {
                kms_set_status(ui, "Enter a user name");
                return;
            }
            struct account acct;
            if (!lookup_passwd(f->text, &acct)) {
                kms_set_status(ui, "Login incorrect");
                f->len = 0;
                f->text[0] = '\0';
                return;
            }
            struct login_field *p = &ui->fields[1];
            p->len = 0;
            p->text[0] = '\0';
            ui->focus = 1;
            ui->status[0] = '\0';
            return;
        }
        // Password: re-resolve the user name from the field (it may have
        // been edited via Tab since the last resolve) and check.
        struct account acct;
        const struct login_field *u = &ui->fields[0];
        if (u->len == 0 || !lookup_passwd(u->text, &acct)) {
            kms_set_status(ui, "Login incorrect");
            f->len = 0;
            f->text[0] = '\0';
            ui->focus = 0;
            return;
        }
        if (check_password(u->text, f->text, &acct)) {
            ui->acct = acct;
            snprintf(ui->name, sizeof ui->name, "%s", u->text);
            *submit = 1;
            return;
        }
        ui->tries++;
        kms_set_status(ui, "Login incorrect");
        f->len = 0;
        f->text[0] = '\0';
        ui->focus = 0;
        if (ui->tries >= MAX_TRIES)
            *submit = -1;
        return;
    }

    if (c == 0x7F || c == 0x08) { // backspace / DEL
        if (f->len > 0)
            f->text[--f->len] = '\0';
        return;
    }
    if (c == 0x15) { // Ctrl+U: clear the field (line-discipline KILL)
        f->len = 0;
        f->text[0] = '\0';
        return;
    }
    if (c == 0x09) { // Tab: toggle focus
        ui->focus ^= 1;
        return;
    }
    if (c >= 0x20 && c < 0x7F) {
        if (f->len < sizeof f->text - 1) {
            f->text[f->len++] = (char)c;
            f->text[f->len] = '\0';
        }
    }
}

// The KMS login loop. Returns -1 when the backend could not start (caller
// falls back to the console path), 1 when login gives up (MAX_TRIES or the
// tty is gone). On success it never returns: start_session() execs.
static int kms_login_loop(const char *session_prog) {
    struct kms_screen k;
    if (kms_screen_init(&k) != 0) {
        fprintf(stderr, "login: KMS init failed; console fallback\n");
        return -1;
    }

    struct mouse_dev mouse;
    mouse.fd = mouse_open(&mouse.cur, (int)k.w, (int)k.h);
    // No pointer device is not fatal: keyboard-only login still works.

    struct kms_ui ui;
    memset(&ui, 0, sizeof ui);
    int cx = (int)k.w / 2;
    int box_w = 360, box_h = 36;
    ui.fields[0].x = cx - box_w / 2;
    ui.fields[0].y = (int)k.h / 2 - 140;
    ui.fields[0].w = box_w;
    ui.fields[0].h = box_h;
    ui.fields[1].x = cx - box_w / 2;
    ui.fields[1].y = (int)k.h / 2 - 60;
    ui.fields[1].w = box_w;
    ui.fields[1].h = box_h;
    ui.fields[1].password = 1;

    kms_tty_raw();

    // First frame, then the marker the probe (and any log watcher) waits
    // on: everything up to here succeeded, the UI is on the scanout.
    kms_render(&k, &ui, &mouse.cur, 1);
    (void)kms_flip(&k);
    printf("LOGIN_KMS active\n");
    fflush(stdout);

    int caret_on = 1;
    int dirty = 0; // the first frame is already on screen
    struct timespec last_blink;
    clock_gettime(CLOCK_MONOTONIC, &last_blink);

    for (;;) {
        struct pollfd pf[2];
        int np = 0;
        pf[np].fd = STDIN_FILENO;
        pf[np].events = POLLIN;
        pf[np].revents = 0;
        np++;
        if (mouse.fd >= 0) {
            pf[np].fd = mouse.fd;
            pf[np].events = POLLIN;
            pf[np].revents = 0;
            np++;
        }
        int pr = poll(pf, (nfds_t)np, 100);
        if (pr < 0 && errno != EINTR)
            break; // tty gone (EIO/NODEV): give up
        if (pr > 0) {
            if ((pf[0].revents & (POLLIN | POLLHUP | POLLERR)) != 0) {
                unsigned char c;
                ssize_t n = read(STDIN_FILENO, &c, 1);
                if (n <= 0) {
                    // EOF (n == 0) or hangup/EIO (n < 0, e.g. the pty
                    // master was closed): nobody left to log in.
                    restore_tty();
                    if (mouse.fd >= 0)
                        close(mouse.fd);
                    kms_screen_free(&k);
                    return 1;
                }
                {
                    int submit = 0;
                    kms_key(&ui, c, &submit);
                    dirty = 1;
                    if (submit == 1) {
                        // Authenticated: hand the terminal and the display
                        // back before dropping privileges.
                        restore_tty();
                        if (mouse.fd >= 0)
                            close(mouse.fd);
                        kms_screen_free(&k);
                        start_session(&ui.acct, ui.name, session_prog);
                        // start_session never returns.
                    }
                    if (submit == -1) {
                        restore_tty();
                        if (mouse.fd >= 0)
                            close(mouse.fd);
                        kms_screen_free(&k);
                        return 1;
                    }
                }
            }
            if (mouse.fd >= 0 && (pf[1].revents & POLLIN) != 0) {
                if (mouse_poll(&mouse)) {
                    // Left-button press: click-to-focus.
                    for (int i = 0; i < 2; i++) {
                        if (kms_in_box(&ui.fields[i], mouse.cur.x,
                                       mouse.cur.y))
                            ui.focus = i;
                    }
                    dirty = 1;
                }
            }
        }
        // Caret blink (and any pending redraw).
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (kms_ms_since(&last_blink, &now) >= 500) {
            caret_on = !caret_on;
            last_blink = now;
            dirty = 1;
        }
        if (!dirty)
            continue;
        dirty = 0;
        kms_render(&k, &ui, &mouse.cur, caret_on);
        (void)kms_flip(&k);
    }

    restore_tty();
    if (mouse.fd >= 0)
        close(mouse.fd);
    kms_screen_free(&k);
    return 1;
}

// ── console backend (the original getty-style path) ──

static int console_login(const char *session_prog) {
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

        start_session(&acct, name, session_prog);
    }
    return 1; // too many failures
}

int main(int argc, char **argv) {
    const char *session = argc > 1 ? argv[1] : NULL;

    // KMS full-screen backend when there is a real terminal to read keys
    // from. Pipe/redirected stdin (harness tests, scripts) and LOGIN_CONSOLE=1
    // keep the console path; a KMS init failure also falls through to it, so
    // headless boots and DRM-less machines are unaffected.
    if (isatty(STDIN_FILENO) && getenv("LOGIN_CONSOLE") == NULL) {
        int rc = kms_login_loop(session);
        if (rc == -1)
            ; // backend unavailable: console fallback below
        else
            return rc; // 1: gave up (session exec never returns)
    }
    return console_login(session);
}
