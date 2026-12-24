// Spec probe: what does the kernel report as /proc/<pid>/exe?
// XPCOM derives its GRE directory from it; a wrong value explains
// "Couldn't load XPCOM" before any libxul dlopen.
#define _GNU_SOURCE
#include <stdio.h>
#include <errno.h>
#include <unistd.h>
#include <signal.h>
#include <sys/wait.h>

int main(void) {
    char buf[512];
    ssize_t n = readlink("/proc/self/exe", buf, sizeof buf - 1);
    if (n < 0) { printf("EXE_SELF_FAIL errno=%d\n", errno); return 1; }
    buf[n] = 0;
    printf("EXE_SELF=%s\n", buf);

    pid_t c = fork();
    if (c == 0) {
        execl("/usr/lib/firefox/firefox-bin", "firefox-bin", "--headless", (char *)0);
        _exit(127);
    }
    usleep(300000);
    char path[64];
    snprintf(path, sizeof path, "/proc/%d/exe", (int)c);
    n = readlink(path, buf, sizeof buf - 1);
    if (n < 0) {
        printf("EXE_CHILD_FAIL errno=%d\n", errno);
        kill(c, 9); waitpid(c, 0, 0);
        return 2;
    }
    buf[n] = 0;
    printf("EXE_CHILD=%s\n", buf);
    kill(c, 9);
    waitpid(c, 0, 0);
    printf("EXEPROBE_OK\n");
    return 0;
}
