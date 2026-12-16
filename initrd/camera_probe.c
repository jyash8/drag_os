// camera_probe: end-to-end gate for /dev/video0 (V4L2 capture subset).
//
// In harness boots the kernel registers a synthetic "testcam" source
// (drivers/media/testcam.rs, gated on BOOT_TEST_MODE), so this runs in QEMU
// without any camera hardware. Against a real UVC camera the same flow runs,
// but the frame-content checks are only asserted when the QUERYCAP card name
// starts with "testcam" (a real sensor's pixels are not ours to predict).
//
// Flow: open -> QUERYCAP -> ENUM_FMT/G_FMT/S_FMT -> ENOTTY probe ->
// read(2) capture (size + luma gradient + frame counter) -> REQBUFS/QBUF/
// STREAMON/DQBUF/STREAMOFF/REQBUFS(0) -> CAMERA_OK.
//
// Output contract (test_runner.rs asserts these):
//   CAMERA_OK
//   CAMERA_DONE failures=0
// Any failed step prints CAMERA_FAIL step=<name> errno=<n> (<str>).
#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

// Must match drivers/media/testcam.rs.
#define TESTCAM_W 640
#define TESTCAM_H 480
#define TESTCAM_FRAME (TESTCAM_W * TESTCAM_H * 2) // YUYV: 2 bytes per pixel

static int failures;
static int strict; // card is testcam: assert our deterministic frame

static void fail(const char *step)
{
    printf("CAMERA_FAIL step=%s errno=%d (%s)\n", step, errno, strerror(errno));
    failures++;
}

static int xioctl(int fd, unsigned long req, void *arg, const char *step)
{
    int r;
    do {
        r = ioctl(fd, req, arg);
    } while (r < 0 && errno == EINTR);
    if (r < 0) {
        fail(step);
        return -1;
    }
    return 0;
}

// YUYV macropixel [Y0,U,Y1,V]: luma is (x + y) & 0xff for both pixels of the
// pair. The chroma bytes carry the frame counter, checked separately.
static void check_luma(const unsigned char *buf, size_t n, int x, int y,
                       const char *step)
{
    int x0 = x & ~1;
    size_t off = ((size_t)y * TESTCAM_W + (size_t)x0) * 2;
    if (off + 3 > n) {
        printf("CAMERA_FAIL step=%s short=%zu\n", step, n);
        failures++;
        return;
    }
    unsigned want0 = (unsigned)(x0 + y) & 0xff;
    unsigned want1 = (unsigned)(x0 + 1 + y) & 0xff;
    if (buf[off] != want0 || buf[off + 2] != want1) {
        printf("CAMERA_FAIL step=%s at=%d,%d got=%u,%u want=%u,%u\n", step, x0,
               y, buf[off], buf[off + 2], want0, want1);
        failures++;
    }
}

