/* input_r4_probe: one-boot R4 probe for the mywima/libinput input path.
 *
 * Rationale (artifacts/input-analysis/REPORT.md R4,
 * artifacts/input-continue/REPORT.md B1): the kernel's nested-epoll
 * readiness probe keys evdev readers by the OpenFile Arc pointer plus the
 * opened minor (epoll.rs Input arm -> input_pending(Arc::as_ptr(&v), minor));
 * a pushed key reaches only the reader registered under that exact
 * (Arc, minor) at open(). Permanent deafness therefore needs the inner
 * evdev member to probe not-ready while a key is queued -- e.g. pushed
 * minor != opened minor, or a stale fd number in the interest set. This
 * probe enumerates every /dev/input/eventN, prints EVIOCGNAME, the minor
 * from stat(st_rdev), the EVIOCGKEY/EVIOCGLED shadows and the non-blocking
 * read() result, then poll()s all fds (200 ms) and prints revents. Compare
 * with the kernel's [input-open]/[input-push]/[nest-probe] lines from the
 * same boot.
 *
 * Output is bounded: at most MAX_NODES nodes, two lines each.
 */
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <dirent.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <linux/input.h>

#define MAX_NODES 12
#define READ_EVENTS 16

struct node {
    char path[300];
    int fd;
    int open_errno;
    unsigned long rdev;
    int rdev_ok;
    char pre[16];        /* poll(timeout=0) revents before the read */
    char read_res[24];
    char key[20];
    char led[20];
    int first_type, first_code, first_val;
    int has_first;
    short revents;
};

static int digits_only(const char *s) {
    if (!*s)
        return 0;
    for (; *s; s++)
        if (*s < '0' || *s > '9')
            return 0;
    return 1;
}

/* Linux new_encode_dev layout, same arithmetic as <sys/sysmacros.h>. */
static unsigned dev_major(unsigned long d) { return (unsigned)((d >> 8) & 0xfff); }
static unsigned dev_minor(unsigned long d) {
    return (unsigned)((d & 0xff) | ((d >> 12) & 0xfff00));
}

