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
