/* pipe_raw_probe: raw read(2) semantics on pipes.
 * (1) Child writes "a\nb\n" then stays alive 1.5 s; parent reads twice. r1
 *     must be 4; r2 must PARK (writer alive) and only return 0 after exit.
 * (2) Child writes "xyz" then stays alive; parent reads ONE BYTE four times.
 *     Must print x, y, z, then park->0. An immediate 0 while data is
 *     buffered is a kernel bug (this is exactly bash's read -n path). */
#include <unistd.h>
#include <stdio.h>
#include <time.h>
#include <sys/wait.h>

static long ms_since(struct timespec *t0) {
    struct timespec t1;
    clock_gettime(CLOCK_MONOTONIC, &t1);
    return (t1.tv_sec - t0->tv_sec) * 1000 + (t1.tv_nsec - t0->tv_nsec) / 1000000;
}

int main(void) {
    int fds[2];
    if (pipe(fds) != 0) { printf("RAWPIPE_FAIL pipe\n"); return 1; }
    pid_t pid = fork();
    if (pid == 0) {
        close(fds[0]);
        ssize_t w = write(fds[1], "a\nb\n", 4);
        (void)w;
        usleep(1500000);
        _exit(0);
    }
    close(fds[1]);
    usleep(500000);
    char buf[64];
    ssize_t r1 = read(fds[0], buf, sizeof buf);
    printf("RAWPIPE r1=%zd\n", r1);
    struct timespec t0;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    ssize_t r2 = read(fds[0], buf, sizeof buf);
    printf("RAWPIPE r2=%zd waited_ms=%ld\n", r2, ms_since(&t0));
    waitpid(pid, 0, 0);

    int p2[2];
    pipe(p2);
    pid_t pid2 = fork();
    if (pid2 == 0) {
        close(p2[0]);
        ssize_t w = write(p2[1], "xyz", 3);
        (void)w;
        usleep(1500000);
        _exit(0);
    }
    close(p2[1]);
    usleep(500000);
    for (int i = 0; i < 4; i++) {
        char c = 0;
        clock_gettime(CLOCK_MONOTONIC, &t0);
        ssize_t n = read(p2[0], &c, 1);
        printf("RAWPIPE byte%d n=%zd c=%c waited_ms=%ld\n", i, n, n > 0 ? c : '-', ms_since(&t0));
    }
    waitpid(pid2, 0, 0);
    printf("RAWPIPE_DONE\n");
    return 0;
}
