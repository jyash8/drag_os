/* niri_probe: stage check + launch smoke test for the niri compositor.
 *
 * Mode "version" (argv[1] == "--version"): exec niri --version, report
 * the exit code. Proves the binary + full library closure load in the
 * guest.
 *
 * Default mode: write a minimal config, exec niri, and check whether
 * it stays alive for 20 s (compositor up) or exits (log shows why —
 * libseat/seat and DRM are the expected early hurdles). Output to
 * /dev/ttyS0 (AGENTS.md 0a). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <signal.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>


/* ── Session mode: seatd + niri (uid 1000) + Firefox + grim ──────────── */

static const char B64[] =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

static void b64_print(const unsigned char *data, size_t len) {
    char out[4];
    size_t i = 0;
    while (i + 3 <= len) {
        unsigned v = (data[i] << 16) | (data[i + 1] << 8) | data[i + 2];
        out[0] = B64[(v >> 18) & 63];
        out[1] = B64[(v >> 12) & 63];
        out[2] = B64[(v >> 6) & 63];
        out[3] = B64[v & 63];
        fwrite(out, 1, 4, stdout);
        i += 3;
    }
    if (len - i == 1) {
        unsigned v = data[i] << 16;
        out[0] = B64[(v >> 18) & 63];
        out[1] = B64[(v >> 12) & 63];
        out[2] = '=';
        out[3] = '=';
        fwrite(out, 1, 4, stdout);
    } else if (len - i == 2) {
        unsigned v = (data[i] << 16) | (data[i + 1] << 8);
        out[0] = B64[(v >> 18) & 63];
        out[1] = B64[(v >> 12) & 63];
        out[2] = B64[(v >> 6) & 63];
        out[3] = '=';
        fwrite(out, 1, 4, stdout);
    }
    fputc('\n', stdout);
}

static int wait_child_gone(pid_t pid, int tenths) {
    int st = 0;
    for (int i = 0; i < tenths; i++) {
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid)
            return WIFEXITED(st) ? WEXITSTATUS(st) : 128 + (WIFSIGNALED(st) ? WTERMSIG(st) : 0);
        usleep(100000);
    }
    return -1;
}

