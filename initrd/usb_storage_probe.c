/* usb_storage_probe: verify /dev/sda (USB mass storage, CBW/CSW over
 * xHCI bulk) end to end: sector-0 signature read, then a sector-1
 * write + readback with a byte pattern. Output to /dev/ttyS0. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>

static int fail(const char *stage) {
    printf("USBSTOR_FAIL:%s errno=%d\n", stage, errno);
    fflush(stdout);
    return 1;
}

int main(void) {
    int fd = open("/dev/ttyS0", O_WRONLY);
    if (fd >= 0) {
        dup2(fd, 1);
        dup2(fd, 2);
        if (fd > 2)
            close(fd);
    }

    int sfd = open("/dev/sda", O_RDWR);
    if (sfd < 0)
        return fail("open");

    unsigned char buf[512];
    ssize_t n = pread(sfd, buf, 512, 0);
    if (n != 512)
        return fail("pread0");
    if (memcmp(buf, "USBSTOR!", 8) != 0 || buf[510] != 0x55 || buf[511] != 0xAA) {
        printf("USBSTOR_FAIL:sig first8=%.8s b510=%02x b511=%02x\n",
               buf, buf[510], buf[511]);
        fflush(stdout);
        return 1;
    }
    printf("USBSTOR_SIG_OK\n");
    fflush(stdout);

    unsigned char pat[512];
    memset(pat, 0, sizeof(pat));
    memcpy(pat, "DRAGOS-USB-TEST", 15);
    for (int i = 15; i < 512; i++)
        pat[i] = (unsigned char)(i & 0xFF);
    pat[510] = 0xA5;
    pat[511] = 0x5A;
    if (pwrite(sfd, pat, 512, 512) != 512)
        return fail("pwrite1");

    unsigned char back[512];
    memset(back, 0, sizeof(back));
    if (pread(sfd, back, 512, 512) != 512)
        return fail("pread1");
    if (memcmp(pat, back, 512) != 0) {
        printf("USBSTOR_FAIL:pattern first16 got=%.16s want=%.16s\n", back, pat);
        fflush(stdout);
        return 1;
    }
    printf("USBSTOR_RW_OK\n");
    printf("USBSTOR_PASS\n");
    fflush(stdout);
    close(sfd);
    return 0;
}
