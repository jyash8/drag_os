/* fbcap: capture the guest framebuffer to a binary PPM (P6) file.
 * Usage: fbcap <out.ppm>
 * Reads /dev/fb0 via the fbdev ABI (FBIOGET_VSCREENINFO/FBIOGET_FSCREENINFO),
 * mmaps the visible frame buffer, and converts the 16/24/32-bit pixels to RGB. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: fbcap <out.ppm>\n");
        return 1;
    }
    int fd = open("/dev/fb0", O_RDWR);
    if (fd < 0) {
        fprintf(stderr, "fbcap: open /dev/fb0: %s\n", strerror(errno));
        return 1;
    }
    struct fb_var_screeninfo var;
    struct fb_fix_screeninfo fix;
    memset(&var, 0, sizeof(var));
    memset(&fix, 0, sizeof(fix));
    if (ioctl(fd, FBIOGET_VSCREENINFO, &var) < 0 ||
        ioctl(fd, FBIOGET_FSCREENINFO, &fix) < 0) {
        fprintf(stderr, "fbcap: ioctl: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    unsigned int w = var.xres, h = var.yres;
    if (w == 0 || h == 0 || fix.line_length == 0) {
        fprintf(stderr, "fbcap: invalid geometry %ux%u stride=%u\n",
                w, h, fix.line_length);
        close(fd);
        return 1;
    }
    size_t maplen = (size_t)fix.line_length * (size_t)(var.yoffset + h);
    if (maplen < (size_t)fix.line_length * h)
        maplen = (size_t)fix.line_length * h;
    if (fix.smem_len && maplen > fix.smem_len)
        maplen = fix.smem_len;
    void *map = mmap(NULL, maplen, PROT_READ, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        fprintf(stderr, "fbcap: mmap: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    FILE *out = fopen(argv[1], "wb");
    if (!out) {
        fprintf(stderr, "fbcap: %s: %s\n", argv[1], strerror(errno));
        munmap(map, maplen);
        close(fd);
        return 1;
    }
    fprintf(out, "P6\n%u %u\n255\n", w, h);
    const uint8_t *base = (const uint8_t *)map;
    unsigned int bpp = var.bits_per_pixel;
    for (unsigned int y = 0; y < h; y++) {
        const uint8_t *row = base + (size_t)(var.yoffset + y) * fix.line_length +
                              (size_t)var.xoffset * (bpp / 8);
        for (unsigned int x = 0; x < w; x++) {
            uint8_t r = 0, g = 0, b = 0;
            if (bpp == 32) {
                uint32_t pix;
                memcpy(&pix, row + (size_t)x * 4, 4);
                r = (uint8_t)((pix >> var.red.offset) & ((1u << var.red.length) - 1));
                g = (uint8_t)((pix >> var.green.offset) & ((1u << var.green.length) - 1));
                b = (uint8_t)((pix >> var.blue.offset) & ((1u << var.blue.length) - 1));
            } else if (bpp == 24) {
                r = row[(size_t)x * 3 + 0];
                g = row[(size_t)x * 3 + 1];
                b = row[(size_t)x * 3 + 2];
            } else if (bpp == 16) {
                uint16_t pix;
                memcpy(&pix, row + (size_t)x * 2, 2);
                r = (uint8_t)(((pix >> 11) & 0x1f) << 3);
                g = (uint8_t)(((pix >> 5) & 0x3f) << 2);
                b = (uint8_t)((pix & 0x1f) << 3);
            } else {
                fprintf(stderr, "fbcap: unsupported bpp %u\n", bpp);
                break;
            }
            fputc((int)r, out);
            fputc((int)g, out);
            fputc((int)b, out);
        }
    }
    fclose(out);
    munmap(map, maplen);
    close(fd);
    return 0;
}
