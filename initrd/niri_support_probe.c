/* niri_support_probe.c — RED-first coverage for the niri support batch:
 *
 *  1. AF_UNIX ancillary correctness (net.rs recvmsg/sendmsg):
 *     MSG_PEEK must not install fds; small control buffer must truncate
 *     with MSG_CTRUNC and leak nothing; partial reads must not redeliver
 *     fds; fd-only sendmsg must deliver; bad fd in SCM_RIGHTS -> EBADF;
 *     poll() must report POLLHUP on unix peer close.
 *  2. DRM dumb-buffer path (grim screencopy oracle): CREATE_DUMB /
 *     MAP_DUMB + mmap / PRIME_HANDLE_TO_FD / ADDFB2 / DESTROY_DUMB.
 *  3. DRM syncobj timelines: TIMELINE_SIGNAL/QUERY/TRANSFER/WAIT +
 *     DRM_CAP_SYNCOBJ_TIMELINE, binary wait regression.
 *  4. Fault-around: touching one file page residents the whole 64K
 *     neighbourhood (mincore observable).
 *
 * Prints NSP_<PHASE> PASS/FAIL and NSP_DONE failures=N. Exit 0 iff clean.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

static int failures;
static void check(const char *name, int ok) {
    printf("NSP_%s %s\n", name, ok ? "PASS" : "FAIL");
    fflush(stdout);
    if (!ok)
        failures++;
}

/* ---- helpers ---------------------------------------------------------- */
static int count_open_fds(void) {
    int n = 0;
    for (int fd = 0; fd < 256; fd++) {
        errno = 0;
        if (fcntl(fd, F_GETFD) >= 0 || errno != EBADF)
            n++;
    }
    return n;
}

/* Build a cmsghdr for SCM_RIGHTS with `nfds` fds; returns control bytes used. */
static int make_rights(char *ctl, size_t ctlcap, const int *fds, int nfds) {
    struct cmsghdr *c = (struct cmsghdr *)ctl;
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(nfds * sizeof(int));
    memcpy(CMSG_DATA(c), fds, nfds * sizeof(int));
    (void)ctlcap;
    return (int)CMSG_SPACE(nfds * sizeof(int));
}

/* Extract first SCM_RIGHTS fd from control, or -1. */
static int extract_fd(const char *ctl, size_t ctllen) {
    struct msghdr mh;
    memset(&mh, 0, sizeof(mh));
    mh.msg_control = (void *)ctl;
    mh.msg_controllen = ctllen;
    struct cmsghdr *h = CMSG_FIRSTHDR(&mh);
    if (!h)
        return -1;
    if (h->cmsg_level != SOL_SOCKET || h->cmsg_type != SCM_RIGHTS)
        return -1;
    if (h->cmsg_len < CMSG_LEN(sizeof(int)))
        return -1;
    int out;
    memcpy(&out, CMSG_DATA(h), sizeof(int));
    return out;
}

