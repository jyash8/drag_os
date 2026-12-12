/* firefox_headless: drop to uid 1000 and run Firefox headless
 * --screenshot against https://example.com (proves XPCOM + NSS TLS +
 * network + a completed load/render: FF exits only after capturing).
 * --dump-dom is NOT a current Firefox flag (removed upstream; the
 * staged FF159 binary/libxul/omni.ja contain no such string — it is
 * silently ignored, so FF never self-terminates). Output to
 * /dev/ttyS0 (harness reads COM1). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/wait.h>
#include <sys/stat.h>
#include <signal.h>
#include <netdb.h>
#include <sys/socket.h>
#include <arpa/inet.h>
#include <poll.h>
#include <errno.h>
#include <dirent.h>
#include <string.h>

/* Compact /proc snapshot: per process, per thread: state + utime (ticks).
 * Distinguishes spinning (R, utime growing) from parked (S, flat) threads
 * at the stall point. */
static void dump_one_stat(const char *path, const char *tag, int id) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return;
    char buf[1024];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return;
    buf[n] = 0;
    char *rp = strrchr(buf, ')');
    if (!rp) return;
    char state = '?';
    long long utime = -1, stime = -1;
    /* fields after ')': state ppid pgrp session tty tpgid flags minflt
     * cflt majflt cmajflt utime stime ... (utime=index 11, stime=12) */
    char *p = rp + 1;
    for (int i = 0; i <= 12; i++) {
        while (*p == ' ') p++;
        if (i == 0) {
            state = *p;
            while (*p && *p != ' ') p++;
            continue;
        }
        char *end = p;
        long long v = strtoll(p, &end, 10);
        if (i == 11) utime = v;
        if (i == 12) stime = v;
        if (end == p) break;
        p = end;
    }
    printf("FFH_PS %s%d state=%c utime=%lld stime=%lld\n", tag, id, state, utime, stime);
    fflush(stdout);
}

