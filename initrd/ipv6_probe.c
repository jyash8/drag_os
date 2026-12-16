/*
 * ipv6_probe -- native IPv6 coverage for the DragOS smoltcp stack.
 *
 * Checks (each contributes one to ok=):
 *   1. UDP DNS A query over IPv6 to the QEMU slirp resolver
 *      ([fec0::3]:53, falling back to the host address fec0::2).
 *   2. TCP self-test over IPv6: listener on [fec0::15]:18099 and a
 *      client connecting to it exchange PING/PONG.
 *   3. getaddrinfo("example.com", "443", AF_UNSPEC) == 0.
 *   4. getsockname round-trip on a UDP socket bound to [fec0::15]:18098
 *      (family, port, addrlen == 28 and address).
 *
 * Markers (grep-able from the serial log):
 *   IPV6_PROBE_START
 *   IPV6_UDP_DNS_OK | IPV6_UDP_DNS_FAIL errno=<n>
 *   IPV6_TCP_OK | IPV6_TCP_FAIL step=<name> errno=<n>
 *   IPV6_GAI gai=<n>
 *   IPV6_NAME_OK | IPV6_NAME_FAIL
 *   IPV6_PROBE_DONE ok=<0..4>
 *
 * Host build: gcc -O2 -Wall -Wextra initrd/ipv6_probe.c -- runs, but the
 * DNS/TCP checks fail without a DragOS host stack, so expect ok<4.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
#include <time.h>
#include <sys/ioctl.h>

#define V6_GUEST "fec0::15"
#define V6_HOST "fec0::2"
#define V6_DNS "fec0::3"
#define TCP_PORT 18099
#define NAME_PORT 18098

/* Wait for `events` on fd: 0 when ready, negative errno otherwise. */
static int wait_fd(int fd, short events, int timeout_ms) {
    struct pollfd p = {.fd = fd, .events = events};
    int pr = poll(&p, 1, timeout_ms);
    if (pr == 0)
        return -ETIMEDOUT;
    if (pr < 0)
        return -errno;
    if (p.revents & POLLNVAL)
        return -EBADF;
    if (p.revents & POLLERR)
        return -ECONNREFUSED;
    if (p.revents & events)
        return 0;
    return -EAGAIN;
}

/* Read exactly n bytes from a nonblocking fd with a deadline. */
static int read_full(int fd, void *buf, size_t n, int timeout_ms) {
    size_t got = 0;
    char *p = buf;
    while (got < n) {
        int rc = wait_fd(fd, POLLIN, timeout_ms);
        if (rc != 0)
            return rc;
        ssize_t r = read(fd, p + got, n - got);
        if (r < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK)
                continue;
            return -errno;
        }
        if (r == 0)
            return -ECONNRESET;
        got += (size_t)r;
    }
    return 0;
}

/* Write exactly n bytes to a nonblocking fd with a deadline. */
static int write_full(int fd, const void *buf, size_t n, int timeout_ms) {
    size_t done = 0;
    const char *p = buf;
    while (done < n) {
        int rc = wait_fd(fd, POLLOUT, timeout_ms);
        if (rc != 0)
            return rc;
        ssize_t w = write(fd, p + done, n - done);
        if (w < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK)
                continue;
            return -errno;
        }
        done += (size_t)w;
    }
    return 0;
}

