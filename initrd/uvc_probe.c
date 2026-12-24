/* uvc_probe: end-to-end gate for a real USB Video Class camera.
 *
 * The harness passes the host webcam through to the guest's xHCI controller
 * (QEMU usb-host, gated on DRAGOS_USB_HOST_CAM=1). uvc.rs enumerates it,
 * parses the VC/VS descriptors, and registers a VideoSource labelled
 * "uvc<N>" in the media registry; this probe drives the resulting V4L2
 * character device the way a capture client does.
 *
 * Harness boots ALSO register the synthetic "testcam" source
 * (drivers/media/testcam.rs, gated on BOOT_TEST_MODE), and it advertises
 * capture too. The scan below therefore prefers a node whose QUERYCAP card
 * starts with "uvc": a PASS must mean the real camera, never the
 * deterministic test source.
 *
 * Flow:
 *   /dev/video0..9 -> QUERYCAP (capture-capable; prefer card "uvc*")
 *   -> ENUM_FMT (print every fourcc) -> S_FMT 640x480 YUYV (fallback MJPEG,
 *   then the driver's default entry) -> REQBUFS(2)/QUERYBUF/mmap/QBUF x2
 *   -> STREAMON -> poll(5 s) -> DQBUF (bytesused > 0) -> drain one more
 *   frame if it arrives -> STREAMOFF/munmap/REQBUFS(0).
 *   If REQBUFS or mmap is refused, fall back to one read(2) frame.
 *
 * Output contract (test_runner.rs asserts these):
 *   UVCPROBE_PASS
 *   UVCPROBE_DONE
 * Every failed step also prints UVCPROBE_FAIL step=<name> errno=<n>.
 *
 * Output goes to /dev/ttyS0: a TtyDevice write (the default stdout) never
 * reaches the host serial port (AGENTS.md §0a).
 */
#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define MAX_NODES 10   /* /dev/video0..video9 */
#define MAX_FORMATS 16 /* ENUM_FMT entries we record */

static int failures;

static void fail(const char *step)
{
    printf("UVCPROBE_FAIL step=%s errno=%d (%s)\n", step, errno,
           strerror(errno));
    failures++;
}

/* alarm(30) watchdog: a stuck capture must still end with the DONE marker
 * the harness waits for. write(2) is async-signal-safe, printf is not. */
static void watchdog(int sig)
{
    (void)sig;
    static const char msg[] =
        "UVCPROBE_FAIL step=watchdog errno=0\nUVCPROBE_DONE\n";
    ssize_t r = write(STDOUT_FILENO, msg, sizeof msg - 1);
    (void)r;
    _exit(2);
}

static void print_fourcc(unsigned int f)
{
    printf("%c%c%c%c", f & 0xff, (f >> 8) & 0xff, (f >> 16) & 0xff,
           (f >> 24) & 0xff);
}

/* Open the UVC node: the first /dev/videoN whose QUERYCAP card starts with
 * "uvc" (the registry label is "uvc<N>", drivers/media/mod.rs). A plain
 * "first capture node" rule could pick the synthetic testcam and PASS
 * without a camera, so any non-uvc capture node is only remembered and
 * reported on failure. Returns the fd, or -1 after recording the failure. */
