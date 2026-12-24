/* msc_hotplug_probe: USB mass-storage hotplug (detach / reattach).
 *
 * Requires the usb-storage test rig (DRAGOS_USB_STORAGE=1 in the tools
 * environment) and the harness's QMP handshake:
 *
 *   probe prints MSC_HOTPLUG_FIRST_READ_OK -> harness device_del
 *   probe prints MSC_HOTPLUG_DETACH_OK     -> harness device_add
 *
 * Phase 1: wait for /dev/sda, read sector 0, verify the USBSTOR! signature
 *          (written by ensure_usb_storage_image in qemu.rs).
 * Phase 2: wait (bounded) until /dev/sda is gone; a fresh open must fail
 *          cleanly and the fd opened in phase 1 must not serve data.
 * Phase 3: wait (bounded) for a working /dev/sd* again, read + verify it.
 *
 * The reattached device is expected at a NEW letter: the registry never
 * compacts (open fds hold the old index), so the tombstoned /dev/sda entry
 * stays and the new device registers as /dev/sdb. The scan accepts any
 * letter so a future slot-reuse design still passes.
 *
 * Output goes to /dev/ttyS0: a TtyDevice write (the default stdout) never
 * reaches the host serial port (AGENTS.md §0a).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define WAIT_MS 10000
#define POLL_MS 100

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

static int fail(const char *stage, int err) {
    printf("MSC_HOTPLUG_FAIL:%s errno=%d\n", stage, err);
    fflush(stdout);
    return 1;
}

/* Read sector 0 and check the image signature. 1 = match, 0 = readable
 * but wrong content, -1 = read failed. */
static int read_sig(int fd, unsigned char *buf) {
    if (pread(fd, buf, 512, 0) != 512)
        return -1;
    return memcmp(buf, "USBSTOR!", 8) == 0 && buf[510] == 0x55 &&
           buf[511] == 0xAA;
}

int main(void) {
    int tty = open("/dev/ttyS0", O_WRONLY);
    if (tty >= 0) {
        dup2(tty, 1);
        dup2(tty, 2);
        if (tty > 2)
            close(tty);
    }

    unsigned char buf[512];

    /* Phase 1: the device is attached at boot, but enumeration may still
     * be in flight, so wait for it instead of assuming open succeeds. */
    int sfd = -1;
    long deadline = now_ms() + WAIT_MS;
    for (;;) {
        sfd = open("/dev/sda", O_RDWR);
        if (sfd >= 0)
            break;
        if (now_ms() >= deadline)
            return fail("open_initial", errno);
        sleep_ms(POLL_MS);
    }
    if (read_sig(sfd, buf) != 1)
        return fail("first_read", errno);
    printf("MSC_HOTPLUG_FIRST_READ_OK\n");
    fflush(stdout);

    /* Phase 2: the harness unplugs on the marker above. */
    int gone = 0;
    deadline = now_ms() + WAIT_MS;
    while (now_ms() < deadline) {
        if (access("/dev/sda", F_OK) != 0) {
            gone = 1;
            break;
        }
        sleep_ms(POLL_MS);
    }
    if (!gone)
        return fail("detach_timeout", 0);

    /* A fresh open must fail cleanly: ENOENT (node unregistered) or
     * ENODEV/ENXIO (device gone), never a hang and never a usable fd. */
    int ofd = open("/dev/sda", O_RDWR);
    if (ofd >= 0) {
        unsigned char tmp[512];
        ssize_t n = pread(ofd, tmp, 512, 0);
        close(ofd);
        if (n > 0)
            return fail("stale_open_read", 0);
        return fail("open_after_detach", 0);
    }
    if (errno != ENOENT && errno != ENODEV && errno != ENXIO)
        return fail("open_after_detach", errno);

    /* The fd from phase 1 is still open on purpose: the tombstone must
     * make its transfers fail, not serve cached/stale data. */
    ssize_t n = pread(sfd, buf, 512, 0);
    if (n > 0)
        return fail("stale_fd_read", 0);
    printf("MSC_HOTPLUG_STALE_FD errno=%d\n", n < 0 ? errno : 0);
    fflush(stdout);

    printf("MSC_HOTPLUG_DETACH_OK\n");
    fflush(stdout);

    /* Phase 3: the harness replugs on the marker above. */
    int nfd = -1;
    char path[16] = "";
    deadline = now_ms() + WAIT_MS;
    for (;;) {
        for (char c = 'a'; c <= 'z'; c++) {
            snprintf(path, sizeof(path), "/dev/sd%c", c);
            int t = open(path, O_RDWR);
            if (t < 0)
                continue;
            if (read_sig(t, buf) == 1) {
                nfd = t;
                break;
            }
            close(t);
        }
        if (nfd >= 0)
            break;
        if (now_ms() >= deadline)
            return fail("reattach_timeout", 0);
        sleep_ms(POLL_MS);
    }
    printf("MSC_HOTPLUG_REATTACH_OK %s\n", path);
    fflush(stdout);

    close(nfd);
    close(sfd);
    printf("MSC_HOTPLUG_DONE\n");
    fflush(stdout);
    return 0;
}