/* One DNS A query for example.com to [server]:53 over connected IPv6 UDP. */
static int dns_v6_once(const char *server, int timeout_ms) {
    static const unsigned char q[] = {
        0xab, 0xcd, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        7, 'e', 'x', 'a', 'm', 'p', 'l', 'e', 3, 'c', 'o', 'm', 0, 0, 1, 0, 1};
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    printf("IPV6_DNS6 step=socket fd=%d errno=%d\n", fd, errno);
    fflush(stdout);
    if (fd < 0)
        return -errno;
    struct sockaddr_in6 sa = {0};
    sa.sin6_family = AF_INET6;
    sa.sin6_port = htons(53);
    int rc = -EINVAL;
    if (inet_pton(AF_INET6, server, &sa.sin6_addr) == 1) {
        int cr = connect(fd, (struct sockaddr *)&sa, sizeof(sa));
        printf("IPV6_DNS6 step=connect rc=%d errno=%d\n", cr, errno);
        fflush(stdout);
        if (cr != 0) {
            rc = -errno;
        } else {
            ssize_t sn = send(fd, q, sizeof(q), 0);
            printf("IPV6_DNS6 step=send rc=%zd errno=%d\n", sn, errno);
            fflush(stdout);
            if (sn < 0) {
                rc = -errno;
            } else {
            rc = wait_fd(fd, POLLIN, timeout_ms);
            printf("IPV6_DNS6 step=poll rc=%d errno=%d\n", rc, errno);
            fflush(stdout);
            if (rc == 0) {
                unsigned char resp[512];
                ssize_t rn = recv(fd, resp, sizeof(resp), 0);
                if (rn < 0)
                    rc = -errno;
                else if (rn >= 12 && resp[0] == 0xab && resp[1] == 0xcd)
                    rc = 0;
                else
                    rc = -EIO;
            }
            }
        }
    }
    close(fd);
    return rc;
}

/* TCP over IPv6 self-test: listen on [fec0::15]:TCP_PORT, connect a second
 * socket to it, accept, exchange PING/PONG. `*step` names the failing step. */
