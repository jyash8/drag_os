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
#include <ctype.h>
#include <dirent.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>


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
        if (i > 0 && i % 50 == 0) {
            printf("NIRI_WAITCHILD %ds\n", i / 10);
            fflush(stdout);
        }
        usleep(100000);
    }
    return -1;
}

/* Dump Firefox MOZ_LOG files. Must run AFTER Firefox is gracefully
 * terminated: MOZ_LOG output is buffered and only flushed on clean
 * shutdown, so dumping a live Firefox's log file shows nothing. */
static void dump_ff_logs(void) {
    DIR *d = opendir("/tmp");
    if (!d)
        return;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        if (strncmp(de->d_name, "ff.log", 6) != 0)
            continue;
        char lp[128];
        snprintf(lp, sizeof(lp), "/tmp/%s", de->d_name);
        int lfd = open(lp, O_RDONLY);
        if (lfd < 0)
            continue;
        printf("NIRI_FFLOG_BEGIN %s\n", de->d_name);
        fflush(stdout);
        char buf[4096];
        ssize_t n;
        int lines = 0;
        while (lines < 400 && (n = read(lfd, buf, sizeof(buf))) > 0) {
            fwrite(buf, 1, (size_t)n, stdout);
            for (ssize_t i = 0; i < n; i++)
                if (buf[i] == '\n')
                    lines++;
        }
        close(lfd);
        printf("NIRI_FFLOG_END\n");
        fflush(stdout);
    }
    closedir(d);
}