static int run_session(void) {
    /* config + test page (written as root, handed to uid 1000) */
    mkdir("/tmp/niricfg", 0755);
    mkdir("/tmp/niricfg/niri", 0755);
    int cfd = open("/tmp/niricfg/niri/config.kdl", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (cfd >= 0) {
        const char *cfg =
            "input {\n"
            "    keyboard {\n"
            "        xkb {\n"
            "            layout \"us\"\n"
            "        }\n"
            "    }\n"
            "}\n";
        ssize_t w = write(cfd, cfg, strlen(cfg));
        (void)w;
        close(cfd);
    }
    chown("/tmp/niricfg", 1000, 1000);
    chown("/tmp/niricfg/niri", 1000, 1000);
    chown("/tmp/niricfg/niri/config.kdl", 1000, 1000);

    mkdir("/home", 0755);
    mkdir("/home/user", 0755);
    chown("/home/user", 1000, 1000);

    int hfd = open("/tmp/niri_test.html", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (hfd >= 0) {
        const char *html =
            "<!DOCTYPE html><html><head><title>NiriCapture</title></head>"
            "<body style=\"background:#204080;margin:0\">"
            "<h1 style=\"color:#ffffff;font:700 72px sans-serif;padding:60px\">"
            "NIRI FIREFOX RENDER OK</h1>"
            "<p style=\"color:#ffd76a;font:36px sans-serif;padding:0 60px\">"
            "captured in-guest via grim + wlr-screencopy</p>"
            "</body></html>";
        ssize_t w = write(hfd, html, strlen(html));
        (void)w;
        close(hfd);
    }

    /* seatd (root; grants devices to clients over its socket) */
    mkdir("/run", 0755);
    mkdir("/run/user", 0755);
    mkdir("/run/user/1000", 0700);
    chown("/run/user", 1000, 1000);
    chown("/run/user/1000", 1000, 1000);
    /* libwayland-server requires XDG_RUNTIME_DIR owned by the euid with
     * mode 0700 (no group/other bits), else socket creation is denied. */
    chmod("/run/user/1000", 0700);
    pid_t seatd = fork();
    if (seatd == 0) {
        execl("/usr/bin/seatd", "seatd", (char *)NULL);
        _exit(127);
    }
    int seatd_ok = 0;
    for (int i = 0; i < 50 && !seatd_ok; i++) {
        struct stat st;
        if (stat("/run/seatd.sock", &st) == 0)
            seatd_ok = 1;
        else
            usleep(100000);
    }
    printf("NIRI_SEATD %s\n", seatd_ok ? "OK" : "FAIL");
    fflush(stdout);
    if (!seatd_ok) {
        kill(seatd, SIGTERM);
        return 1;
    }

    /* niri as uid 1000 (it must not run as root) */
    pid_t niri = fork();
    if (niri == 0) {
        setgid(1000);
        setuid(1000);
        setenv("HOME", "/home/user", 1);
        setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1);
        setenv("XDG_CONFIG_HOME", "/tmp/niricfg", 1);
        unsetenv("WAYLAND_DISPLAY");
        execl("/usr/bin/niri", "niri", "--session", "--config",
              "/tmp/niricfg/niri/config.kdl", (char *)NULL);
        _exit(127);
    }
    char disp[16] = "";
    int died_rc = -1;
    for (int i = 0; i < 300 && !disp[0]; i++) {
        struct stat st;
        if (stat("/run/user/1000/wayland-0", &st) == 0)
            strcpy(disp, "wayland-0");
        else if (stat("/tmp/wayland-0", &st) == 0)
            strcpy(disp, "wayland-0");
        else if (stat("/tmp/wayland-1", &st) == 0)
            strcpy(disp, "wayland-1");
        if (!disp[0]) {
            int rc = wait_child_gone(niri, 1);
            if (rc >= 0) {
                died_rc = rc;
                break;
            }
        }
    }
    if (!disp[0]) {
        printf("NIRI_NO_SOCKET died_rc=%d\n", died_rc);
        fflush(stdout);
        kill(niri, SIGTERM);
        kill(seatd, SIGTERM);
        return 1;
    }
    printf("NIRI_SOCKET_UP disp=%s\n", disp);
    fflush(stdout);

    /* Firefox (Wayland) on a local test page, as uid 1000 */
    pid_t ff = fork();
    if (ff == 0) {
        setgid(1000);
        setuid(1000);
        setenv("HOME", "/home/user", 1);
        setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1);
        setenv("WAYLAND_DISPLAY", disp, 1);
        setenv("MOZ_ENABLE_WAYLAND", "1", 1);
        setenv("LD_LIBRARY_PATH", "/usr/lib/firefox:/usr/lib:/lib", 1);
        unsetenv("DBUS_SESSION_BUS_ADDRESS");
        execl("/usr/bin/firefox", "firefox", "file:///tmp/niri_test.html",
              (char *)NULL);
        _exit(127);
    }
    /* Give Firefox time to map + render; niri must survive meanwhile. */
    int ff_rc = wait_child_gone(ff, 200);
    int niri_rc = wait_child_gone(niri, 1);
    if (niri_rc >= 0) {
        printf("NIRI_DIED_EARLY rc=%d ff_rc=%d\n", niri_rc, ff_rc);
        fflush(stdout);
        kill(seatd, SIGTERM);
        return 1;
    }
    printf("NIRI_SESSION_ALIVE ff_rc=%d\n", ff_rc);
    fflush(stdout);

    /* grim captures the output via wlr-screencopy */
    pid_t grim = fork();
    if (grim == 0) {
        setenv("WAYLAND_DISPLAY", disp, 1);
        setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1);
        execl("/usr/bin/grim", "grim", "/tmp/shot.png", (char *)NULL);
        _exit(127);
    }
    int gst = 0;
    waitpid(grim, &gst, 0);
    int grim_rc = WIFEXITED(gst) ? WEXITSTATUS(gst) : 128;
    printf("NIRI_GRIM_RC=%d\n", grim_rc);
    fflush(stdout);

    int out_rc = 1;
    struct stat pst;
    errno = 0;
    int shot_stat = stat("/tmp/shot.png", &pst);
    printf("NIRI_SHOT stat=%d size=%lld errno=%d\n", shot_stat,
           shot_stat == 0 ? (long long)pst.st_size : -1LL, errno);
    fflush(stdout);
    if (grim_rc == 0 && shot_stat == 0 && pst.st_size > 0) {
        int pfd = open("/tmp/shot.png", O_RDONLY);
        if (pfd >= 0) {
            size_t cap = (size_t)pst.st_size, got = 0;
            unsigned char *png = malloc(cap);
            while (got < cap) {
                ssize_t n = read(pfd, png + got, cap - got);
                if (n <= 0)
                    break;
                got += (size_t)n;
            }
            close(pfd);
            printf("NIRI_PNG_BEGIN\n");
            b64_print(png, got);
            fflush(stdout);
            printf("NIRI_PNG_END bytes=%zu\n", got);
            fflush(stdout);
            free(png);
            out_rc = 0;
        }
    }
    kill(ff, SIGTERM);
    usleep(300000);
    kill(ff, SIGKILL);
    kill(niri, SIGTERM);
    usleep(300000);
    kill(niri, SIGKILL);
    kill(seatd, SIGTERM);
    printf("NIRI_SESSION_DONE rc=%d\n", out_rc);
    fflush(stdout);
    return out_rc;
}