static int tcp_v6_selftest(const char **step) {
    *step = "socket";
    int lfd = socket(AF_INET6, SOCK_STREAM | SOCK_NONBLOCK, 0);
    if (lfd < 0)
        return -errno;
    struct sockaddr_in6 sa = {0};
    sa.sin6_family = AF_INET6;
    sa.sin6_port = htons(TCP_PORT);
    inet_pton(AF_INET6, V6_GUEST, &sa.sin6_addr);
    *step = "bind";
    if (bind(lfd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        int e = -errno;
        close(lfd);
        return e;
    }
    *step = "listen";
    if (listen(lfd, 4) != 0) {
        int e = -errno;
        close(lfd);
        return e;
    }
    *step = "client-socket";
    int cfd = socket(AF_INET6, SOCK_STREAM | SOCK_NONBLOCK, 0);
    if (cfd < 0) {
        int e = -errno;
        close(lfd);
        return e;
    }
    *step = "connect";
    if (connect(cfd, (struct sockaddr *)&sa, sizeof(sa)) != 0 && errno != EINPROGRESS) {
        int e = -errno;
        close(cfd);
        close(lfd);
        return e;
    }
    int rc = wait_fd(cfd, POLLOUT, 3000);
    if (rc == 0) {
        *step = "accept";
        int sfd = accept4(lfd, NULL, NULL, SOCK_NONBLOCK);
        if (sfd < 0) {
            rc = -errno;
        } else {
            *step = "ping";
            rc = write_full(cfd, "PING", 4, 3000);
            if (rc == 0) {
                char buf[4];
                *step = "read-ping";
                rc = read_full(sfd, buf, 4, 3000);
                if (rc == 0 && memcmp(buf, "PING", 4) != 0)
                    rc = -EPROTO;
            }
            if (rc == 0) {
                *step = "pong";
                rc = write_full(sfd, "PONG", 4, 3000);
            }
            if (rc == 0) {
                char buf[4];
                *step = "read-pong";
                rc = read_full(cfd, buf, 4, 3000);
                if (rc == 0 && memcmp(buf, "PONG", 4) != 0)
                    rc = -EPROTO;
            }
            close(sfd);
        }
    }
    close(cfd);
    close(lfd);
    return rc;
}

int main(void) {
    int ok = 0;
    printf("IPV6_PROBE_START\n");
    fflush(stdout);

    /* 1. UDP DNS over IPv6 (slirp resolver, host address as fallback). */
    int rc = dns_v6_once(V6_DNS, 2500);
    if (rc != 0)
        rc = dns_v6_once(V6_HOST, 2500);
    if (rc == 0) {
        printf("IPV6_UDP_DNS_OK\n");
        ok++;
    } else {
        printf("IPV6_UDP_DNS_FAIL errno=%d\n", -rc);
    }
    fflush(stdout);

    /* 1b. sendmmsg dual-query (glibc's parallel A+AAAA path): both
     * datagrams in one syscall, then read both replies. */
    {
        static const unsigned char qa[29] = {
            0x11,0x11, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1};
        static const unsigned char q6[29] = {
            0x22,0x22, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,28, 0,1};
        int fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
        struct sockaddr_in sa = {0};
        sa.sin_family = AF_INET;
        sa.sin_port = htons(53);
        inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
        connect(fd, (struct sockaddr *)&sa, sizeof(sa));
        struct iovec iov[2] = {{.iov_base = (void *)qa, .iov_len = sizeof(qa)},
                               {.iov_base = (void *)q6, .iov_len = sizeof(q6)}};
        struct mmsghdr mm[2] = {{0}, {0}};
        mm[0].msg_hdr.msg_iov = &iov[0];
        mm[0].msg_hdr.msg_iovlen = 1;
        mm[1].msg_hdr.msg_iov = &iov[1];
        mm[1].msg_hdr.msg_iovlen = 1;
        int n = sendmmsg(fd, mm, 2, 0);
        printf("IPV6_MMSG send n=%d len0=%u len1=%u errno=%d\n", n,
               n > 0 ? mm[0].msg_len : 0, n > 1 ? mm[1].msg_len : 0, errno);
        fflush(stdout);
        int got = 0;
        for (int it = 0; it < 4; it++) {
            struct pollfd pf = {.fd = fd, .events = POLLIN};
            if (poll(&pf, 1, 1000) <= 0)
                break;
            unsigned char r[512];
            ssize_t rn = recv(fd, r, sizeof(r), 0);
            if (rn > 1) {
                struct timespec tn;
                clock_gettime(CLOCK_MONOTONIC, &tn);
                printf("IPV6_MMSG recv n=%zd id=%02x%02x t=%ld\n", rn, r[0], r[1],
                       (long)(tn.tv_sec % 1000) * 1000 + tn.tv_nsec / 1000000);
                got++;
            }
        }
        printf("IPV6_MMSG got=%d\n", got);
        /* Discriminator: was a reply queued but never reported by poll? */
        {
            unsigned char r[512];
            ssize_t rn = recv(fd, r, sizeof(r), MSG_DONTWAIT);
            printf("IPV6_MMSG probe_after recv=%zd errno=%d%s\n", rn, errno,
                   rn > 1 ? "" : " (empty)");
            if (rn > 1)
                printf("IPV6_MMSG probe_after id=%02x%02x\n", r[0], r[1]);
            fflush(stdout);
        }

        /* Round 2: same dual send, but each query carries an EDNS0 OPT
         * RR (glibc sends EDNS by default). arcount=1, OPT: root name,
         * type 41, class 1232, ttl 0, rdlen 0. */
        unsigned char qa2[40], q62[40];
        memcpy(qa2, qa, sizeof(qa)); memcpy(q62, q6, sizeof(q6));
        qa2[0] = 0x55; qa2[1] = 0x55; q62[0] = 0x66; q62[1] = 0x66;
        static const unsigned char opt[11] = {0, 0, 29, 0x04, 0xd0, 0, 0, 0, 0, 0, 0};
        memcpy(qa2 + sizeof(qa), opt, sizeof(opt));
        memcpy(q62 + sizeof(q6), opt, sizeof(opt));
        qa2[11] = 1; q62[11] = 1;
        iov[0].iov_base = qa2; iov[0].iov_len = sizeof(qa2);
        iov[1].iov_base = q62; iov[1].iov_len = sizeof(q62);
        int n2 = sendmmsg(fd, mm, 2, 0);
        printf("IPV6_MMSG2 send n=%d len0=%u len1=%u errno=%d\n", n2,
               n2 > 0 ? mm[0].msg_len : 0, n2 > 1 ? mm[1].msg_len : 0, errno);
        fflush(stdout);
        int got2 = 0;
        for (int it = 0; it < 4; it++) {
            struct pollfd pf = {.fd = fd, .events = POLLIN};
            if (poll(&pf, 1, 1000) <= 0)
                break;
            unsigned char r[512];
            ssize_t rn = recv(fd, r, sizeof(r), 0);
            if (rn > 1) {
                printf("IPV6_MMSG2 recv n=%zd id=%02x%02x\n", rn, r[0], r[1]);
                got2++;
            }
        }
        printf("IPV6_MMSG2 got=%d\n", got2);
        fflush(stdout);
        close(fd);
    }
    /* 1c. Poll/recv/poll/recv with two queued datagrams: does the second
     * poll still report readable after the first datagram is drained? */
    {
        static const unsigned char qa[29] = {
            0x33,0x33, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1};
        static const unsigned char q6[29] = {
            0x44,0x44, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,28, 0,1};
        int fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
        struct sockaddr_in sa = {0};
        sa.sin_family = AF_INET;
        sa.sin_port = htons(53);
        inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
        connect(fd, (struct sockaddr *)&sa, sizeof(sa));
        send(fd, qa, sizeof(qa), 0);
        send(fd, q6, sizeof(q6), 0);
        for (int it = 0; it < 2; it++) {
            struct pollfd pf = {.fd = fd, .events = POLLIN};
            int pr = poll(&pf, 1, 1000);
            printf("IPV6_PR2 it=%d poll=%d revents=%x\n", it, pr, pf.revents);
            fflush(stdout);
            if (pr > 0) {
                unsigned char r[512];
                ssize_t rn = recv(fd, r, sizeof(r), 0);
                printf("IPV6_PR2 it=%d recv=%zd id=%02x%02x\n", it, rn,
                       rn > 1 ? r[0] : 0, rn > 1 ? r[1] : 0);
                fflush(stdout);
            }
        }
        close(fd);
    }

    /* 1d. Exact glibc send_dg shape: blocking connected socket, two
     * sends, poll(POLLIN, 5000), recvfrom into a sockaddr_in6, twice. */
    {
        static const unsigned char qa[40] = {
            0x77,0x77, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x01,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1,
            0,0, 29, 0x04,0xd0, 0,0,0,0, 0,0};
        static const unsigned char q6[40] = {
            0x88,0x88, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x01,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,28, 0,1,
            0,0, 29, 0x04,0xd0, 0,0,0,0, 0,0};
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in sa = {0};
        sa.sin_family = AF_INET;
        sa.sin_port = htons(53);
        inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
        printf("IPV6_GSIM connect=%d errno=%d\n", connect(fd, (struct sockaddr *)&sa, sizeof(sa)), errno);
        printf("IPV6_GSIM send1=%zd send2=%zd errno=%d\n",
               send(fd, qa, sizeof(qa), MSG_NOSIGNAL),
               send(fd, q6, sizeof(q6), MSG_NOSIGNAL), errno);
        fflush(stdout);
        for (int it = 0; it < 2; it++) {
            struct pollfd pf = {.fd = fd, .events = POLLIN};
            int pr = poll(&pf, 1, 5000);
            printf("IPV6_GSIM it=%d poll=%d revents=%x errno=%d\n", it, pr, pf.revents, errno);
            fflush(stdout);
            if (pr <= 0)
                break;
            unsigned char r[2048];
            struct sockaddr_in6 from = {0};
            socklen_t fl = sizeof(from);
            ssize_t rn = recvfrom(fd, r, sizeof(r), 0, (struct sockaddr *)&from, &fl);
            printf("IPV6_GSIM it=%d recvfrom=%zd id=%02x%02x fromlen=%u fam=%u errno=%d\n",
                   it, rn, rn > 1 ? r[0] : 0, rn > 1 ? r[1] : 0, fl, from.sin6_family, errno);
            fflush(stdout);
        }
        close(fd);
    }
    /* 1e. GSIM again, but with SO_RCVTIMEO/SO_SNDTIMEO set the way
     * glibc's reopen() does. */
    {
        static const unsigned char qa[29] = {
            0x99,0x99, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1};
        static const unsigned char q6[29] = {
            0xaa,0xaa, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,28, 0,1};
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        struct timeval tv = {.tv_sec = 5, .tv_usec = 0};
        int so1 = setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        int so2 = setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
        printf("IPV6_GSIM2 sockopts rcv=%d snd=%d errno=%d\n", so1, so2, errno);
        struct sockaddr_in sa = {0};
        sa.sin_family = AF_INET;
        sa.sin_port = htons(53);
        inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
        connect(fd, (struct sockaddr *)&sa, sizeof(sa));
        send(fd, qa, sizeof(qa), MSG_NOSIGNAL);
        send(fd, q6, sizeof(q6), MSG_NOSIGNAL);
        fflush(stdout);
        for (int it = 0; it < 2; it++) {
            struct pollfd pf = {.fd = fd, .events = POLLIN};
            int pr = poll(&pf, 1, 5000);
            printf("IPV6_GSIM2 it=%d poll=%d revents=%x errno=%d\n", it, pr, pf.revents, errno);
            fflush(stdout);
            if (pr <= 0)
                break;
            unsigned char r[2048];
            int rlen = -1;
            int ioc = ioctl(fd, FIONREAD, &rlen);
            printf("IPV6_GSIM2 it=%d fionread rc=%d val=%d errno=%d\n", it, ioc, rlen, errno);
            ssize_t rn = recv(fd, r, sizeof(r), 0);
            printf("IPV6_GSIM2 it=%d recv=%zd id=%02x%02x errno=%d\n",
                   it, rn, rn > 1 ? r[0] : 0, rn > 1 ? r[1] : 0, errno);
            fflush(stdout);
        }
        close(fd);
    }
    /* 1f. AF_UNSPEC on a numeric host: does the family merge itself fail
     * without any DNS? */
    {
        struct addrinfo hints = {0}, *res = NULL;
        hints.ai_family = AF_UNSPEC;
        hints.ai_socktype = SOCK_STREAM;
        int gai = getaddrinfo("1.2.3.4", "443", &hints, &res);
        printf("IPV6_GAI_NUM gai=%d\n", gai);
        fflush(stdout);
        if (res) freeaddrinfo(res);
    }

    /* 2. TCP over IPv6 self-test. */
    const char *step = "?";
    rc = tcp_v6_selftest(&step);
    if (rc == 0) {
        printf("IPV6_TCP_OK\n");
        ok++;
    } else {
        printf("IPV6_TCP_FAIL step=%s errno=%d\n", step, -rc);
    }
    fflush(stdout);

    /* 3. getaddrinfo AF_UNSPEC. */
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    errno = 0;
    h_errno = 0;
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    int gai = getaddrinfo("example.com", "443", &hints, &res);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    long gai_ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
    printf("IPV6_GAI gai=%d h_errno=%d errno=%d ms=%ld\n", gai, h_errno, errno, gai_ms);
    if (gai == 0) {
        ok++;
        if (res)
            freeaddrinfo(res);
    }
    fflush(stdout);

    /* 4. getsockname round-trip on a bound AF_INET6 UDP socket. */
    int name_ok = 0;
    int nfd = socket(AF_INET6, SOCK_DGRAM, 0);
    if (nfd >= 0) {
        struct sockaddr_in6 bsa = {0};
        bsa.sin6_family = AF_INET6;
        bsa.sin6_port = htons(NAME_PORT);
        inet_pton(AF_INET6, V6_GUEST, &bsa.sin6_addr);
        if (bind(nfd, (struct sockaddr *)&bsa, sizeof(bsa)) == 0) {
            struct sockaddr_in6 got = {0};
            socklen_t glen = sizeof(got);
            if (getsockname(nfd, (struct sockaddr *)&got, &glen) == 0 &&
                got.sin6_family == AF_INET6 && ntohs(got.sin6_port) == NAME_PORT &&
                glen == sizeof(got) &&
                memcmp(&got.sin6_addr, &bsa.sin6_addr, sizeof(bsa.sin6_addr)) == 0) {
                name_ok = 1;
            }
        }
        close(nfd);
    }
    if (name_ok) {
        printf("IPV6_NAME_OK\n");
        ok++;
    } else {
        printf("IPV6_NAME_FAIL\n");
    }
    fflush(stdout);

    printf("IPV6_PROBE_DONE ok=%d\n", ok);
    return ok == 4 ? 0 : 1;
}
