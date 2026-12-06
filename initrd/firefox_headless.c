/* firefox_headless: drop to uid 1000 and run Firefox headless
 * --dump-dom against https://example.com (proves XPCOM + NSS TLS +
 * network). Output to /dev/ttyS0 (harness reads COM1). */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/wait.h>
#include <sys/stat.h>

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

    pid_t pid = fork();
    if (pid < 0) {
        printf("FFH_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    if (pid == 0) {
        execl("/usr/lib/firefox/firefox-bin", "firefox-bin",
              "--headless", "--dump-dom", "https://example.com",
              (char *)NULL);
        _exit(127);
    }
    int st = 0;
    if (waitpid(pid, &st, 0) < 0) {
        printf("FFH_RC=-1\n");
        fflush(stdout);
        return 1;
    }
    int rc = WIFEXITED(st) ? WEXITSTATUS(st) : 128;
    printf("FFH_RC=%d\n", rc);
    fflush(stdout);
    return rc ? 1 : 0;
}