int main(void) {
    /* ================= 1. AF_UNIX ancillary ================= */
    {
        int ok = 1;
        int sv[2];
        ok = ok && socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
        int pipefd[2];
        ok = ok && pipe(pipefd) == 0;
        char ctl[CMSG_SPACE(sizeof(int) * 4)];
        struct iovec iov = { "P", 1 };
        struct msghdr mh;
        memset(&mh, 0, sizeof(mh));
        mh.msg_iov = &iov;
        mh.msg_iovlen = 1;
        mh.msg_control = ctl;
        mh.msg_controllen = sizeof(ctl);
        mh.msg_controllen = make_rights(ctl, sizeof(ctl), &pipefd[0], 1);
        ssize_t nw = ok ? sendmsg(sv[0], &mh, 0) : -1;
        ok = ok && nw == 1;

        int before = count_open_fds();
        char cctl[CMSG_SPACE(sizeof(int) * 4)];
        char buf[8] = { 0 };
        struct msghdr rmh;
        memset(&rmh, 0, sizeof(rmh));
        struct iovec riov = { buf, 1 };
        rmh.msg_iov = &riov;
        rmh.msg_iovlen = 1;
        rmh.msg_control = cctl;
        rmh.msg_controllen = sizeof(cctl);
        ssize_t nr = ok ? recvmsg(sv[1], &rmh, MSG_PEEK | MSG_DONTWAIT) : -1;
        int peek_fds = count_open_fds();
        int peek_ctl = (int)rmh.msg_controllen;
        printf("DBG peek nr=%zd ctl=%d fds_before=%d fds_after_peek=%d\n", nr, peek_ctl,
               before, peek_fds);
        fflush(stdout);
        ok = ok && nr == 1 && buf[0] == 'P' && peek_ctl == 0 && peek_fds == before;

        /* real recv: fd delivered exactly once */
        memset(&rmh, 0, sizeof(rmh));
        rmh.msg_iov = &riov;
        rmh.msg_iovlen = 1;
        rmh.msg_control = cctl;
        rmh.msg_controllen = sizeof(cctl);
        buf[0] = 0;
        nr = ok ? recvmsg(sv[1], &rmh, 0) : -1;
        int gotfd = extract_fd(cctl, rmh.msg_controllen);
        int after = count_open_fds();
        printf("DBG recv nr=%zd gotfd=%d fds_after=%d\n", nr, gotfd, after);
        fflush(stdout);
        ok = ok && nr == 1 && gotfd >= 0 && fcntl(gotfd, F_GETFD) >= 0 && after == before + 1;
        check("ANC_PEEK", ok);
        if (gotfd >= 0)
            close(gotfd);
        close(pipefd[0]); close(pipefd[1]);
        close(sv[0]); close(sv[1]);
    }

    {
        int ok = 1;
        int sv[2];
        ok = ok && socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
        int src[4];
        for (int i = 0; i < 4; i++)
            src[i] = open("/dev/null", O_RDONLY);
        for (int i = 0; i < 4; i++)
            ok = ok && src[i] >= 0;
        char ctl[CMSG_SPACE(sizeof(int) * 4)];
        struct iovec iov = { "X", 1 };
        struct msghdr mh;
        memset(&mh, 0, sizeof(mh));
        mh.msg_iov = &iov; mh.msg_iovlen = 1;
        mh.msg_control = ctl;
        mh.msg_controllen = make_rights(ctl, sizeof(ctl), src, 4);
        ssize_t nw = ok ? sendmsg(sv[0], &mh, 0) : -1;
        ok = ok && nw == 1;

        int before = count_open_fds();
        /* control room for exactly one fd */
        char cctl[CMSG_SPACE(sizeof(int))];
        char buf[4] = { 0 };
        struct iovec riov = { buf, 1 };
        struct msghdr rmh;
        memset(&rmh, 0, sizeof(rmh));
        rmh.msg_iov = &riov; rmh.msg_iovlen = 1;
        rmh.msg_control = cctl; rmh.msg_controllen = sizeof(cctl);
        ssize_t nr = ok ? recvmsg(sv[1], &rmh, 0) : -1;
        int gotfd = extract_fd(cctl, rmh.msg_controllen);
        int after = count_open_fds();
        printf("DBG ctrunc nr=%zd flags=%d gotfd=%d fds_before=%d after=%d\n", nr,
               rmh.msg_flags, gotfd, before, after);
        fflush(stdout);
        /* CMSG_SPACE(1 fd)=24 bytes holds header+2 fds (16+2*4=24), so
         * Linux delivers 2 of 4 and truncates the rest. */
        ok = ok && nr == 1 && (rmh.msg_flags & MSG_CTRUNC) != 0 && gotfd >= 0 &&
             fcntl(gotfd, F_GETFD) >= 0 && after == before + 2;
        check("ANC_CTRUNC", ok);
        if (gotfd >= 0)
            close(gotfd);
        for (int i = 0; i < 4; i++)
            if (src[i] >= 0) close(src[i]);
        close(sv[0]); close(sv[1]);
    }

    {
        int ok = 1;
        int sv[2];
        ok = ok && socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
        int pf[2];
        ok = ok && pipe(pf) == 0;
        char ctl[CMSG_SPACE(sizeof(int))];
        struct iovec iov = { "ABCD", 4 };
        struct msghdr mh;
        memset(&mh, 0, sizeof(mh));
        mh.msg_iov = &iov; mh.msg_iovlen = 1;
        mh.msg_control = ctl;
        mh.msg_controllen = make_rights(ctl, sizeof(ctl), &pf[0], 1);
        ssize_t nw = ok ? sendmsg(sv[0], &mh, 0) : -1;
        ok = ok && nw == 4;

        char cctl[CMSG_SPACE(sizeof(int))];
        char buf[4] = { 0 };
        struct iovec riov = { buf, 2 };
        struct msghdr rmh;
        memset(&rmh, 0, sizeof(rmh));
        rmh.msg_iov = &riov; rmh.msg_iovlen = 1;
        rmh.msg_control = cctl; rmh.msg_controllen = sizeof(cctl);
        ssize_t n1 = ok ? recvmsg(sv[1], &rmh, 0) : -1;
        int fd1 = extract_fd(cctl, rmh.msg_controllen);
        int mid_count = count_open_fds();

        memset(cctl, 0, sizeof(cctl));
        memset(&rmh, 0, sizeof(rmh));
        struct iovec riov2 = { buf + 2, 2 };
        rmh.msg_iov = &riov2; rmh.msg_iovlen = 1;
        rmh.msg_control = cctl; rmh.msg_controllen = sizeof(cctl);
        ssize_t n2 = ok ? recvmsg(sv[1], &rmh, 0) : -1;
        int end_count = count_open_fds();
        printf("DBG partial n1=%zd fd1=%d n2=%zd ctl2=%zu fds_mid=%d fds_end=%d buf=%.4s\n",
               n1, fd1, n2, (size_t)rmh.msg_controllen, mid_count, end_count, buf);
        fflush(stdout);
        /* Linux delivers fds with the first read of the message; the
         * completing read must NOT deliver a second copy. */
        ok = ok && n1 == 2 && fd1 >= 0 && n2 == 2 && memcmp(buf, "ABCD", 4) == 0 &&
             rmh.msg_controllen == 0 && end_count == mid_count;
        check("ANC_PARTIAL", ok);
        if (fd1 >= 0)
            close(fd1);
        close(pf[0]); close(pf[1]);
        close(sv[0]); close(sv[1]);
    }

    {
        int ok = 1;
        int sv[2];
        ok = ok && socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
        int pf[2];
        ok = ok && pipe(pf) == 0;
        char ctl[CMSG_SPACE(sizeof(int))];
        struct iovec iov = { NULL, 0 };
        struct msghdr mh;
        memset(&mh, 0, sizeof(mh));
        mh.msg_iov = &iov; mh.msg_iovlen = 1;
        mh.msg_control = ctl;
        mh.msg_controllen = make_rights(ctl, sizeof(ctl), &pf[0], 1);
        ssize_t nw = ok ? sendmsg(sv[0], &mh, 0) : -1;
        printf("DBG fdonly sendmsg nw=%zd errno=%d\n", nw, errno);
        fflush(stdout);
        ok = ok && nw == 0;

        char cctl[CMSG_SPACE(sizeof(int))];
        char buf[4] = { 0 };
        struct iovec riov = { buf, sizeof(buf) };
        struct msghdr rmh;
        memset(&rmh, 0, sizeof(rmh));
        rmh.msg_iov = &riov; rmh.msg_iovlen = 1;
        rmh.msg_control = cctl; rmh.msg_controllen = sizeof(cctl);
        ssize_t nr = ok ? recvmsg(sv[1], &rmh, MSG_DONTWAIT) : -1;
        int gotfd = extract_fd(cctl, rmh.msg_controllen);
        printf("DBG fdonly recv nr=%zd gotfd=%d errno=%d\n", nr, gotfd, errno);
        fflush(stdout);
        ok = ok && nr == 0 && gotfd >= 0 && fcntl(gotfd, F_GETFD) >= 0;
        check("ANC_FDONLY", ok);
        if (gotfd >= 0)
            close(gotfd);

        /* bad fd in SCM_RIGHTS -> EBADF, nothing sent */
        int badfd = 9999;
        memset(&mh, 0, sizeof(mh));
        struct iovec biov = { "Z", 1 };
        mh.msg_iov = &biov; mh.msg_iovlen = 1;
        mh.msg_control = ctl;
        mh.msg_controllen = make_rights(ctl, sizeof(ctl), &badfd, 1);
        errno = 0;
        ssize_t bw = sendmsg(sv[0], &mh, 0);
        int be = errno;
        printf("DBG badfd sendmsg bw=%zd errno=%d\n", bw, be);
        fflush(stdout);
        check("ANC_BADFD", bw == -1 && be == EBADF);
        close(pf[0]); close(pf[1]);
        close(sv[0]); close(sv[1]);
    }

    {
        int sv[2];
        int ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
        if (ok)
            close(sv[1]);
        struct pollfd pfd = { sv[0], POLLIN, 0 };
        int pr = ok ? poll(&pfd, 1, 1000) : -1;
        printf("DBG pollhup pr=%d revents=%d\n", pr, pfd.revents);
        fflush(stdout);
        check("ANC_POLL_HUP", ok && pr > 0 && (pfd.revents & POLLHUP) != 0);
        close(sv[0]);
    }

    /* ================= 2. DRM dumb + syncobj ================= */
    {
        int dfd = open("/dev/dri/card0", O_RDWR);
        int ok = dfd >= 0;
        printf("DBG drm open card0 fd=%d errno=%d\n", dfd, errno);
        fflush(stdout);

        struct { unsigned long long capability, value; } cap;
        unsigned long long dumbcap = 0xdead;
        int cok = 0;
        if (ok) {
            cap.capability = 1; /* DRM_CAP_DUMB_BUFFER */
            cap.value = 0;
            cok = ioctl(dfd, 0xC010640C /*GET_CAP*/, &cap) == 0;
            dumbcap = cap.value;
        }
        unsigned long long tlcap = 0xdead;
        if (ok) {
            cap.capability = 0x14; /* DRM_CAP_SYNCOBJ_TIMELINE */
            cap.value = 0xbeef;
            if (ioctl(dfd, 0xC010640C, &cap) == 0)
                tlcap = cap.value;
        }
        printf("DBG caps dumb=%d/%llu timeline=%llu\n", cok, dumbcap, tlcap);
        fflush(stdout);
        check("DRM_CAPS", ok && cok && dumbcap == 1 && tlcap == 1);

        /* CREATE_DUMB 640x480x32 */
        struct { unsigned int height, width, bpp, flags, handle, pitch; unsigned long long size; } cd;
        memset(&cd, 0, sizeof(cd));
        cd.height = 480; cd.width = 640; cd.bpp = 32;
        int crc = ok ? ioctl(dfd, 0xC02064B2, &cd) : -1;
        printf("DBG create_dumb rc=%d errno=%d handle=%u pitch=%u size=%llu\n", crc, errno,
               cd.handle, cd.pitch, cd.size);
        fflush(stdout);
        ok = ok && crc == 0 && cd.handle != 0 && cd.pitch == 640 * 4 &&
             cd.size >= 640ULL * 4 * 480 && (cd.size % 4096) == 0;

        /* MAP_DUMB + mmap write/read */
        struct { unsigned int handle; unsigned int pad; unsigned long long offset; } md;
        memset(&md, 0, sizeof(md));
        md.handle = cd.handle;
        int mrc = ok ? ioctl(dfd, 0xC01064B3, &md) : -1;
        void *map = MAP_FAILED;
        if (ok && mrc == 0)
            map = mmap(NULL, cd.size, PROT_READ | PROT_WRITE, MAP_SHARED, dfd, md.offset);
        int mapok = map != MAP_FAILED;
        if (mapok) {
            volatile unsigned char *p = (volatile unsigned char *)map;
            p[0] = 0xAB;
            p[cd.size - 1] = 0xCD;
            mapok = p[0] == 0xAB && p[cd.size - 1] == 0xCD;
        }
        printf("DBG map_dumb rc=%d offset=%llu mmap_ok=%d errno=%d\n", mrc, md.offset, mapok, errno);
        fflush(stdout);
        ok = ok && mrc == 0 && mapok;
        check("DRM_DUMB_CREATE_MAP", ok);
        if (map != MAP_FAILED)
            munmap(map, cd.size);

        /* PRIME_HANDLE_TO_FD */
        struct { unsigned int handle, flags; int fd; } ph;
        memset(&ph, 0, sizeof(ph));
        ph.handle = cd.handle;
        int prc = ok ? ioctl(dfd, 0xC00C642D, &ph) : -1;
        printf("DBG prime rc=%d fd=%d errno=%d\n", prc, ph.fd, errno);
        fflush(stdout);
        check("DRM_PRIME", ok && prc == 0 && ph.fd >= 0 && fcntl(ph.fd, F_GETFD) >= 0);
        if (ph.fd >= 0)
            close(ph.fd);

        /* ADDFB2 with the dumb handle (flags is __u32 in the UAPI — a u64
         * here silently shifts every following field by 4). */
        struct { unsigned int fb_id, width, height, pixel_format, flags;
                 unsigned int handles[4], pitches[4], offsets[4]; unsigned long long modifier[4]; } fb;
        memset(&fb, 0, sizeof(fb));
        fb.width = 640; fb.height = 480; fb.pixel_format = 0x34325258 /* XR24 */;
        fb.handles[0] = cd.handle; fb.pitches[0] = cd.pitch;
        int frc = ok ? ioctl(dfd, 0xC06864B8, &fb) : -1;
        printf("DBG addfb2 rc=%d fb_id=%u errno=%d\n", frc, fb.fb_id, errno);
        fflush(stdout);
        check("DRM_ADDFB2", ok && frc == 0 && fb.fb_id != 0);

        /* DESTROY_DUMB on a fresh buffer (no fb): MAP_DUMB must then fail.
         * (Destroying the ADDFB2'd buffer above defers the free while the
         * fb references it — by design — so use a second buffer here.) */
        struct { unsigned int height, width, bpp, flags, handle, pitch; unsigned long long size; } cd2;
        memset(&cd2, 0, sizeof(cd2));
        cd2.height = 64; cd2.width = 64; cd2.bpp = 32;
        int c2rc = ok ? ioctl(dfd, 0xC02064B2, &cd2) : -1;
        struct { unsigned int handle; } dd;
        dd.handle = cd2.handle;
        int drc = ok ? ioctl(dfd, 0xC00464B4, &dd) : -1;
        memset(&md, 0, sizeof(md));
        md.handle = cd2.handle;
        errno = 0;
        int mrc2 = ioctl(dfd, 0xC01064B3, &md);
        printf("DBG destroy2 create=%d destroy=%d after_map=%d errno=%d\n", c2rc, drc, mrc2, errno);
        fflush(stdout);
        check("DRM_DUMB_DESTROY", ok && c2rc == 0 && drc == 0 && mrc2 == -1);

        /* ---- syncobj timelines ---- */
        struct { unsigned int handle, flags; } sc;
        memset(&sc, 0, sizeof(sc));
        int src_rc = ok ? ioctl(dfd, 0xC00864BF /*SYNCOBJ_CREATE*/, &sc) : -1;
        unsigned int sh = sc.handle;
        unsigned long long pts_in[1] = { 5 };
        struct { unsigned long long handles, points; unsigned int count, flags; } tsa;
        memset(&tsa, 0, sizeof(tsa));
        tsa.handles = (unsigned long long)&sh;
        tsa.points = (unsigned long long)pts_in;
        tsa.count = 1;
        int tsig = ok ? ioctl(dfd, 0xC01864CD /*TIMELINE_SIGNAL*/, &tsa) : -1;
        unsigned long long pts_out[1] = { 0xdead };
        struct { unsigned long long handles, points; unsigned int count, flags; } tq;
        memset(&tq, 0, sizeof(tq));
        tq.handles = (unsigned long long)&sh;
        tq.points = (unsigned long long)pts_out;
        tq.count = 1;
        int qrc = ok ? ioctl(dfd, 0xC01864CB /*QUERY*/, &tq) : -1;
        printf("DBG tl create=%d h=%u signal=%d errno=%d query=%d point=%llu\n", src_rc, sh, tsig,
               errno, qrc, pts_out[0]);
        fflush(stdout);
        int tl_ok = ok && src_rc == 0 && sh != 0 && tsig == 0 && qrc == 0 && pts_out[0] == 5;
        check("TL_SIGNAL_QUERY", tl_ok);

        /* TIMELINE_WAIT point 5 (already signaled) -> 0 */
        struct timespec mts;
        clock_gettime(CLOCK_MONOTONIC, &mts);
        long long now_ns = (long long)mts.tv_sec * 1000000000LL + mts.tv_nsec;
        struct { unsigned long long handles, points; long long timeout; unsigned int count, flags, first, pad; unsigned long long deadline; } tw;
        unsigned long long p5 = 5, p6 = 6;
        memset(&tw, 0, sizeof(tw));
        tw.handles = (unsigned long long)&sh;
        tw.points = (unsigned long long)&p5;
        tw.timeout = now_ns + 1000000000LL;
        tw.count = 1;
        int wrc = ok ? ioctl(dfd, 0xC03064CA /*TIMELINE_WAIT*/, &tw) : -1;
        /* point 6 with 100ms deadline -> ETIME(62) */
        struct timespec mts2;
        clock_gettime(CLOCK_MONOTONIC, &mts2);
        long long now2 = (long long)mts2.tv_sec * 1000000000LL + mts2.tv_nsec;
        memset(&tw, 0, sizeof(tw));
        tw.handles = (unsigned long long)&sh;
        tw.points = (unsigned long long)&p6;
        tw.timeout = now2 + 100000000LL;
        tw.count = 1;
        errno = 0;
        int wrc2 = ok ? ioctl(dfd, 0xC03064CA, &tw) : -1;
        int werr = errno;
        printf("DBG tl wait5=%d wait6_timeout=%d errno=%d\n", wrc, wrc2, werr);
        fflush(stdout);
        check("TL_WAIT", tl_ok && wrc == 0 && wrc2 == -1 && werr == 62 /*ETIME*/);

        /* signal 6, wait succeeds; transfer 6 -> h2 point 3 */
        pts_in[0] = 6;
        memset(&tsa, 0, sizeof(tsa));
        tsa.handles = (unsigned long long)&sh;
        tsa.points = (unsigned long long)pts_in;
        tsa.count = 1;
        int tsig6 = ok ? ioctl(dfd, 0xC01864CD, &tsa) : -1;
        memset(&tw, 0, sizeof(tw));
        tw.handles = (unsigned long long)&sh;
        tw.points = (unsigned long long)&p6;
        tw.timeout = now_ns + 2000000000LL;
        tw.count = 1;
        int wrc3 = ok ? ioctl(dfd, 0xC03064CA, &tw) : -1;

        memset(&sc, 0, sizeof(sc));
        int src2 = ok ? ioctl(dfd, 0xC00864BF, &sc) : -1;
        unsigned int dh = sc.handle;
        struct { unsigned int src_handle, dst_handle; unsigned long long src_point, dst_point; unsigned int flags, pad; } tr;
        memset(&tr, 0, sizeof(tr));
        tr.src_handle = sh; tr.dst_handle = dh; tr.src_point = 6; tr.dst_point = 3;
        int trc = ok ? ioctl(dfd, 0xC02064CC /*TRANSFER*/, &tr) : -1;
        pts_out[0] = 0xdead;
        memset(&tq, 0, sizeof(tq));
        tq.handles = (unsigned long long)&dh;
        tq.points = (unsigned long long)pts_out;
        tq.count = 1;
        int qrc2 = ok ? ioctl(dfd, 0xC01864CB, &tq) : -1;
        printf("DBG tl sig6=%d wait6=%d create2=%d transfer=%d query2=%d point=%llu errno=%d\n",
               tsig6, wrc3, src2, trc, qrc2, pts_out[0], errno);
        fflush(stdout);
        check("TL_TRANSFER", tl_ok && tsig6 == 0 && wrc3 == 0 && src2 == 0 && trc == 0 &&
              qrc2 == 0 && pts_out[0] == 3);

        /* binary regression: create signaled + WAIT */
        memset(&sc, 0, sizeof(sc));
        sc.flags = 1; /* SIGNALED */
        int brc = ok ? ioctl(dfd, 0xC00864BF, &sc) : -1;
        unsigned int bh = sc.handle;
        struct { unsigned long long handles; long long timeout; unsigned int count, flags, first, pad; unsigned long long deadline; } bw;
        memset(&bw, 0, sizeof(bw));
        bw.handles = (unsigned long long)&bh;
        bw.timeout = 0;
        bw.count = 1;
        int bwrc = ok ? ioctl(dfd, 0xC02864C3 /*WAIT*/, &bw) : -1;
        printf("DBG binary create=%d wait=%d errno=%d\n", brc, bwrc, errno);
        fflush(stdout);
        check("TL_BINARY_REGRESSION", brc == 0 && bwrc == 0);

        if (dfd >= 0)
            close(dfd);
    }

    /* ================= 3. fault-around ================= */
    {
        int ok = 1;
        int fd = open("/tmp/fa.bin", O_CREAT | O_RDWR | O_TRUNC, 0644);
        ok = ok && fd >= 0;
        char pagebuf[4096];
        for (int pg = 0; pg < 64 && ok; pg++) {
            memset(pagebuf, pg, sizeof(pagebuf));
            ok = ok && pwrite(fd, pagebuf, sizeof(pagebuf), (off_t)pg * 4096) == 4096;
        }
        void *map = MAP_FAILED;
        if (ok)
            map = mmap(NULL, 64 * 4096, PROT_READ, MAP_SHARED, fd, 0);
        ok = ok && map != MAP_FAILED;
        volatile unsigned char *p = (volatile unsigned char *)map;
        unsigned char v = 0;
        if (ok)
            v = p[8 * 4096]; /* single touch somewhere mid-mapping */
        /* Fault-around fills the 64K block containing the fault page
         * (address-aligned, like Linux). The mapping base is only 4K
         * aligned, so intersect that block with the mapping and expect
         * exactly the intersection to be resident. */
        unsigned long fa = (unsigned long)((char *)map + 8 * 4096);
        unsigned long block = fa & ~0xFFFFUL;
        unsigned long lo = block > (unsigned long)map ? block : (unsigned long)map;
        unsigned long hi = block + 65536;
        unsigned long mend = (unsigned long)((char *)map + 64 * 4096);
        if (hi > mend)
            hi = mend;
        unsigned long npages = (hi - lo) / 4096;
        unsigned char vec[16];
        memset(vec, 0, sizeof(vec));
        int mrc = ok ? mincore((void *)lo, npages * 4096, vec) : -1;
        int resident = 0;
        for (unsigned long i = 0; i < npages && i < 16; i++)
            resident += vec[i] & 1;
        unsigned char vlo = p[lo - (unsigned long)map];
        unsigned char vhi = p[hi - (unsigned long)map - 4096];
        printf("DBG fa touch=%d mincore=%d resident=%d/%lu v=%d vlo=%d vhi=%d map=%p\n",
               v, mrc, resident, npages, v, vlo, vhi, map);
        fflush(stdout);
        ok = ok && v == 8 && mrc == 0 && resident == (int)npages &&
             vlo == (unsigned char)((lo - (unsigned long)map) / 4096) &&
             vhi == (unsigned char)((hi - (unsigned long)map) / 4096 - 1);
        check("FAULT_AROUND", ok);
        if (map != MAP_FAILED)
            munmap(map, 64 * 4096);
        if (fd >= 0)
            close(fd);
    }

    printf("NSP_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