static int open_uvc_node(void)
{
    int first_capture = -1;

    for (int i = 0; i < MAX_NODES; i++) {
        char path[32];
        snprintf(path, sizeof path, "/dev/video%d", i);
        int fd = open(path, O_RDWR);
        if (fd < 0) {
            if (errno != ENOENT)
                printf("UVCPROBE_OPEN path=%s errno=%d (%s)\n", path, errno,
                       strerror(errno));
            continue;
        }
        struct v4l2_capability cap;
        memset(&cap, 0, sizeof cap);
        if (ioctl(fd, VIDIOC_QUERYCAP, &cap) < 0) {
            printf("UVCPROBE_QUERYCAP path=%s errno=%d (%s)\n", path, errno,
                   strerror(errno));
            close(fd);
            continue;
        }
        if (!(cap.capabilities & V4L2_CAP_VIDEO_CAPTURE)) {
            printf("UVCPROBE_SKIP path=%s name=%s caps=0x%x\n", path,
                   (const char *)cap.card, cap.capabilities);
            close(fd);
            continue;
        }
        printf("UVCPROBE_NODE name=%s driver=%s\n", (const char *)cap.card,
               (const char *)cap.driver);
        if (strncmp((const char *)cap.card, "uvc", 3) == 0) {
            if (first_capture >= 0)
                close(first_capture);
            return fd;
        }
        if (first_capture < 0)
            first_capture = fd;
        else
            close(fd);
    }

    if (first_capture >= 0) {
        close(first_capture);
        errno = ENODEV;
        fail("no-uvc-node");
    } else {
        errno = ENODEV;
        fail("no-video-node");
    }
    return -1;
}

static unsigned int formats[MAX_FORMATS];
static int nformats;

static int enum_formats(int fd)
{
    for (unsigned int i = 0; i < (unsigned int)MAX_FORMATS; i++) {
        struct v4l2_fmtdesc desc;
        memset(&desc, 0, sizeof desc);
        desc.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        desc.index = i;
        if (ioctl(fd, VIDIOC_ENUM_FMT, &desc) < 0) {
            if (errno == EINVAL) /* enumeration terminated */
                break;
            fail("VIDIOC_ENUM_FMT");
            return -1;
        }
        formats[nformats++] = desc.pixelformat;
        printf("UVCPROBE_FMT ");
        print_fourcc(desc.pixelformat);
        printf("\n");
    }
    if (nformats == 0) {
        errno = EINVAL;
        fail("ENUM_FMT:empty");
        return -1;
    }
    return 0;
}

static int have_format(unsigned int f)
{
    for (int i = 0; i < nformats; i++)
        if (formats[i] == f)
            return 1;
    return 0;
}

/* Ask for 640x480 YUYV (MJPEG when YUYV is not advertised), then whatever
 * the driver's default entry is if neither mode exists. Prints the
 * negotiated geometry, not the requested one. */
static int negotiate_format(int fd)
{
    static const unsigned int prefer[] = {V4L2_PIX_FMT_YUYV,
                                          V4L2_PIX_FMT_MJPEG};
    struct v4l2_format fmt;
    int done = 0;

    for (size_t t = 0; t < sizeof prefer / sizeof prefer[0] && !done; t++) {
        if (!have_format(prefer[t]))
            continue;
        memset(&fmt, 0, sizeof fmt);
        fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        fmt.fmt.pix.width = 640;
        fmt.fmt.pix.height = 480;
        fmt.fmt.pix.pixelformat = prefer[t];
        fmt.fmt.pix.field = V4L2_FIELD_NONE;
        if (ioctl(fd, VIDIOC_S_FMT, &fmt) == 0) {
            done = 1;
        } else {
            printf("UVCPROBE_SFMT_MISS ");
            print_fourcc(prefer[t]);
            printf(" errno=%d (%s)\n", errno, strerror(errno));
        }
    }
    if (!done) {
        memset(&fmt, 0, sizeof fmt);
        fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        if (ioctl(fd, VIDIOC_G_FMT, &fmt) < 0) {
            fail("VIDIOC_G_FMT");
            return -1;
        }
        printf("UVCPROBE_SFMT_DEFAULT ");
        print_fourcc(fmt.fmt.pix.pixelformat);
        printf(" w=%u h=%u\n", fmt.fmt.pix.width, fmt.fmt.pix.height);
        if (ioctl(fd, VIDIOC_S_FMT, &fmt) < 0) {
            fail("VIDIOC_S_FMT");
            return -1;
        }
    }
    printf("UVCPROBE_SIZE w=%u h=%u bytesperline=%u\n", fmt.fmt.pix.width,
           fmt.fmt.pix.height, fmt.fmt.pix.bytesperline);
    printf("UVCPROBE_SFMT ");
    print_fourcc(fmt.fmt.pix.pixelformat);
    printf(" sizeimage=%u\n", fmt.fmt.pix.sizeimage);
    return 0;
}

