#define _GNU_SOURCE
/* fbdev_probe: exercise the /dev/fb0 fbdev ABI.
 *
 * Checks the x86_64 wire sizes of fb_var_screeninfo (160) and
 * fb_fix_screeninfo (80), dumps every FBIOGET_VSCREENINFO /
 * FBIOGET_FSCREENINFO field, then mmaps one scanline and verifies that a
 * written test pixel reads back. Every check prints its own PASS/FAIL so a
 * failure names the broken field; the final marker is FBDEV_OK or
 * FBDEV_FAIL_<check>. */
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <linux/fb.h>

static int fails;
static const char *first_fail;

static void chk(int cond, const char *name) {
    printf("FBDEV_CHECK %s %s\n", name, cond ? "PASS" : "FAIL");
    fflush(stdout);
    if (!cond) {
        fails++;
        if (!first_fail)
            first_fail = name;
    }
}

static void dump_bitfield(const char *name, const struct fb_bitfield *bf) {
    printf("FBDEV var %s offset=%u length=%u msb_right=%u\n",
           name, (unsigned)bf->offset, (unsigned)bf->length,
           (unsigned)bf->msb_right);
}

/* Mask of the bits a channel occupies inside a 32-bit pixel. */
static uint32_t chan_mask(const struct fb_bitfield *bf) {
    uint32_t off = bf->offset;
    uint32_t len = bf->length;
    if (len == 0 || off >= 32)
        return 0;
    if (len > 32 - off)
        len = 32 - off;
    if (len == 32)
        return 0xffffffffu;
    return ((1u << len) - 1) << off;
}

int main(void) {
    struct fb_var_screeninfo var;
    struct fb_fix_screeninfo fix;
    char idbuf[sizeof(fix.id) + 1];
    int fd;

    printf("FBDEV sizeof var=%zu fix=%zu\n",
           sizeof(struct fb_var_screeninfo), sizeof(struct fb_fix_screeninfo));
    chk(sizeof(struct fb_var_screeninfo) == 160, "var_size_160");
    chk(sizeof(struct fb_fix_screeninfo) == 80, "fix_size_80");

    fd = open("/dev/fb0", O_RDWR);
    printf("FBDEV open /dev/fb0 fd=%d errno=%d\n", fd, errno);
    chk(fd >= 0, "open_fb0");
    if (fd < 0) {
        printf("FBDEV_FAIL_%s\n", first_fail);
        return 1;
    }

    memset(&var, 0, sizeof var);
    memset(&fix, 0, sizeof fix);

    errno = 0;
    int rv = ioctl(fd, FBIOGET_VSCREENINFO, &var);
    printf("FBDEV FBIOGET_VSCREENINFO rc=%d errno=%d\n", rv, errno);
    chk(rv == 0, "fbioget_vscreeninfo");

    errno = 0;
    int rf = ioctl(fd, FBIOGET_FSCREENINFO, &fix);
    printf("FBDEV FBIOGET_FSCREENINFO rc=%d errno=%d\n", rf, errno);
    chk(rf == 0, "fbioget_fscreeninfo");

    printf("FBDEV var xres=%u yres=%u xres_virtual=%u yres_virtual=%u bits_per_pixel=%u\n",
           (unsigned)var.xres, (unsigned)var.yres, (unsigned)var.xres_virtual,
           (unsigned)var.yres_virtual, (unsigned)var.bits_per_pixel);
    dump_bitfield("red", &var.red);
    dump_bitfield("green", &var.green);
    dump_bitfield("blue", &var.blue);
    dump_bitfield("transp", &var.transp);

    memcpy(idbuf, fix.id, sizeof(fix.id));
    idbuf[sizeof(fix.id)] = '\0';
    printf("FBDEV fix id=\"%s\" line_length=%u smem_start=0x%llx smem_len=%u visual=%u\n",
           idbuf, (unsigned)fix.line_length, (unsigned long long)fix.smem_start,
           (unsigned)fix.smem_len, (unsigned)fix.visual);

    chk(var.xres > 0 && var.yres > 0, "xres_yres_nonzero");
    chk(var.bits_per_pixel == 32, "bpp32");
    chk(var.red.length != 0 && var.green.length != 0 && var.blue.length != 0,
        "rgb_bitfields");
    chk(var.red.offset != var.green.offset &&
        var.green.offset != var.blue.offset &&
        var.red.offset != var.blue.offset, "rgb_offsets_distinct");
    chk(fix.line_length != 0 &&
        (size_t)fix.line_length >= (size_t)var.xres * (var.bits_per_pixel / 8),
        "line_length_ge_xres");
    chk((size_t)fix.smem_len >= (size_t)fix.line_length * var.yres,
        "smem_len_ge_frame");

    size_t line_len = fix.line_length ? fix.line_length
                                     : (size_t)var.xres * (var.bits_per_pixel / 8);
    if (line_len == 0)
        line_len = 4;
    uint8_t *line = mmap(NULL, line_len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    printf("FBDEV mmap len=%zu -> %p errno=%d\n", line_len, (void *)line, errno);
    chk(line != MAP_FAILED, "mmap_scanline");
    if (line != MAP_FAILED) {
        if (var.bits_per_pixel == 32) {
            unsigned x = var.xres / 2;
            size_t off = (size_t)x * 4;
            uint32_t mask = chan_mask(&var.red) | chan_mask(&var.green) |
                            chan_mask(&var.blue);
            if (off + 4 <= line_len) {
                volatile uint32_t *p = (volatile uint32_t *)(line + off);
                uint32_t val = mask;
                uint32_t before = *p;
                *p = val;
                uint32_t after = *p;
                printf("FBDEV pixel x=%u before=0x%08x wrote=0x%08x read=0x%08x mask=0x%08x\n",
                       x, (unsigned)before, (unsigned)val, (unsigned)after,
                       (unsigned)mask);
                chk((after & mask) == (val & mask), "pixel_readback");
            } else {
                printf("FBDEV pixel x=%u outside scanline len=%zu\n", x, line_len);
                chk(0, "pixel_readback");
            }
        } else {
            printf("FBDEV pixel skipped bpp=%u\n", (unsigned)var.bits_per_pixel);
        }
        munmap(line, line_len);
    }

    close(fd);
    if (fails == 0) {
        printf("FBDEV_OK\n");
        return 0;
    }
    printf("FBDEV_FAIL_%s\n", first_fail);
    return 1;
}
