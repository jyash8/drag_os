/* leakprobe: does process exit free its anonymous-mapping frames?
 * Child touches 256MiB anon, exits; parent waits. Repeated x4 with
 * 17s sleeps to bracket kernel [buddy-live] idle dumps (16s cadence).
 * Final 1.2GiB malloc succeeds only if exits actually freed frames
 * (2GiB guest; leaked 4x256MiB = 1GiB would starve it). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>
#include <sys/wait.h>

static void churn(int mb) {
    pid_t pid = fork();
    if (pid == 0) {
        size_t len = (size_t)mb << 20;
        char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) _exit(2);
        for (size_t i = 0; i < len; i += 4096) p[i] = 1;
        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    printf("LEAK_CHURN done status=%d\n", st);
    fflush(stdout);
}

int main(void) {
    printf("LEAK_START\n");
    fflush(stdout);
    for (int k = 0; k < 4; k++) {
        churn(256);
        if (k < 3) sleep(17);
    }
    size_t big = (size_t)1200 << 20;
    void *p = malloc(big);
    if (p) {
        ((volatile char *)p)[0] = 1;
        ((volatile char *)p)[big - 4096] = 2;
        printf("LEAK_MALLOC_OK %p\n", p);
    } else {
        printf("LEAK_MALLOC_FAIL\n");
    }
    fflush(stdout);
    printf("LEAK_DONE\n");
    fflush(stdout);
    return 0;
}
