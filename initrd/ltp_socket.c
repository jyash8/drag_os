/* LTP-derived networking/socket probe -- ORIGINAL code modelling LTP semantics.
 *
 * Strictly loopback/local (no external network required).
 * Covers:
 *   - socketpair(AF_UNIX, SOCK_STREAM): read/write, EOF, EPIPE
 *   - socketpair(AF_UNIX, SOCK_DGRAM): message boundaries
 *   - AF_UNIX bind/listen/accept/connect in /tmp/ltp_sock_XXXX (with unlink)
 *   - send/recv/sendto/recvfrom
 *   - sendmsg/recvmsg with SCM_RIGHTS fd passing
 *   - shutdown(SHUT_WR/SHUT_RD)
 *   - getsockname/getpeername
 *   - setsockopt/getsockopt (SO_REUSEADDR, SO_TYPE, SO_ERROR, SO_RCVTIMEO)
 *   - AF_INET 127.0.0.1 loopback TCP and UDP roundtrips
 *   - poll/ppoll/select readiness and timeout on socketpair
 *
 * Output to /dev/ttyS0 (AGENTS.md 0a).
 */
#define _GNU_SOURCE
#include "ltp/ltp_common.h"

#include <arpa/inet.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>

static long ms_since(const struct timespec *t0)
{
    struct timespec t1;

    clock_gettime(CLOCK_MONOTONIC, &t1);
    return (t1.tv_sec - t0->tv_sec) * 1000 +
           (t1.tv_nsec - t0->tv_nsec) / 1000000;
}

static void close_fd(int *fd)
{
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

static int send_fd_with_byte(int sock, int fd_to_send, char tag)
{
    struct msghdr msg;
    struct iovec iov;
    char cmsgbuf[CMSG_SPACE(sizeof(int))];
    struct cmsghdr *cmsg;

    memset(&msg, 0, sizeof(msg));
    memset(cmsgbuf, 0, sizeof(cmsgbuf));
    iov.iov_base = &tag;
    iov.iov_len = 1;
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsgbuf;
    msg.msg_controllen = sizeof(cmsgbuf);

    cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cmsg), &fd_to_send, sizeof(int));

    return sendmsg(sock, &msg, MSG_NOSIGNAL) == 1 ? 0 : -1;
}

static int recv_fd_with_byte(int sock, char *tag_out)
{
    struct msghdr msg;
    struct iovec iov;
    char cmsgbuf[CMSG_SPACE(sizeof(int))];
    struct cmsghdr *cmsg;
    int got_fd = -1;

    memset(&msg, 0, sizeof(msg));
    memset(cmsgbuf, 0, sizeof(cmsgbuf));
    iov.iov_base = tag_out;
    iov.iov_len = 1;
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsgbuf;
    msg.msg_controllen = sizeof(cmsgbuf);

    if (recvmsg(sock, &msg, 0) != 1)
        return -1;
    for (cmsg = CMSG_FIRSTHDR(&msg); cmsg != NULL;
         cmsg = CMSG_NXTHDR(&msg, cmsg)) {
        if (cmsg->cmsg_level == SOL_SOCKET &&
            cmsg->cmsg_type == SCM_RIGHTS &&
            cmsg->cmsg_len >= CMSG_LEN(sizeof(int))) {
            memcpy(&got_fd, CMSG_DATA(cmsg), sizeof(int));
            break;
        }
    }
    return got_fd;
}

