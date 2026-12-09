/* fuzz_probe: deterministic panic-hunting fuzz over userspace-reachable
 * surfaces (DRM ioctls on card0/renderD128, fcntl, getsockopt/setsockopt,
 * ioctl on std fds). Success = survive N iterations and print FUZZ_PASS.
 * A kernel panic/wedge instead produces a harness timeout, and the
 * canary oracle in test_runner.rs flags any stack-canary smash.
 * Fixed-seed LCG: identical sequence every run (reproducible). */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <unistd.h>
#if __has_include(<drm/drm.h>)
#include <drm/drm.h>
#define HAVE_DRM_H 1
#endif

static uint64_t rng_state = 0x123456789abcdefULL;
static uint32_t rnd(void) {
    rng_state = rng_state * 6364136223846793005ULL + 1442695040888963407ULL;
    return (uint32_t)(rng_state >> 33);
}

int main(void) {
    int card = open("/dev/dri/card0", O_RDWR);
    int render = open("/dev/dri/renderD128", O_RDWR);
    int filefd = open("/usr/bin/fuzz_probe", O_RDONLY);
    int sv[2] = { -1, -1 };
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);

    int fds[8];
    int nfds = 0;
    if (card >= 0) fds[nfds++] = card;
    if (render >= 0) fds[nfds++] = render;
    if (filefd >= 0) fds[nfds++] = filefd;
    if (sv[0] >= 0) fds[nfds++] = sv[0];
    if (sv[1] >= 0) fds[nfds++] = sv[1];
    fds[nfds++] = 0;
    fds[nfds++] = 1;
    fds[nfds++] = 2;

    static unsigned char buf[512] __attribute__((aligned(16)));
    const int iters = 20000;
    for (int i = 0; i < iters; i++) {
        int fd = fds[rnd() % nfds];
        unsigned char *arg = buf;
        uint32_t r = rnd();
        if ((r & 0xFF) == 0x41)
            arg = NULL;
        else if ((r & 0xFF) == 0x42)
            arg = buf + 1; /* misaligned */
        else if ((r & 0xFF) == 0x43)
            arg = buf + 500; /* near-end small window */
        for (int j = 0; j < 64; j++)
            buf[j] = (unsigned char)rnd();

        switch (rnd() % 4) {
        case 0: { /* random _IOC-shaped DRM-ish ioctl */
            unsigned dir = rnd() & 3;
            unsigned type = (rnd() % 4 == 0) ? (rnd() & 0xFF) : 'd';
            unsigned nr = rnd() % 0x80;
            unsigned size = rnd() % 256;
            unsigned long req = ((unsigned long)dir << 30) |
                                ((unsigned long)type << 8) |
                                ((unsigned long)nr) |
                                ((unsigned long)size << 16);
            (void)ioctl(fd, req, arg);
            break;
        }
        case 1: /* fcntl random cmd */
            (void)fcntl(fd, (int)(rnd() % 48), arg);
            break;
        case 2: { /* getsockopt/setsockopt on socketpair ends (and others) */
            int optlen = (int)(rnd() % 64);
            void *optval = ((rnd() & 0xFF) == 7) ? NULL : buf;
            int optname = (int)(rnd() % 64);
            if (rnd() & 1)
                (void)getsockopt(fd, (int)(rnd() % 8), optname, optval, &optlen);
            else
                (void)setsockopt(fd, (int)(rnd() % 8), optname, optval, optlen);
            break;
        }
        default: /* plain ioctl with small request numbers */
            (void)ioctl(fd, (unsigned long)(rnd() % 0x8000), arg);
            break;
        }
    }

#ifdef HAVE_DRM_H
    if (card >= 0) {
        struct drm_version ver;
        memset(&ver, 0, sizeof(ver));
        int rc = ioctl(card, DRM_IOCTL_VERSION, &ver);
        printf("FUZZ_VERSION rc=%d name=%.*s\n", rc,
               ver.name_len > 0 && ver.name_len < 64 ? (int)ver.name_len : 0,
               ver.name ? ver.name : "");
        fflush(stdout);
    }
#endif
    printf("FUZZ_PASS iterations=%d\n", iters);
    fflush(stdout);
    return 0;
}