int main(void)
{
    printf("CAMERA_PROBE start\n");

    int fd = open("/dev/video0", O_RDWR);
    if (fd < 0) {
        fail("open");
        printf("CAMERA_DONE failures=%d\n", failures);
        return 1;
    }

    // ── QUERYCAP ──────────────────────────────────────────────────────────
    struct v4l2_capability cap;
    memset(&cap, 0, sizeof cap);
    if (xioctl(fd, VIDIOC_QUERYCAP, &cap, "VIDIOC_QUERYCAP") == 0) {
        printf("CAMERA_CAP driver=%s card=%s bus=%s caps=0x%x devcaps=0x%x\n",
               cap.driver, cap.card, cap.bus_info, cap.capabilities,
               cap.device_caps);
        strict = strncmp((const char *)cap.card, "testcam", 7) == 0;
        if (!(cap.capabilities & V4L2_CAP_VIDEO_CAPTURE))
            fail("QUERYCAP:no-capture");
        if (!(cap.capabilities & V4L2_CAP_READWRITE))
            fail("QUERYCAP:no-readwrite");
        if (!(cap.capabilities & V4L2_CAP_STREAMING))
            fail("QUERYCAP:no-streaming");
    }

    // ── ENUM_FMT (index 0) ────────────────────────────────────────────────
    struct v4l2_fmtdesc desc;
    memset(&desc, 0, sizeof desc);
    desc.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    desc.index = 0;
    if (xioctl(fd, VIDIOC_ENUM_FMT, &desc, "VIDIOC_ENUM_FMT") == 0) {
        printf("CAMERA_ENUM index=0 fourcc=%c%c%c%c desc=%s\n",
               desc.pixelformat & 0xff, (desc.pixelformat >> 8) & 0xff,
               (desc.pixelformat >> 16) & 0xff, (desc.pixelformat >> 24) & 0xff,
               desc.description);
    }

    // ── G_FMT / S_FMT ─────────────────────────────────────────────────────
    struct v4l2_format fmt;
    memset(&fmt, 0, sizeof fmt);
    fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if (xioctl(fd, VIDIOC_G_FMT, &fmt, "VIDIOC_G_FMT") == 0) {
        printf("CAMERA_GFMT %ux%u fourcc=%c%c%c%c bpl=%u sizeimage=%u\n",
               fmt.fmt.pix.width, fmt.fmt.pix.height,
               fmt.fmt.pix.pixelformat & 0xff,
               (fmt.fmt.pix.pixelformat >> 8) & 0xff,
               (fmt.fmt.pix.pixelformat >> 16) & 0xff,
               (fmt.fmt.pix.pixelformat >> 24) & 0xff, fmt.fmt.pix.bytesperline,
               fmt.fmt.pix.sizeimage);
    }
    fmt.fmt.pix.width = 320;
    fmt.fmt.pix.height = 240;
    fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_MJPEG;
    if (xioctl(fd, VIDIOC_S_FMT, &fmt, "VIDIOC_S_FMT") == 0) {
        printf("CAMERA_SFMT %ux%u fourcc=%c%c%c%c sizeimage=%u\n",
               fmt.fmt.pix.width, fmt.fmt.pix.height,
               fmt.fmt.pix.pixelformat & 0xff,
               (fmt.fmt.pix.pixelformat >> 8) & 0xff,
               (fmt.fmt.pix.pixelformat >> 16) & 0xff,
               (fmt.fmt.pix.pixelformat >> 24) & 0xff, fmt.fmt.pix.sizeimage);
        if (strict) {
            if (fmt.fmt.pix.width != TESTCAM_W ||
                fmt.fmt.pix.height != TESTCAM_H)
                fail("S_FMT:testcam-geometry");
            if (fmt.fmt.pix.pixelformat != V4L2_PIX_FMT_YUYV)
                fail("S_FMT:testcam-fourcc");
            if (fmt.fmt.pix.sizeimage < TESTCAM_FRAME)
                fail("S_FMT:testcam-sizeimage");
        }
    }

    // ── Unimplemented-but-valid ioctl must be ENOTTY, never EINVAL/0 ─────
    struct v4l2_control ctl;
    memset(&ctl, 0, sizeof ctl);
    errno = 0;
    if (ioctl(fd, VIDIOC_G_CTRL, &ctl) != -1 || errno != ENOTTY) {
        printf("CAMERA_FAIL step=VIDIOC_G_CTRL:expected-ENOTTY errno=%d\n",
               errno);
        failures++;
    } else {
        printf("CAMERA_ENOTTY ok ioctl=VIDIOC_G_CTRL\n");
    }

    // ── read(2) capture: size, luma gradient, frame counter ─────────────
    static unsigned char buf[2 * 1024 * 1024];
    ssize_t n = read(fd, buf, sizeof buf);
    if (n <= 0) {
        fail("read-frame");
    } else {
        printf("CAMERA_READ bytes=%zd first=%u,%u,%u,%u\n", n, buf[0], buf[1],
               buf[2], buf[3]);
        if (strict) {
            if ((size_t)n != TESTCAM_FRAME) {
                printf("CAMERA_FAIL step=read-size got=%zd want=%d\n", n,
                       TESTCAM_FRAME);
                failures++;
            } else {
                check_luma(buf, (size_t)n, 0, 0, "read-luma-0,0");
                check_luma(buf, (size_t)n, 100, 50, "read-luma-100,50");
                check_luma(buf, (size_t)n, 320, 240, "read-luma-320,240");
                check_luma(buf, (size_t)n, 639, 479, "read-luma-639,479");
            }
            // The U byte of the first macropixel is the frame counter: the
            // next capture must be exactly one frame later.
            unsigned u0 = buf[1];
            ssize_t n2 = read(fd, buf, sizeof buf);
            unsigned du = ((unsigned)buf[1] - u0) & 0xffu;
            if (n2 != n) {
                fail("read-second");
            } else if (du == 1) {
                printf("CAMERA_FRAME_COUNTER ok (%u -> %u)\n", u0, buf[1]);
            } else {
                printf("CAMERA_FAIL step=frame-counter delta=%u\n", du);
                failures++;
            }
        }
    }

    // ── Streaming: REQBUFS/QBUF/STREAMON/DQBUF/STREAMOFF/REQBUFS(0) ──────
    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof req);
    req.count = 2;
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    if (xioctl(fd, VIDIOC_REQBUFS, &req, "VIDIOC_REQBUFS") == 0) {
        printf("CAMERA_REQBUFS count=%u\n", req.count);
        if (req.count < 2)
            fail("REQBUFS:count");
    }

    struct v4l2_buffer qb;
    memset(&qb, 0, sizeof qb);
    qb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    qb.memory = V4L2_MEMORY_MMAP;
    qb.index = 0;
    if (xioctl(fd, VIDIOC_QUERYBUF, &qb, "VIDIOC_QUERYBUF") == 0)
        printf("CAMERA_QUERYBUF len=%u offset=%u flags=0x%x\n", qb.length,
               qb.m.offset, qb.flags);
    for (unsigned i = 0; i < 2; i++) {
        memset(&qb, 0, sizeof qb);
        qb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        qb.memory = V4L2_MEMORY_MMAP;
        qb.index = i;
        xioctl(fd, VIDIOC_QBUF, &qb, "VIDIOC_QBUF");
    }

    int type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if (xioctl(fd, VIDIOC_STREAMON, &type, "VIDIOC_STREAMON") == 0) {
        printf("CAMERA_STREAMON\n");
        struct v4l2_buffer dq;
        memset(&dq, 0, sizeof dq);
        dq.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        dq.memory = V4L2_MEMORY_MMAP;
        if (xioctl(fd, VIDIOC_DQBUF, &dq, "VIDIOC_DQBUF") == 0) {
            printf("CAMERA_DQBUF index=%u bytesused=%u seq=%u flags=0x%x\n",
                   dq.index, dq.bytesused, dq.sequence, dq.flags);
            if (!(dq.flags & V4L2_BUF_FLAG_DONE))
                fail("DQBUF:no-DONE");
            if (strict && dq.bytesused != TESTCAM_FRAME) {
                printf("CAMERA_FAIL step=dqbuf-size got=%u want=%d\n",
                       dq.bytesused, TESTCAM_FRAME);
                failures++;
            }
            xioctl(fd, VIDIOC_QBUF, &dq, "VIDIOC_QBUF(recycle)");
        }
        xioctl(fd, VIDIOC_STREAMOFF, &type, "VIDIOC_STREAMOFF");
    }
    memset(&req, 0, sizeof req);
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    xioctl(fd, VIDIOC_REQBUFS, &req, "VIDIOC_REQBUFS(0)");

    close(fd);
    if (failures == 0)
        printf("CAMERA_OK\n");
    printf("CAMERA_DONE failures=%d\n", failures);
    return failures ? 1 : 0;
}
