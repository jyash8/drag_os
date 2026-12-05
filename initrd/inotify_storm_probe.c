/* inotify_storm_probe: reproduce the Epiphany-startup BTreeMap panic
 * ("range end index 910 out of range for slice of length 11" in
 * BTreeMap<i32,(String,u32)> insert_recursing, i.e. InotifyState.watches)
 * in isolation. Multi-threaded inotify_add_watch/rm_watch churn on one
 * shared fd + heap churn from a fourth thread.
 *
 * Success: INOTIFY_STORM_OK. Kernel panic in guest = harness timeout. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <unistd.h>

static int shared_fd = -1;
static volatile int done_flag;

static void *watch_worker(void *arg)
{
    long id = (long)arg;
    int fd = (id % 2 == 0) ? shared_fd : inotify_init1(0);
    if (fd < 0)
        return NULL;
    char longpath[700];
    memset(longpath, 'x', sizeof(longpath) - 2);
    memcpy(longpath, "/tmp/", 5);
    longpath[sizeof(longpath) - 2] = '\0';
    longpath[sizeof(longpath) - 1] = '\0';

    /* wd values are per-fd; each worker remembers its own adds but two
     * workers share shared_fd and may rm each other's wds (EINVAL ok). */
    int mywds[512];
    int nmy = 0;
    for (int i = 0; i < 300; i++) {
        int wd = inotify_add_watch(fd, "/tmp", IN_ALL_EVENTS);
        if (wd >= 0 && nmy < 512)
            mywds[nmy++] = wd;
        wd = inotify_add_watch(fd, longpath, IN_ALL_EVENTS);
        if (wd >= 0 && nmy < 512)
            mywds[nmy++] = wd;
        if (i % 3 == 2 && nmy > 0) {
            int victim = mywds[--nmy];
            (void)inotify_rm_watch(fd, victim);
        }
    }
    if (fd != shared_fd)
        close(fd);
    return NULL;
}

static void *churn_worker(void *arg)
{
    (void)arg;
    uint32_t rng = 0x1234567u;
    for (int i = 0; i < 20000; i++) {
        rng = rng * 1664525u + 1013904223u;
        size_t n = 16 + (rng >> 8) % 8192;
        char *p = malloc(n);
        if (!p)
            continue;
        memset(p, (int)(rng & 0xff), n);
        if ((i % 7) == 0) {
            char *q = realloc(p, n / 2 + 16);
            if (q)
                p = q;
        }
        free(p);
    }
    return NULL;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    alarm(40);

    shared_fd = inotify_init1(0);
    if (shared_fd < 0) {
        printf("INOTIFY_STORM_FAIL init fd errno=%d\n", errno);
        return 1;
    }
    /* Give workers distinct string allocations via argv-free paths. */
    printf("INOTIFY_STORM_START shared_fd=%d\n", shared_fd);

    pthread_t th[5];
    for (long i = 0; i < 4; i++) {
        if (pthread_create(&th[i], NULL, watch_worker, (void *)i) != 0) {
            printf("INOTIFY_STORM_FAIL pthread_create %ld\n", i);
            return 1;
        }
    }
    if (pthread_create(&th[4], NULL, churn_worker, NULL) != 0) {
        printf("INOTIFY_STORM_FAIL pthread_create churn\n");
        return 1;
    }
    for (int i = 0; i < 5; i++)
        pthread_join(th[i], NULL);

    done_flag = 1;
    close(shared_fd);
    printf("INOTIFY_STORM_OK\n");
    return 0;
}