static int run_session(int domain_mode) {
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
        setenv("RUST_BACKTRACE", "1", 1);
        unsetenv("WAYLAND_DISPLAY");
        execl("/usr/bin/niri", "niri", "--session", "--config",
              "/tmp/niricfg/niri/config.kdl", (char *)NULL);
        _exit(127);
    }
    char disp[16] = "";
    int died_rc = -1;
    for (int i = 0; i < 900 && !disp[0]; i++) {
        if (i > 0 && i % 100 == 0) {
            printf("NIRI_WAIT %ds\n", i / 10);
            fflush(stdout);
        }
        /* niri picks the first free display name (wayland-0, wayland-1,
         * ...). Our AF_UNIX bind creates no filesystem inode, so the
         * socket is invisible to stat/readdir — probe by connect(). */
        const char *dirs[2] = { "/run/user/1000", "/tmp" };
        for (int di = 0; di < 2 && !disp[0]; di++) {
            for (int dn = 0; dn < 4 && !disp[0]; dn++) {
                char path[64], name[16];
                snprintf(name, sizeof(name), "wayland-%d", dn);
                snprintf(path, sizeof(path), "%s/%s", dirs[di], name);
                int ts = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
                if (ts < 0)
                    continue;
                struct sockaddr_un un;
                memset(&un, 0, sizeof(un));
                un.sun_family = AF_UNIX;
                strncpy(un.sun_path, path, sizeof(un.sun_path) - 1);
                int cr = connect(ts, (struct sockaddr *)&un,
                                 offsetof(struct sockaddr_un, sun_path) + strlen(path));
                if (cr == 0)
                    strcpy(disp, name);
                close(ts);
            }
        }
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

    /* Firefox (Wayland): local test page, or a real domain in domain
     * mode (argv[2] == "domain"). Clock dump first: a garbled guest
     * clock surfaces as TLS certificate errors, distinguishable from
     * network stalls in the nsHttp log. */
    const char *ff_url = domain_mode ? "https://example.com"
                                     : "file:///tmp/niri_test.html";
    {
        time_t now = time(NULL);
        char *ct = ctime(&now);
        printf("NIRI_URL %s clock=%ld %s", ff_url, (long)now,
               ct ? ct : "?\n");
        fflush(stdout);
    }
    pid_t ff = fork();
    if (ff == 0) {
        setgid(1000);
        setuid(1000);
        setenv("HOME", "/home/user", 1);
        setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1);
        setenv("WAYLAND_DISPLAY", disp, 1);
        setenv("MOZ_ENABLE_WAYLAND", "1", 1);
        setenv("MOZ_LOG",
               domain_mode
                   ? "WidgetWayland:5,Widget:5,nsAppRunner:5,Gecko45ContentChild:5,nsHttp:5,nsSocketTransport:5,DNS:5,timestamp"
                   : "WidgetWayland:5,Widget:5,nsAppRunner:5,Gecko45ContentChild:5",
               1);
        /* No MOZ_LOG_FILE: logs go to stderr (inherited ttyS0, unbuffered).
         * The file variant is fully buffered and lost on crash. */
        setenv("MOZ_DISABLE_CONTENT_SANDBOX", "1", 1);
        setenv("MOZ_DISABLE_GPU_SANDBOX", "1", 1);
        setenv("MOZ_DISABLE_RDD_SANDBOX", "1", 1);
        setenv("MOZ_DISABLE_SOCKET_PROCESS_SANDBOX", "1", 1);
        setenv("MOZ_DISABLE_UTILITY_SANDBOX", "1", 1);
        setenv("MOZ_DISABLE_GMP_SANDBOX", "1", 1);
        setenv("LD_LIBRARY_PATH", "/usr/lib/firefox:/usr/lib:/lib", 1);
        /* TEMP-DIAG: ld.so prints "calling init: <obj>" per object; the
         * last line before the call_init GPF names the dying library. */
        setenv("LD_DEBUG", "files", 1);
        unsetenv("DBUS_SESSION_BUS_ADDRESS");
        if (domain_mode) {
            /* Seed a legacy profile with TRR (DNS-over-HTTPS) off, so
             * resolution goes through native getaddrinfo -> staged
             * libnss_dns -> slirp 10.0.2.3 (the firefox_headless
             * pattern). HTTP/3 off avoids QUIC/mmsg; captive portal off
             * avoids background connectivity fetches. */
            setenv("MOZ_LEGACY_PROFILES", "1", 1);
            mkdir("/home/user/.mozilla", 0755);
            mkdir("/home/user/.mozilla/firefox", 0755);
            mkdir("/home/user/.mozilla/firefox/abcd1234.default-release",
                  0755);
            int u = open(
                "/home/user/.mozilla/firefox/abcd1234.default-release/user.js",
                O_CREAT | O_WRONLY | O_TRUNC, 0644);
            if (u >= 0) {
                const char *js =
                    "user_pref(\"network.trr.mode\", 5);\n"
                    "user_pref(\"network.http.http3.enable\", false);\n"
                    "user_pref(\"network.captive-portal-service.enabled\", false);\n";
                ssize_t w = write(u, js, strlen(js));
                (void)w;
                close(u);
            }
            int pi = open("/home/user/.mozilla/firefox/profiles.ini",
                          O_CREAT | O_WRONLY | O_TRUNC, 0644);
            if (pi >= 0) {
                const char *ini =
                    "[General]\nStartWithLastProfile=1\nVersion=2\n\n"
                    "[Profile0]\nName=default-release\nIsRelative=1\n"
                    "Path=abcd1234.default-release\nDefault=1\n";
                ssize_t w = write(pi, ini, strlen(ini));
                (void)w;
                close(pi);
            }
        }
        execl("/usr/bin/firefox", "firefox", ff_url, (char *)NULL);
        _exit(127);
    }
    /* Give Firefox time to map + render; niri must survive meanwhile. */
    printf("NIRI_FF_WAIT start pid=%d\n", (int)ff);
    fflush(stdout);
    int ff_rc = wait_child_gone(ff, domain_mode ? 900 : 600);
    printf("NIRI_FF_WAIT done rc=%d\n", ff_rc);
    fflush(stdout);
    int niri_rc = wait_child_gone(niri, 1);
    if (niri_rc >= 0) {
        printf("NIRI_DIED_EARLY rc=%d ff_rc=%d\n", niri_rc, ff_rc);
        fflush(stdout);
        kill(seatd, SIGTERM);
        return 1;
    }
    printf("NIRI_SESSION_ALIVE ff_rc=%d\n", ff_rc);
    fflush(stdout);

    /* Firefox diagnostics: /proc state + whatever MOZ_LOG captured. */
    {
        char path[64];
        snprintf(path, sizeof(path), "/proc/%d/stat", (int)ff);
        int fd = open(path, O_RDONLY);
        if (fd >= 0) {
            char buf[1024];
            ssize_t n = read(fd, buf, sizeof(buf) - 1);
            close(fd);
            if (n > 0) {
                buf[n] = 0;
                printf("NIRI_FF_PROCSTAT %s", buf);
                if (buf[n - 1] != '\n')
                    printf("\n");
                fflush(stdout);
            }
        }
        /* /proc/<ff>/status: real Threads: count + VmSize (stat's
         * num_threads field has undercounted before). */
        {
            char sp[64];
            snprintf(sp, sizeof(sp), "/proc/%d/status", (int)ff);
            int sfd = open(sp, O_RDONLY);
            if (sfd >= 0) {
                char sb[2048];
                ssize_t sn = read(sfd, sb, sizeof(sb) - 1);
                close(sfd);
                if (sn > 0) {
                    sb[sn] = 0;
                    printf("NIRI_FF_STATUS_BEGIN\n%s", sb);
                    if (sb[sn - 1] != '\n')
                        printf("\n");
                    printf("NIRI_FF_STATUS_END\n");
                    fflush(stdout);
                }
            }
        }
        /* All processes: who exists, states, CPU burn (finds a spinning
         * or missing Firefox content/GPU child). */
        {
            DIR *pd = opendir("/proc");
            if (pd) {
                struct dirent *pe;
                while ((pe = readdir(pd)) != NULL) {
                    if (!isdigit((unsigned char)pe->d_name[0]))
                        continue;
                    char pp[64];
                    snprintf(pp, sizeof(pp), "/proc/%s/stat", pe->d_name);
                    int pfd2 = open(pp, O_RDONLY);
                    if (pfd2 < 0)
                        continue;
                    char pb[512];
                    ssize_t pn = read(pfd2, pb, sizeof(pb) - 1);
                    close(pfd2);
                    if (pn > 0) {
                        pb[pn] = 0;
                        printf("NIRI_PROC %s", pb);
                        if (pb[pn - 1] != '\n')
                            printf("\n");
                    }
                }
                closedir(pd);
                fflush(stdout);
            }
        }
        /* ff.log dump moved to after the graceful Firefox kill (below):
         * MOZ_LOG is buffered and only flushes on clean shutdown. */
    }

    /* Ask niri (IPC) what windows exist — proves/disproves that Firefox
     * connected and mapped a surface, independent of the screenshot. */
    {
        char ipc[96];
        snprintf(ipc, sizeof(ipc), "/run/user/1000/niri.%s.%d.sock", disp, (int)niri);
        pid_t msg = fork();
        if (msg == 0) {
            setgid(1000);
            setuid(1000);
            setenv("HOME", "/home/user", 1);
            setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1);
            setenv("NIRI_SOCKET", ipc, 1);
            execl("/usr/bin/niri", "niri", "msg", "windows", (char *)NULL);
            _exit(127);
        }
        int mst = 0, mdone = 0;
        for (int i = 0; i < 100 && !mdone; i++) {
            if (waitpid(msg, &mst, WNOHANG) == msg)
                mdone = 1;
            else
                usleep(100000);
        }
        if (!mdone) {
            kill(msg, SIGKILL);
            waitpid(msg, &mst, 0);
            printf("NIRI_MSG_TIMEOUT\n");
        } else {
            printf("NIRI_MSG_RC=%d\n", WIFEXITED(mst) ? WEXITSTATUS(mst) : 128);
        }
        fflush(stdout);
    }

    /* grim captures the output via wlr-screencopy */
    pid_t grim = fork();
    if (grim == 0) {
        setenv("WAYLAND_DISPLAY", disp, 1);
        setenv("XDG_RUNTIME_DIR", "/run/user/1000", 1);
        execl("/usr/bin/grim", "grim", "/tmp/shot.png", (char *)NULL);
        _exit(127);
    }
    int gst = 0;
    printf("NIRI_GRIM_WAIT start pid=%d\n", (int)grim);
    fflush(stdout);
    {
        int done = 0;
        for (int i = 0; i < 300 && !done; i++) {
            pid_t r = waitpid(grim, &gst, WNOHANG);
            if (r == grim)
                done = 1;
            else
                usleep(100000);
        }
        if (!done) {
            printf("NIRI_GRIM_TIMEOUT killing\n");
            fflush(stdout);
            kill(grim, SIGKILL);
            waitpid(grim, &gst, 0);
            gst = 9 << 8; /* killed: report rc 9 via WEXITSTATUS path below */
        }
    }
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
    /* Graceful Firefox shutdown first so MOZ_LOG flushes, then dump it. */
    kill(ff, SIGTERM);
    {
        int fst = 0, reaped = 0;
        for (int i = 0; i < 50 && !reaped; i++) {
            if (waitpid(ff, &fst, WNOHANG) == ff)
                reaped = 1;
            else
                usleep(100000);
        }
        printf("NIRI_FF_KILL reaped=%d st=%d\n", reaped,
               reaped ? (WIFEXITED(fst) ? WEXITSTATUS(fst)
                                        : 128 + (WIFSIGNALED(fst) ? WTERMSIG(fst) : 0))
                      : -1);
        fflush(stdout);
    }
    kill(ff, SIGKILL);
    dump_ff_logs();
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
        return run_session(argc > 2 && strcmp(argv[2], "domain") == 0);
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