static const char *base_name(const char *p) {
    const char *s = strrchr(p, '/');
    return s ? s + 1 : p;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    DIR *d = opendir("/dev/input");
    if (!d) {
        printf("R4PROBE opendir /dev/input failed errno=%d\n", errno);
        printf("R4PROBE done opens=0 ready=0\n");
        return 1;
    }

    struct node nd[MAX_NODES];
    memset(nd, 0, sizeof nd);
    int n = 0, seen = 0;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        if (strncmp(de->d_name, "event", 5) != 0)
            continue;
        if (!digits_only(de->d_name + 5))
            continue;
        seen++;
        if (n >= MAX_NODES)
            continue;
        snprintf(nd[n].path, sizeof nd[n].path, "/dev/input/%s", de->d_name);
        n++;
    }
    closedir(d);

    printf("R4PROBE dir=/dev/input events=%d shown=%d\n", seen, n);

    int opens = 0;
    for (int i = 0; i < n; i++) {
        struct node *p = &nd[i];
        errno = 0;
        p->fd = open(p->path, O_RDONLY | O_NONBLOCK);
        p->open_errno = errno;
        if (p->fd < 0) {
            printf("R4PROBE ev=%s open=err%d\n", base_name(p->path), p->open_errno);
            continue;
        }
        opens++;

        struct stat st;
        if (fstat(p->fd, &st) == 0) {
            p->rdev = (unsigned long)st.st_rdev;
            p->rdev_ok = 1;
        }

        /* Readability snapshot before the read drains anything. */
        {
            struct pollfd pf = {.fd = p->fd, .events = POLLIN};
            errno = 0;
            int pr = poll(&pf, 1, 0);
            if (pr < 0)
                snprintf(p->pre, sizeof p->pre, "err%d", errno);
            else
                snprintf(p->pre, sizeof p->pre, "0x%x", (unsigned)pf.revents);
        }

        char name[64];
        memset(name, 0, sizeof name);
        errno = 0;
        if (ioctl(p->fd, EVIOCGNAME(sizeof name), name) < 0) {
            int e = errno;
            snprintf(name, sizeof name, "err%d", e);
        }

        /* Pressed-key shadow: state persists after the queue is drained. */
        {
            unsigned char keys[(KEY_CNT + 7) / 8];
            memset(keys, 0, sizeof keys);
            errno = 0;
            int kr = ioctl(p->fd, EVIOCGKEY(sizeof keys), keys);
            if (kr < 0) {
                snprintf(p->key, sizeof p->key, "err%d", errno);
            } else {
                int pressed = 0;
                for (size_t b = 0; b < sizeof keys; b++) {
                    unsigned char v = keys[b];
                    while (v) {
                        pressed += v & 1u;
                        v >>= 1;
                    }
                }
                snprintf(p->key, sizeof p->key, "pressed=%d", pressed);
            }
        }

        /* LED shadow. */
        {
            unsigned char leds[(LED_CNT + 7) / 8];
            memset(leds, 0, sizeof leds);
            errno = 0;
            int lr = ioctl(p->fd, EVIOCGLED(sizeof leds), leds);
            if (lr < 0)
                snprintf(p->led, sizeof p->led, "err%d", errno);
            else
                snprintf(p->led, sizeof p->led, "0x%02x", leds[0]);
        }

        /* Non-blocking read: EAGAIN means this open's stream is empty. */
        {
            struct input_event ev[READ_EVENTS];
            errno = 0;
            ssize_t rr = read(p->fd, ev, sizeof ev);
            int re = errno;
            if (rr >= 0) {
                snprintf(p->read_res, sizeof p->read_res, "%zd", rr);
                if (rr >= (ssize_t)sizeof ev[0]) {
                    p->has_first = 1;
                    p->first_type = ev[0].type;
                    p->first_code = ev[0].code;
                    p->first_val = ev[0].value;
                }
            } else if (re == EAGAIN) {
                snprintf(p->read_res, sizeof p->read_res, "EAGAIN");
            } else {
                snprintf(p->read_res, sizeof p->read_res, "err%d", re);
            }
        }

        if (p->rdev_ok)
            printf("R4PROBE ev=%s rdev=%u:%u(0x%lx) name=\"%s\" pre=%s read=%s key=%s led=%s\n",
                   base_name(p->path), dev_major(p->rdev), dev_minor(p->rdev),
                   p->rdev, name, p->pre, p->read_res, p->key, p->led);
        else
            printf("R4PROBE ev=%s rdev=? name=\"%s\" pre=%s read=%s key=%s led=%s\n",
                   base_name(p->path), name, p->pre, p->read_res, p->key, p->led);
        if (p->has_first)
            printf("R4PROBE ev=%s first type=%d code=%d value=%d\n",
                   base_name(p->path), p->first_type, p->first_code, p->first_val);
    }

    /* Poll every opened fd once, 200 ms total. */
    int ready = 0;
    {
        struct pollfd pf[MAX_NODES];
        int map[MAX_NODES];
        int m = 0;
        for (int i = 0; i < n; i++) {
            if (nd[i].fd < 0)
                continue;
            pf[m].fd = nd[i].fd;
            pf[m].events = POLLIN;
            pf[m].revents = 0;
            map[m] = i;
            m++;
        }
        if (m > 0) {
            errno = 0;
            int pr = poll(pf, m, 200);
            int pe = errno;
            if (pr < 0) {
                printf("R4PROBE poll n=%d ret=-1 errno=%d\n", m, pe);
            } else {
                for (int j = 0; j < m; j++) {
                    printf("R4PROBE ev=%s revents=0x%x\n",
                           base_name(nd[map[j]].path), (unsigned)pf[j].revents);
                    if (pf[j].revents)
                        ready++;
                }
            }
        }
    }

    for (int i = 0; i < n; i++)
        if (nd[i].fd >= 0)
            close(nd[i].fd);

    printf("R4PROBE done opens=%d ready=%d\n", opens, ready);
    return 0;
}