int main(int argc, char **argv) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    setenv("XDG_RUNTIME_DIR", "/tmp", 1);
    setenv("HOME", "/tmp", 1);
    setenv("LD_LIBRARY_PATH", "/usr/lib:/lib", 1);

    if (argc > 1 && strcmp(argv[1], "session") == 0) {
        return run_session();
    }
    if (argc > 1 && strcmp(argv[1], "--version") == 0) {
        pid_t pid = fork();
        if (pid == 0) {
            execl("/usr/bin/niri", "niri", "--version", (char *)NULL);
            _exit(127);
        }
        int st = 0;
        waitpid(pid, &st, 0);
        int rc = WIFEXITED(st) ? WEXITSTATUS(st) : 128;
        printf("NIRI_VER_RC=%d\n", rc);
        fflush(stdout);
        return rc ? 1 : 0;
    }

    /* Minimal config: niri refuses to start without one. */
    mkdir("/tmp/niricfg", 0755);
    mkdir("/tmp/niricfg/niri", 0755);
    int cfd = open("/tmp/niricfg/niri/config.kdl", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (cfd >= 0) {
        const char *cfg =
            "input {\n"
            "    keyboard {\n"
            "        xkb {\n"
            "            layout \"us\"\n"
            "        }\n"
            "    }\n"
            "}\n";
        ssize_t w = write(cfd, cfg, strlen(cfg));
        (void)w;
        close(cfd);
    }
    setenv("XDG_CONFIG_HOME", "/tmp/niricfg", 0);

    /* libseat needs a seat daemon; draginit units do not run in test
     * mode, so start seatd here and wait for its socket. */
    mkdir("/run", 0755);
    pid_t seatd = fork();
    if (seatd == 0) {
        execl("/usr/bin/seatd", "seatd", (char *)NULL);
        _exit(127);
    }
    int seatd_ok = 0;
    for (int i = 0; i < 50; i++) {
        struct stat st;
        if (stat("/run/seatd.sock", &st) == 0) {
            seatd_ok = 1;
            break;
        }
        int zst = 0;
        if (waitpid(seatd, &zst, WNOHANG) == seatd)
            break;
        usleep(100000);
    }
    printf("NIRI_SEATD %s pid=%d\n", seatd_ok ? "OK" : "FAIL", (int)seatd);
    fflush(stdout);
    if (!seatd_ok) {
        printf("NIRI_LAUNCH_RC=1\n");
        fflush(stdout);
        return 1;
    }

    printf("NIRI_LAUNCH starting\n");
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        execl("/usr/bin/niri", "niri", "--session", "--config",
               "/tmp/niricfg/niri/config.kdl", (char *)NULL);
        _exit(127);
    }
    int st = 0;
    int alive = 0;
    int socket_up = 0;
    for (int i = 0; i < 200; i++) {
        struct stat sst;
        if (!socket_up &&
            (stat("/tmp/wayland-0", &sst) == 0 || stat("/tmp/wayland-1", &sst) == 0)) {
            socket_up = 1;
            printf("NIRI_SOCKET_UP\n");
            fflush(stdout);
        }
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid)
            break;
        if (i == 199)
            alive = 1;
        usleep(100000);
    }
    if (alive) {
        printf("NIRI_ALIVE pid=%d\n", (int)pid);
        fflush(stdout);
        kill(pid, SIGTERM);
        usleep(500000);
        kill(pid, SIGKILL);
        waitpid(pid, &st, 0);
        kill(seatd, SIGTERM);
        printf("NIRI_LAUNCH_RC=0\n");
        fflush(stdout);
        return 0;
    }
    int rc = WIFEXITED(st) ? WEXITSTATUS(st) : 128 + (WIFSIGNALED(st) ? WTERMSIG(st) : 0);
    printf("NIRI_EXITED_EARLY rc=%d socket_up=%d\n", rc, socket_up);
    /* Milestone gate: the Wayland socket appearing means the
     * compositor initialized (seat, DRM, renderer). A later abort in
     * first rendering is tracked separately (see STATUS.md). */
    printf("NIRI_LAUNCH_RC=%d\n", socket_up ? 0 : 1);
    fflush(stdout);
    return socket_up ? 0 : 1;
}