int main(void)
{
    int sv[2] = {-1, -1};
    int ok;
    char path[sizeof(((struct sockaddr_un *)0)->sun_path)];

    ltp_serial();
    signal(SIGPIPE, SIG_IGN);
    alarm(30); /* watchdog: every wait below is bounded */

    snprintf(path, sizeof(path), "/tmp/ltp_sock_%d", (int)getpid());
    unlink(path);

    /* ---- 1. socketpair(AF_UNIX, SOCK_STREAM): bidirectional R/W ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        char buf[32] = {0};
        ssize_t n1, n2;

        errno = 0;
        n1 = write(sv[0], "hello", 5);
        n2 = read(sv[1], buf, sizeof(buf));
        ok = n1 == 5 && n2 == 5 && memcmp(buf, "hello", 5) == 0;

        memset(buf, 0, sizeof(buf));
        errno = 0;
        n1 = write(sv[1], "world!", 6);
        n2 = read(sv[0], buf, sizeof(buf));
        ok = ok && n1 == 6 && n2 == 6 && memcmp(buf, "world!", 6) == 0;

        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("SOCKPAIR_STREAM_RW", ok);

    /* ---- 2. socketpair(AF_UNIX, SOCK_STREAM): EOF after drain ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        char buf[16] = {0};
        ssize_t n1, n2;

        errno = 0;
        ok = write(sv[0], "eof", 3) == 3;
        close_fd(&sv[0]);
        n1 = read(sv[1], buf, sizeof(buf));
        n2 = read(sv[1], buf, sizeof(buf));
        ok = ok && n1 == 3 && memcmp(buf, "eof", 3) == 0 && n2 == 0;
        close_fd(&sv[1]);
    }
    ltp_check("SOCKPAIR_STREAM_EOF", ok);

    /* ---- 3. socketpair(AF_UNIX, SOCK_STREAM): EPIPE on closed peer ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        ssize_t n;

        close_fd(&sv[1]);
        errno = 0;
        n = send(sv[0], "x", 1, MSG_NOSIGNAL);
        ok = n == -1 && errno == EPIPE;
        close_fd(&sv[0]);
    }
    ltp_check("SOCKPAIR_STREAM_EPIPE", ok);

    /* ---- 4. socketpair(AF_UNIX, SOCK_DGRAM): message boundaries ---- */
    ok = socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0;
    if (ok) {
        char b1[32] = {0}, b2[32] = {0};
        ssize_t r1, r2;

        errno = 0;
        ok = send(sv[0], "one", 3, 0) == 3 &&
             send(sv[0], "second", 6, 0) == 6;
        if (ok) {
            r1 = recv(sv[1], b1, sizeof(b1), 0);
            r2 = recv(sv[1], b2, sizeof(b2), 0);
            ok = r1 == 3 && memcmp(b1, "one", 3) == 0 &&
                 r2 == 6 && memcmp(b2, "second", 6) == 0;
        }
        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("SOCKPAIR_DGRAM_BOUNDARY", ok);

    /* ---- 5. AF_UNIX bind/listen/accept/connect + getsockname/getpeername ---- */
    {
        int srv = socket(AF_UNIX, SOCK_STREAM, 0);
        int cli = -1;
        int name_ok = 0;
        struct sockaddr_un addr;

        memset(&addr, 0, sizeof(addr));
        addr.sun_family = AF_UNIX;
        strncpy(addr.sun_path, path, sizeof(addr.sun_path) - 1);
        unlink(path);

        ok = srv >= 0 &&
             bind(srv, (struct sockaddr *)&addr, sizeof(addr)) == 0 &&
             listen(srv, 4) == 0;

        if (ok) {
            struct sockaddr_un sn;
            socklen_t snlen = sizeof(sn);

            memset(&sn, 0, sizeof(sn));
            errno = 0;
            if (getsockname(srv, (struct sockaddr *)&sn, &snlen) == 0) {
                name_ok = sn.sun_family == AF_UNIX &&
                          strcmp(sn.sun_path, path) == 0;
            }
        }

        if (ok) {
            pid_t pid = fork();
            int sig = 0;
            int acc = -1;
            char buf[32] = {0};

            if (pid == 0) {
                struct sockaddr_un pn;
                socklen_t pnlen = sizeof(pn);
                char rbuf[16] = {0};
                int cok;

                close(srv);
                cli = socket(AF_UNIX, SOCK_STREAM, 0);
                if (cli < 0)
                    _exit(1);
                if (connect(cli, (struct sockaddr *)&addr, sizeof(addr)) != 0)
                    _exit(2);
                memset(&pn, 0, sizeof(pn));
                cok = getpeername(cli, (struct sockaddr *)&pn, &pnlen) == 0 &&
                      pn.sun_family == AF_UNIX &&
                      strcmp(pn.sun_path, path) == 0;
                if (!cok)
                    _exit(3);
                if (send(cli, "ping", 4, MSG_NOSIGNAL) != 4)
                    _exit(4);
                if (recv(cli, rbuf, sizeof(rbuf), 0) != 4 ||
                    memcmp(rbuf, "pong", 4) != 0)
                    _exit(5);
                close(cli);
                _exit(0);
            }

            if (pid > 0) {
                acc = accept(srv, NULL, NULL);
                ok = acc >= 0 &&
                     recv(acc, buf, sizeof(buf), 0) == 4 &&
                     memcmp(buf, "ping", 4) == 0 &&
                     send(acc, "pong", 4, MSG_NOSIGNAL) == 4;
                close_fd(&acc);
                ok = ok && ltp_wait_child(pid, &sig) == 0;
                name_ok = name_ok && ok;
            } else {
                ok = 0;
            }
        }

        close_fd(&srv);
        unlink(path);
        ltp_check("UNIX_STREAM_BIND_LISTEN_ACCEPT_CONNECT", ok);
        ltp_check("UNIX_GETSOCKNAME_GETPEERNAME", name_ok);
    }

    /* ---- 6. sendto/recvfrom on AF_UNIX SOCK_DGRAM socketpair ---- */
    ok = socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0;
    if (ok) {
        char buf[32] = {0};
        ssize_t s, r;

        errno = 0;
        s = sendto(sv[0], "dgram", 5, 0, NULL, 0);
        r = recvfrom(sv[1], buf, sizeof(buf), 0, NULL, NULL);
        ok = s == 5 && r == 5 && memcmp(buf, "dgram", 5) == 0;
        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("UNIX_SENDTO_RECVFROM", ok);

    /* ---- 7. sendmsg/recvmsg with SCM_RIGHTS fd passing ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        int p[2] = {-1, -1};
        int rfd = -1;
        char tag = 0;
        char pbuf[16] = {0};

        if (pipe(p) == 0) {
            errno = 0;
            ok = send_fd_with_byte(sv[0], p[1], 'F') == 0;
            if (ok) {
                errno = 0;
                rfd = recv_fd_with_byte(sv[1], &tag);
                ok = rfd >= 0 && tag == 'F' &&
                     write(rfd, "scm!", 4) == 4 &&
                     read(p[0], pbuf, sizeof(pbuf)) == 4 &&
                     memcmp(pbuf, "scm!", 4) == 0;
            }
            close_fd(&rfd);
            close_fd(&p[0]);
            close_fd(&p[1]);
        } else {
            ok = 0;
        }
        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("UNIX_SENDMSG_RECVMSG_SCM_RIGHTS", ok);

    /* ---- 8. shutdown(SHUT_WR / SHUT_RD) ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        char buf[16] = {0};
        ssize_t n;

        errno = 0;
        ok = shutdown(sv[0], SHUT_WR) == 0;
        /* Peer sees EOF. */
        n = recv(sv[1], buf, sizeof(buf), 0);
        ok = ok && n == 0;
        /* Reverse direction still open before SHUT_RD. */
        ok = ok && send(sv[1], "rev", 3, MSG_NOSIGNAL) == 3 &&
             recv(sv[0], buf, sizeof(buf), 0) == 3 &&
             memcmp(buf, "rev", 3) == 0;
        /* SHUT_RD on sv[0] causes peer send to fail with EPIPE. */
        ok = ok && shutdown(sv[0], SHUT_RD) == 0;
        errno = 0;
        n = send(sv[1], "no", 2, MSG_NOSIGNAL);
        ok = ok && n == -1 && errno == EPIPE;

        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("UNIX_SHUTDOWN_RDWR", ok);

    /* ---- 9. setsockopt/getsockopt: SO_REUSEADDR, SO_TYPE, SO_ERROR ---- */
    {
        int s1 = socket(AF_UNIX, SOCK_STREAM, 0);
        int s2 = socket(AF_UNIX, SOCK_DGRAM, 0);
        int val = 0, out = -1;
        socklen_t len = sizeof(out);

        ok = s1 >= 0 && s2 >= 0;
        if (ok) {
            val = 1;
            errno = 0;
            ok = setsockopt(s1, SOL_SOCKET, SO_REUSEADDR, &val, sizeof(val)) == 0;
            len = sizeof(out);
            out = 0;
            ok = ok && getsockopt(s1, SOL_SOCKET, SO_REUSEADDR, &out, &len) == 0 &&
                 out == 1;

            len = sizeof(out);
            out = 0;
            ok = ok && getsockopt(s1, SOL_SOCKET, SO_TYPE, &out, &len) == 0 &&
                 out == SOCK_STREAM;

            len = sizeof(out);
            out = 0;
            ok = ok && getsockopt(s2, SOL_SOCKET, SO_TYPE, &out, &len) == 0 &&
                 out == SOCK_DGRAM;

            len = sizeof(out);
            out = -1;
            ok = ok && getsockopt(s1, SOL_SOCKET, SO_ERROR, &out, &len) == 0 &&
                 out == 0;
        }
        close_fd(&s1);
        close_fd(&s2);
    }
    ltp_check("SOCKOPT_REUSEADDR_TYPE_ERROR", ok);

    /* ---- 10. setsockopt/getsockopt: SO_RCVTIMEO round-trip & expiry ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        struct timeval tv, got;
        struct timespec t0;
        socklen_t glen = sizeof(got);
        char c;
        ssize_t n;
        long elapsed;

        tv.tv_sec = 0;
        tv.tv_usec = 150000;
        errno = 0;
        ok = setsockopt(sv[0], SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) == 0;
        memset(&got, 0, sizeof(got));
        ok = ok && getsockopt(sv[0], SOL_SOCKET, SO_RCVTIMEO, &got, &glen) == 0 &&
             got.tv_sec == 0 && got.tv_usec == 150000;
        if (ok) {
            clock_gettime(CLOCK_MONOTONIC, &t0);
            errno = 0;
            n = recv(sv[0], &c, 1, 0);
            elapsed = ms_since(&t0);
            ok = n == -1 && (errno == EAGAIN || errno == EWOULDBLOCK) &&
                 elapsed >= 50 && elapsed < 3000;
        }
        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("SOCKOPT_RCVTIMEO", ok);

    /* ---- 11. AF_INET 127.0.0.1 loopback TCP roundtrip ---- */
    {
        int srv = socket(AF_INET, SOCK_STREAM, 0);
        struct sockaddr_in sa;
        socklen_t salen = sizeof(sa);
        int one = 1;

        memset(&sa, 0, sizeof(sa));
        sa.sin_family = AF_INET;
        sa.sin_port = htons(0);
        sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);

        ok = srv >= 0 &&
             setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one)) == 0 &&
             bind(srv, (struct sockaddr *)&sa, sizeof(sa)) == 0 &&
             getsockname(srv, (struct sockaddr *)&sa, &salen) == 0 &&
             sa.sin_port != 0 &&
             listen(srv, 4) == 0;

        if (ok) {
            pid_t pid = fork();
            int sig = 0;

            if (pid == 0) {
                int cli = socket(AF_INET, SOCK_STREAM, 0);
                struct sockaddr_in dst, peer;
                socklen_t plen = sizeof(peer);
                char rbuf[16] = {0};

                close(srv);
                if (cli < 0)
                    _exit(1);
                memset(&dst, 0, sizeof(dst));
                dst.sin_family = AF_INET;
                dst.sin_port = sa.sin_port;
                dst.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
                if (connect(cli, (struct sockaddr *)&dst, sizeof(dst)) != 0)
                    _exit(2);
                memset(&peer, 0, sizeof(peer));
                if (getpeername(cli, (struct sockaddr *)&peer, &plen) != 0 ||
                    peer.sin_addr.s_addr != htonl(INADDR_LOOPBACK))
                    _exit(3);
                if (send(cli, "tcp1", 4, MSG_NOSIGNAL) != 4)
                    _exit(4);
                if (recv(cli, rbuf, sizeof(rbuf), 0) != 4 ||
                    memcmp(rbuf, "tcp2", 4) != 0)
                    _exit(5);
                close(cli);
                _exit(0);
            }

            if (pid > 0) {
                int acc = accept(srv, NULL, NULL);
                char buf[16] = {0};

                ok = acc >= 0 &&
                     recv(acc, buf, sizeof(buf), 0) == 4 &&
                     memcmp(buf, "tcp1", 4) == 0 &&
                     send(acc, "tcp2", 4, MSG_NOSIGNAL) == 4;
                close_fd(&acc);
                ok = ok && ltp_wait_child(pid, &sig) == 0;
            } else {
                ok = 0;
            }
        }
        close_fd(&srv);
    }
    ltp_check("INET_TCP_LOOPBACK", ok);

    /* ---- 12. AF_INET 127.0.0.1 loopback UDP roundtrip ---- */
    {
        int srv = socket(AF_INET, SOCK_DGRAM, 0);
        int cli = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in sa, src;
        socklen_t salen = sizeof(sa);
        socklen_t srclen = sizeof(src);
        struct timeval tv;
        char buf[32] = {0};

        tv.tv_sec = 2;
        tv.tv_usec = 0;

        memset(&sa, 0, sizeof(sa));
        sa.sin_family = AF_INET;
        sa.sin_port = htons(0);
        sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);

        ok = srv >= 0 && cli >= 0 &&
             setsockopt(srv, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) == 0 &&
             setsockopt(cli, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) == 0 &&
             bind(srv, (struct sockaddr *)&sa, sizeof(sa)) == 0 &&
             getsockname(srv, (struct sockaddr *)&sa, &salen) == 0 &&
             sa.sin_port != 0;

        if (ok) {
            errno = 0;
            ok = sendto(cli, "udp1", 4, 0, (struct sockaddr *)&sa,
                        sizeof(sa)) == 4 &&
                 recvfrom(srv, buf, sizeof(buf), 0, (struct sockaddr *)&src,
                          &srclen) == 4 &&
                 memcmp(buf, "udp1", 4) == 0;
            if (ok) {
                memset(buf, 0, sizeof(buf));
                ok = sendto(srv, "udp2", 4, 0, (struct sockaddr *)&src,
                            srclen) == 4 &&
                     recvfrom(cli, buf, sizeof(buf), 0, NULL, NULL) == 4 &&
                     memcmp(buf, "udp2", 4) == 0;
            }
        }
        close_fd(&srv);
        close_fd(&cli);
    }
    ltp_check("INET_UDP_LOOPBACK", ok);

    /* ---- 13. poll/ppoll/select readiness and timeout on socketpair ---- */
    ok = socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0;
    if (ok) {
        struct pollfd pfd;
        struct timespec ts;
        struct timeval tv;
        fd_set rfds;
        char c;

        pfd.fd = sv[1];
        pfd.events = POLLIN;
        pfd.revents = 0;
        errno = 0;
        ok = poll(&pfd, 1, 50) == 0;

        ts.tv_sec = 0;
        ts.tv_nsec = 50000000;
        pfd.revents = 0;
        ok = ok && ppoll(&pfd, 1, &ts, NULL) == 0;

        FD_ZERO(&rfds);
        FD_SET(sv[1], &rfds);
        tv.tv_sec = 0;
        tv.tv_usec = 50000;
        ok = ok && select(sv[1] + 1, &rfds, NULL, NULL, &tv) == 0;

        /* Now write a byte and verify all three report readability. */
        ok = ok && write(sv[0], "R", 1) == 1;

        pfd.revents = 0;
        ok = ok && poll(&pfd, 1, 100) == 1 && (pfd.revents & POLLIN) != 0;

        ts.tv_sec = 0;
        ts.tv_nsec = 100000000;
        pfd.revents = 0;
        ok = ok && ppoll(&pfd, 1, &ts, NULL) == 1 &&
             (pfd.revents & POLLIN) != 0;

        FD_ZERO(&rfds);
        FD_SET(sv[1], &rfds);
        tv.tv_sec = 0;
        tv.tv_usec = 100000;
        ok = ok && select(sv[1] + 1, &rfds, NULL, NULL, &tv) == 1 &&
             FD_ISSET(sv[1], &rfds);

        ok = ok && read(sv[1], &c, 1) == 1 && c == 'R';

        close_fd(&sv[0]);
        close_fd(&sv[1]);
    }
    ltp_check("POLL_PPOLL_SELECT_READY_AND_TIMEOUT", ok);

    return ltp_done();
}