/* read(2) capture: one frame into a static buffer sized to uvc.rs's
 * MAX_FRAME_BYTES (2 MiB). Blocking, so the driver's frame timeout and the
 * alarm(30) are the bounds. */
static int read_one_frame(int fd)
{
    static unsigned char buf[2 * 1024 * 1024];

    printf("UVCPROBE_READ_START\n");
    ssize_t n = read(fd, buf, sizeof buf);
    if (n < 0) {
        fail("read");
        return -1;
    }
    if (n == 0) {
        errno = EIO;
        fail("read:eof");
        return -1;
    }
    printf("UVCPROBE_READ bytes=%zd\n", n);
    return 0;
}

static void release_buffers(int fd)
{
    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof req);
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    if (ioctl(fd, VIDIOC_REQBUFS, &req) < 0)
        fail("VIDIOC_REQBUFS(0)");
}

/* REQBUFS(2) -> QUERYBUF + mmap each -> QBUF each -> STREAMON -> poll ->
 * DQBUF -> drain one more frame -> STREAMOFF -> munmap -> REQBUFS(0).
 * REQBUFS/mmap refusal falls back to read(2); everything else is a fail. */
static int capture(int fd)
{
    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof req);
    req.count = 2;
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    if (ioctl(fd, VIDIOC_REQBUFS, &req) < 0) {
        printf("UVCPROBE_MMAP_REFUSED step=VIDIOC_REQBUFS errno=%d (%s)\n",
               errno, strerror(errno));
        return read_one_frame(fd);
    }
    printf("UVCPROBE_REQBUFS count=%u\n", req.count);
    unsigned int nb = req.count < 2 ? req.count : 2;
    if (nb == 0) {
        errno = ENOMEM;
        fail("REQBUFS:count");
        release_buffers(fd);
        return -1;
    }

    void *maps[2] = {MAP_FAILED, MAP_FAILED};
    unsigned int lens[2] = {0, 0};
    unsigned int mapped = 0;
    for (unsigned int i = 0; i < nb; i++) {
        struct v4l2_buffer qb;
        memset(&qb, 0, sizeof qb);
        qb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        qb.memory = V4L2_MEMORY_MMAP;
        qb.index = i;
        if (ioctl(fd, VIDIOC_QUERYBUF, &qb) < 0) {
            fail("VIDIOC_QUERYBUF");
            break;
        }
        printf("UVCPROBE_BUF index=%u length=%u offset=%u\n", i, qb.length,
               qb.m.offset);
        void *m = mmap(NULL, qb.length, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
                       qb.m.offset);
        if (m == MAP_FAILED) {
            printf("UVCPROBE_MMAP_REFUSED step=mmap index=%u errno=%d (%s)\n",
                   i, errno, strerror(errno));
            break;
        }
        maps[i] = m;
        lens[i] = qb.length;
        mapped++;
    }
    if (mapped < nb) {
        for (unsigned int i = 0; i < nb; i++)
            if (maps[i] != MAP_FAILED)
                munmap(maps[i], lens[i]);
        release_buffers(fd);
        return read_one_frame(fd);
    }

    unsigned int queued = 0;
    for (unsigned int i = 0; i < nb; i++) {
        struct v4l2_buffer qb;
        memset(&qb, 0, sizeof qb);
        qb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        qb.memory = V4L2_MEMORY_MMAP;
        qb.index = i;
        if (ioctl(fd, VIDIOC_QBUF, &qb) < 0) {
            fail("VIDIOC_QBUF");
            break;
        }
        queued++;
    }
    int type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if (queued == 0) {
        for (unsigned int i = 0; i < nb; i++)
            munmap(maps[i], lens[i]);
        release_buffers(fd);
        return -1;
    }
    if (ioctl(fd, VIDIOC_STREAMON, &type) < 0) {
        fail("VIDIOC_STREAMON");
        for (unsigned int i = 0; i < nb; i++)
            munmap(maps[i], lens[i]);
        release_buffers(fd);
        return -1;
    }
    printf("UVCPROBE_STREAMON queued=%u\n", queued);

    /* poll() readiness on this node means "a buffer is queued", not "a frame
     * arrived" (videodev::video_poll), so this timeout is only an early-out:
     * the frame wait itself is bounded inside DQBUF by the UVC driver's
     * FRAME_TIMEOUT_TICKS (5 s), and alarm(30) bounds the probe. */
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = POLLIN;
    pfd.revents = 0;
    int pr = poll(&pfd, 1, 5000);
    if (pr == 0) {
        errno = ETIMEDOUT;
        fail("poll");
    } else if (pr < 0) {
        fail("poll");
    } else {
        struct v4l2_buffer dq;
        memset(&dq, 0, sizeof dq);
        dq.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        dq.memory = V4L2_MEMORY_MMAP;
        if (ioctl(fd, VIDIOC_DQBUF, &dq) < 0) {
            fail("VIDIOC_DQBUF");
        } else if (dq.bytesused == 0) {
            errno = EIO;
            fail("DQBUF:bytesused");
        } else {
            printf("UVCPROBE_FRAME bytesused=%u index=%u seq=%u\n",
                   dq.bytesused, dq.index, dq.sequence);
            /* Drain one more frame if it arrives: re-queue the same buffer
             * and wait again. A second timeout is not a failure. */
            struct v4l2_buffer rq;
            memset(&rq, 0, sizeof rq);
            rq.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            rq.memory = V4L2_MEMORY_MMAP;
            rq.index = dq.index;
            pfd.revents = 0;
            if (ioctl(fd, VIDIOC_QBUF, &rq) == 0 && poll(&pfd, 1, 5000) > 0) {
                struct v4l2_buffer dq2;
                memset(&dq2, 0, sizeof dq2);
                dq2.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                dq2.memory = V4L2_MEMORY_MMAP;
                if (ioctl(fd, VIDIOC_DQBUF, &dq2) == 0 && dq2.bytesused > 0)
                    printf("UVCPROBE_FRAME2 bytesused=%u index=%u seq=%u\n",
                           dq2.bytesused, dq2.index, dq2.sequence);
                else
                    printf("UVCPROBE_FRAME2 none\n");
            } else {
                printf("UVCPROBE_FRAME2 none\n");
            }
        }
    }

    if (ioctl(fd, VIDIOC_STREAMOFF, &type) < 0)
        fail("VIDIOC_STREAMOFF");
    for (unsigned int i = 0; i < nb; i++)
        if (munmap(maps[i], lens[i]) < 0)
            fail("munmap");
    release_buffers(fd);
    return 0;
}

int main(void)
{
    int tty = open("/dev/ttyS0", O_WRONLY);
    if (tty >= 0) {
        dup2(tty, STDOUT_FILENO);
        dup2(tty, STDERR_FILENO);
        if (tty > STDERR_FILENO)
            close(tty);
    }
    setvbuf(stdout, NULL, _IONBF, 0);

    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = watchdog;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &sa, NULL);
    alarm(30);

    printf("UVCPROBE_START\n");
    int fd = open_uvc_node();
    if (fd >= 0) {
        if (enum_formats(fd) == 0 && negotiate_format(fd) == 0)
            capture(fd);
        close(fd);
    }

    if (failures == 0)
        printf("UVCPROBE_PASS\n");
    printf("UVCPROBE_DONE\n");
    return failures ? 1 : 0;
}
