#define _GNU_SOURCE
/* input_ts_probe: report the timestamp fields of evdev events.
 *
 * Opens /dev/input/event0 (falling back to the first eventN under
 * /dev/input), reads with O_NONBLOCK, and polls for up to ~3s. When no event
 * arrives it falls back to EVIOCGID / EVIOCGKEY. The summary marker is
 * INPUT_TS_OK for nonzero monotonic timestamps, INPUT_TS_ZERO when every
 * timestamp is 0/0 (the known DragOS defect), or a named failure. */
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <dirent.h>
#include <poll.h>
#include <time.h>
#include <sys/ioctl.h>
#include <linux/input.h>

#ifndef input_event_sec
#define input_event_sec time.tv_sec
#define input_event_usec time.tv_usec
#endif

#define PROBE_TIMEOUT_MS 3000
#define MAX_EVENTS 64

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int open_event_node(char *path, size_t pathlen) {
    int fd = open("/dev/input/event0", O_RDONLY | O_NONBLOCK);
    if (fd >= 0) {
        snprintf(path, pathlen, "/dev/input/event0");
        return fd;
    }
    DIR *d = opendir("/dev/input");
    if (!d)
        return -1;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        char p[512];
        if (strncmp(de->d_name, "event", 5) != 0)
            continue;
        if (de->d_name[5] < '0' || de->d_name[5] > '9')
            continue;
        snprintf(p, sizeof p, "/dev/input/%s", de->d_name);
        fd = open(p, O_RDONLY | O_NONBLOCK);
        if (fd >= 0) {
            snprintf(path, pathlen, "%s", p);
            closedir(d);
            return fd;
        }
    }
    closedir(d);
    return -1;
}

int main(void) {
    char path[512] = "?";
    int fd = open_event_node(path, sizeof path);
    printf("INPUT_TS_DEV path=%s fd=%d errno=%d\n", path, fd, errno);
    fflush(stdout);
    if (fd < 0) {
        printf("INPUT_TS_NO_DEVICE\n");
        return 1;
    }

    struct input_id id;
    memset(&id, 0, sizeof id);
    errno = 0;
    int ir = ioctl(fd, EVIOCGID, &id);
    printf("INPUT_TS_ID rc=%d errno=%d bustype=%u vendor=%u product=%u version=%u\n",
           ir, errno, (unsigned)id.bustype, (unsigned)id.vendor,
           (unsigned)id.product, (unsigned)id.version);
    fflush(stdout);

    int events = 0, zero = 0, nonzero = 0, nonmono = 0;
    long long prev_sec = 0, prev_usec = 0;
    long long deadline = now_ms() + PROBE_TIMEOUT_MS;

    while (events < MAX_EVENTS && now_ms() < deadline) {
        struct input_event ev;
        ssize_t n = read(fd, &ev, sizeof ev);
        if (n == (ssize_t)sizeof ev) {
            long long sec = (long long)ev.input_event_sec;
            long long usec = (long long)ev.input_event_usec;
            printf("INPUT_EV type=%u code=%u value=%d time_sec=%lld time_usec=%lld\n",
                   (unsigned)ev.type, (unsigned)ev.code, ev.value, sec, usec);
            fflush(stdout);
            events++;
            if (sec == 0 && usec == 0) {
                zero++;
            } else {
                nonzero++;
                if (sec < prev_sec || (sec == prev_sec && usec < prev_usec))
                    nonmono++;
                prev_sec = sec;
                prev_usec = usec;
            }
            continue;
        }
        if (n == 0)
            break;
        if (n < 0 && errno == EAGAIN) {
            if (events > 0)
                break; /* drained the pending batch */
            struct pollfd p = { .fd = fd, .events = POLLIN };
            long long remain = deadline - now_ms();
            if (remain <= 0)
                break;
            int pr = poll(&p, 1, (int)remain);
            if (pr < 0 && errno == EINTR)
                continue;
            if (pr <= 0)
                break;
            continue;
        }
        printf("INPUT_TS_READ_ERR n=%zd errno=%d\n", n, errno);
        break;
    }

    if (events == 0) {
        unsigned char keybits[(KEY_CNT + 7) / 8];
        memset(keybits, 0, sizeof keybits);
        errno = 0;
        int kr = ioctl(fd, EVIOCGKEY(sizeof keybits), keybits);
        int pressed = 0;
        for (size_t i = 0; i < sizeof keybits; i++)
            pressed += __builtin_popcount((unsigned)keybits[i]);
        printf("INPUT_TS_EVIOCGKEY rc=%d errno=%d pressed=%d\n", kr, errno, pressed);
        fflush(stdout);
    }

    const char *verdict;
    if (events == 0)
        verdict = "INPUT_TS_NO_EVENTS";
    else if (nonzero == 0)
        verdict = "INPUT_TS_ZERO";
    else if (zero > 0)
        verdict = "INPUT_TS_MIXED";
    else if (nonmono > 0)
        verdict = "INPUT_TS_NONMONOTONIC";
    else
        verdict = "INPUT_TS_OK";
    printf("INPUT_TS_SUMMARY events=%d zero=%d nonzero=%d nonmono=%d\n",
           events, zero, nonzero, nonmono);
    printf("%s\n", verdict);
    fflush(stdout);
    close(fd);
    return (strcmp(verdict, "INPUT_TS_MIXED") == 0 ||
            strcmp(verdict, "INPUT_TS_NONMONOTONIC") == 0) ? 1 : 0;
}