static void dump_procs(void) {
    char path[128];
    for (int pid = 1; pid <= 40; pid++) {
        snprintf(path, sizeof(path), "/proc/%d/stat", pid);
        int fd = open(path, O_RDONLY);
        if (fd < 0) continue;
        close(fd);
        dump_one_stat(path, "pid=", pid);
        /* threads */
        char tdir[128];
        snprintf(tdir, sizeof(tdir), "/proc/%d/task", pid);
        char names[64][16];
        int nn = 0;
        DIR *d = opendir(tdir);
        if (!d) continue;
        struct dirent *de;
        while ((de = readdir(d)) != NULL && nn < 64) {
            if (de->d_name[0] < '0' || de->d_name[0] > '9') continue;
            snprintf(names[nn], sizeof(names[nn]), "%s", de->d_name);
            nn++;
        }
        closedir(d);
        for (int i = 0; i < nn; i++) {
            snprintf(path, sizeof(path), "/proc/%d/task/%s/stat", pid, names[i]);
            dump_one_stat(path, "  tid=", atoi(names[i]));
        }
    }
    fflush(stdout);
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }
    mkdir("/tmp/ffhome", 0755);
    chown("/tmp/ffhome", 1000, 1000);
    if (setgid(1000) != 0 || setuid(1000) != 0) {
        printf("FFH_SETUID_FAIL\n");
        fflush(stdout);
        return 1;
    }
    setenv("HOME", "/tmp/ffhome", 1);
    setenv("MOZ_ENABLE_WAYLAND", "0", 1);
    setenv("LD_LIBRARY_PATH", "/usr/lib/firefox:/usr/lib:/lib", 1);
    setenv("LIBGL_ALWAYS_SOFTWARE", "1", 1);
    setenv("MOZ_WEBRENDER_SOFTWARE", "1", 1);
    /* MOZ_LOG to stderr (fd2 = /dev/ttyS0, unbuffered): the FILE variant
     * is fully buffered and lost when the harness kills QEMU. */
    setenv("MOZ_LOG", "nsHttp:5,nsSocketTransport:5,DNS:5,GeckoIPC:5,IPC:5,timestamp", 1);
    /* Sandboxes off (same set as niri_probe): seccomp USER_NOTIF broker
     * stalls under the emulator; we are proving load+render, not the
     * sandbox. */
    setenv("MOZ_DISABLE_CONTENT_SANDBOX", "1", 1);
    setenv("MOZ_DISABLE_GPU_SANDBOX", "1", 1);
    setenv("MOZ_DISABLE_RDD_SANDBOX", "1", 1);
    setenv("MOZ_DISABLE_SOCKET_PROCESS_SANDBOX", "1", 1);
    setenv("MOZ_DISABLE_UTILITY_SANDBOX", "1", 1);
    setenv("MOZ_DISABLE_GMP_SANDBOX", "1", 1);
    setenv("RUST_BACKTRACE", "1", 1);
    /* Pre-seed a legacy profile with TRR (DNS-over-HTTPS) off: native
     * getaddrinfo via staged libnss_dns is the reliable path here. */
    setenv("MOZ_LEGACY_PROFILES", "1", 1);
    {
        mkdir("/tmp/ffhome/.mozilla", 0755);
        mkdir("/tmp/ffhome/.mozilla/firefox", 0755);
        mkdir("/tmp/ffhome/.mozilla/firefox/abcd1234.default-release", 0755);
        int u = open("/tmp/ffhome/.mozilla/firefox/abcd1234.default-release/user.js",
                     O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (u >= 0) {
            const char *js =
                "user_pref(\"network.trr.mode\", 5);\n"
                /* Telemetry/Normandy off: their retry loops starve the
                 * document load's socket thread under emulation
                 * (RecoverFromError cycles on every telemetry host). */
                "user_pref(\"toolkit.telemetry.enabled\", false);\n"
                "user_pref(\"toolkit.telemetry.unified\", false);\n"
                "user_pref(\"datareporting.healthreport.uploadEnabled\", false);\n"
                "user_pref(\"datareporting.policy.dataSubmissionEnabled\", false);\n"
                "user_pref(\"app.normandy.enabled\", false);\n"
                "user_pref(\"experiments.enabled\", false);\n"
                "user_pref(\"browser.newtabpage.activity-stream.feeds.telemetry\", false);\n"
                "user_pref(\"toolkit.telemetry.archive.enabled\", false);\n";
            ssize_t w = write(u, js, strlen(js));
            (void)w;
            close(u);
        }
        int pi = open("/tmp/ffhome/.mozilla/firefox/profiles.ini",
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

    /* resolv.conf visibility + raw UDP DNS to slirp (10.0.2.3) and
     * 8.8.8.8: isolates glibc-resolv vs kernel-UDP failure. */
    {
        int rf = open("/etc/resolv.conf", O_RDONLY);
        if (rf < 0) {
            printf("FFH_RESOLV_FAIL errno=%d\n", errno);
        } else {
            char rb[128] = {0};
            ssize_t rn = read(rf, rb, sizeof(rb) - 1);
            close(rf);
            rb[rn > 0 ? rn : 0] = 0;
            printf("FFH_RESOLV_OK n=%zd first=%.40s\n", rn, rb);
        }
        fflush(stdout);
        /* Minimal DNS A query for example.com, id=0x1234. */
        static const unsigned char q[29] = {
            0x12,0x34, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1};
        const char *servers[2] = {"10.0.2.3", "8.8.8.8"};
        for (int si = 0; si < 2; si++) {
            int s = socket(AF_INET, SOCK_DGRAM, 0);
            if (s < 0) { printf("FFH_UDP_FAIL socket errno=%d\n", errno); fflush(stdout); continue; }
            struct timeval tv = {.tv_sec = 5, .tv_usec = 0};
            setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
            setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
            struct sockaddr_in sa = {0};
            sa.sin_family = AF_INET; sa.sin_port = htons(53);
            inet_pton(AF_INET, servers[si], &sa.sin_addr);
            ssize_t sn = sendto(s, q, sizeof(q), 0, (struct sockaddr *)&sa, sizeof(sa));
            if (sn < 0) {
                printf("FFH_UDP_%s_SEND_FAIL errno=%d\n", servers[si], errno);
            } else {
                unsigned char resp[512];
                ssize_t rn = recv(s, resp, sizeof(resp), 0);
                if (rn < 0) printf("FFH_UDP_%s_RECV_FAIL errno=%d\n", servers[si], errno);
                else printf("FFH_UDP_%s_OK len=%zd id=%02x%02x an=%d\n", servers[si], rn,
                             rn > 1 ? resp[0] : 0, rn > 1 ? resp[1] : 0,
                             rn > 7 ? ((resp[6] << 8) | resp[7]) : -1);
            }
            fflush(stdout);
            close(s);
        }
    }

    /* Pre-flight: guest DNS + TCP reachability (isolates Firefox's
     * silent DOM failure from kernel networking). */
    {
        struct addrinfo hints = {0}, *res = NULL;
        hints.ai_family = AF_UNSPEC;
        hints.ai_socktype = SOCK_STREAM;
        int gai = getaddrinfo("example.com", "443", &hints, &res);
        if (gai != 0 || !res) {
            printf("FFH_DNS_FAIL gai=%d %s\n", gai, gai_strerror(gai));
        } else {
            char ip[64] = "?";
            if (res->ai_family == AF_INET)
                inet_ntop(AF_INET, &((struct sockaddr_in *)res->ai_addr)->sin_addr, ip, sizeof(ip));
            else if (res->ai_family == AF_INET6)
                inet_ntop(AF_INET6, &((struct sockaddr_in6 *)res->ai_addr)->sin6_addr, ip, sizeof(ip));
            printf("FFH_DNS_OK ip=%s fam=%d\n", ip, res->ai_family);
            int s = socket(res->ai_family, SOCK_STREAM, 0);
            if (s < 0) {
                printf("FFH_CONN_FAIL socket errno=%d\n", errno);
            } else {
                int fl = fcntl(s, F_GETFL);
                fcntl(s, F_SETFL, fl | O_NONBLOCK);
                int cr = connect(s, res->ai_addr, res->ai_addrlen);
                int conn_ok = 0;
                if (cr == 0) conn_ok = 1;
                else if (errno == EINPROGRESS) {
                    struct pollfd pfd = {.fd = s, .events = POLLOUT};
                    if (poll(&pfd, 1, 10000) > 0) {
                        int e = 0; socklen_t el = sizeof(e);
                        if (getsockopt(s, SOL_SOCKET, SO_ERROR, &e, &el) == 0 && e == 0)
                            conn_ok = 1;
                        else
                            printf("FFH_CONN_FAIL so_error=%d\n", e);
                    } else {
                        printf("FFH_CONN_FAIL poll_timeout errno=%d\n", errno);
                    }
                } else {
                    printf("FFH_CONN_FAIL connect errno=%d\n", errno);
                }
                if (conn_ok) printf("FFH_CONN_OK\n");
                close(s);
            }
        }
        fflush(stdout);
        if (res) freeaddrinfo(res);
    }

    pid_t pid = fork();
    if (pid < 0) {
        printf("FFH_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    if (pid == 0) {
        execl("/usr/lib/firefox/firefox-bin", "firefox-bin",
              "--headless", "--screenshot=/tmp/ffshot.png",
              "--window-size=1280,800", "https://example.com",
              (char *)NULL);
        _exit(127);
    }
    int st = 0;
    /* Bounded wait: a hung Firefox (e.g. DNS/TRR stall) must not eat
     * the whole harness budget silently. */
    int done = 0;
    for (int i = 0; i < 1500; i++) {
        pid_t r = waitpid(pid, &st, WNOHANG);
        if (r == pid) { done = 1; break; }
        if (r < 0) break;
        if (i >= 100 && i % 50 == 0) {
            printf("FFH_WAIT i=%d (~%ds)\n", i, i / 10);
            fflush(stdout);
            dump_procs();
        }
        usleep(100000);
    }
    if (!done) {
        printf("FFH_TIMEOUT killing pid=%d\n", (int)pid);
        fflush(stdout);
        kill(pid, SIGKILL);
        waitpid(pid, &st, 0);
        /* Dump moz log tail so the stall point is visible. */
        int lf = open("/tmp/ff.log", O_RDONLY);
        if (lf >= 0) {
            struct stat lst;
            if (fstat(lf, &lst) == 0 && lst.st_size > 0) {
                off_t off = lst.st_size > 4000 ? lst.st_size - 4000 : 0;
                lseek(lf, off, SEEK_SET);
                char tail[4001];
                ssize_t rn = read(lf, tail, 4000);
                if (rn > 0) {
                    tail[rn] = 0;
                    printf("FFH_LOG_BEGIN\n%s\nFFH_LOG_END\n", tail);
                }
            }
            close(lf);
        }
        fflush(stdout);
        printf("FFH_RC=124\n");
        fflush(stdout);
        return 1;
    }
    if (waitpid(pid, &st, 0) < 0 && !WIFEXITED(st) && !WIFSIGNALED(st)) {
        printf("FFH_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    {
        struct stat lst0;
        int lsr = stat("/tmp/ff.log", &lst0);
        printf("FFH_LOGSTAT rc=%d size=%lld errno=%d\n", lsr,
               lsr == 0 ? (long long)lst0.st_size : -1LL, errno);
        fflush(stdout);
        int lf = open("/tmp/ff.log", O_RDONLY);
        if (lf >= 0) {
            struct stat lst;
            if (fstat(lf, &lst) == 0 && lst.st_size > 0) {
                off_t off = lst.st_size > 4000 ? lst.st_size - 4000 : 0;
                lseek(lf, off, SEEK_SET);
                char tail[4001];
                ssize_t rn = read(lf, tail, 4000);
                if (rn > 0) {
                    tail[rn] = 0;
                    printf("FFH_LOG_BEGIN\n%s\nFFH_LOG_END\n", tail);
                }
            }
            close(lf);
        }
        fflush(stdout);
    }
    /* Screenshot is the success oracle (replaces the removed
     * --dump-dom): FF only exits after load+render+capture, so a
     * valid PNG of nontrivial size proves the full path. */
    {
        int shot_ok = 0;
        int sf = open("/tmp/ffshot.png", O_RDONLY);
        if (sf >= 0) {
            unsigned char magic[8] = {0};
            ssize_t rn = read(sf, magic, 8);
            struct stat sst;
            int sz_ok = fstat(sf, &sst) == 0 && sst.st_size > 1000;
            static const unsigned char PNG[8] =
                {0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A};
            shot_ok = rn == 8 && memcmp(magic, PNG, 8) == 0 && sz_ok;
            if (shot_ok)
                printf("FFH_SCREENSHOT_OK size=%lld\n", (long long)sst.st_size);
            close(sf);
        }
        if (!shot_ok) {
            printf("FFH_RC=125\n");
            fflush(stdout);
            return 1;
        }
        fflush(stdout);
    }
    int rc = WIFEXITED(st) ? WEXITSTATUS(st) : 128;
    printf("FFH_RC=%d\n", rc);
    fflush(stdout);
    return rc ? 1 : 0;
}
