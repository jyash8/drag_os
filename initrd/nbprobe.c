/* nbprobe: nonblocking socket entry-point differential.
 * NSS/NSPR (Firefox) drives TLS+HTTP2 over NONBLOCKING TCP using
 * read/recv/recvmsg + poll + ioctl(FIONREAD). FF's first post-
 * handshake Http2 ReadSegments failed NS_ERROR_FAILURE where
 * WOULD_BLOCK or data was expected. This probe exercises every
 * entry point at idle/data/drained/keep-alive states; host output
 * is the reference, guest deviations localize the kernel path. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <fcntl.h>
#include <poll.h>
#include <netdb.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <netinet/in.h>

static void show(const char *tag, ssize_t n) {
    if (n < 0)
        printf("%s ERR %d\n", tag, errno);
    else
        printf("%s RET %zd\n", tag, n);
    fflush(stdout);
}

static int connect_port(const char *host, int port) {
    struct addrinfo hints = {0}, *res = NULL;
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    char ps[8];
    snprintf(ps, sizeof ps, "%d", port);
    if (getaddrinfo(host, ps, &hints, &res) != 0 || !res) {
        printf("NB_GAI_FAIL %s\n", host);
        return -1;
    }
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (connect(fd, res->ai_addr, res->ai_addrlen) != 0) {
        printf("NB_CONNECT_FAIL errno=%d\n", errno);
        return -1;
    }
    freeaddrinfo(res);
    return fd;
}

static void fionread(int fd, const char *tag) {
    int avail = -777;
    errno = 0;
    int rc = ioctl(fd, FIONREAD, &avail);
    printf("%s rc=%d val=%d errno=%d\n", tag, rc, avail, errno);
    fflush(stdout);
}

static int poll_ev(int fd, int ms) {
    struct pollfd p = {fd, POLLIN, 0};
    int n = poll(&p, 1, ms);
    printf("POLL rc=%d revents=%d\n", n, p.revents);
    fflush(stdout);
    return n == 1 ? p.revents : -1;
}

int main(void) {
    char buf[8192];
    struct iovec iov = {buf, sizeof buf};
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;

    /* --- 443 idle: every entry point must say EAGAIN / 0, never EOF --- */
    int fd = connect_port("example.com", 443);
    if (fd < 0) return 1;
    fcntl(fd, F_SETFL, O_NONBLOCK);
    show("NB_READ_EMPTY", read(fd, buf, sizeof buf));
    show("NB_RECV_EMPTY", recv(fd, buf, sizeof buf, 0));
    show("NB_RECVMSG_EMPTY", recvmsg(fd, &msg, 0));
    fionread(fd, "NB_FIONREAD_IDLE");
    printf("NB_POLL_IDLE ");
    poll_ev(fd, 200);
    close(fd);

    /* --- 80 HTTP/1.0: data arrival, drain, EOF only at FIN --- */
    fd = connect_port("example.com", 80);
    if (fd < 0) return 1;
    const char *req10 = "GET / HTTP/1.0\r\nHost: example.com\r\n\r\n";
    send(fd, req10, strlen(req10), 0);
    fcntl(fd, F_SETFL, O_NONBLOCK);
    printf("NB_POLL_DATA ");
    poll_ev(fd, 3000);
    fionread(fd, "NB_FIONREAD_DATA");
    long total = 0;
    int chunks = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, buf, 256);
        if (n > 0) { total += n; chunks++; continue; }
        printf("NB_DRAIN_READ_END ret=%zd errno=%d total=%ld chunks=%d\n",
               n, errno, total, chunks);
        break;
    }
    fionread(fd, "NB_FIONREAD_DRAINED");
    show("NB_READ_AFTER_DRAIN", read(fd, buf, sizeof buf));
    printf("NB_POLL_AFTER ");
    poll_ev(fd, 200);
    close(fd);

    /* --- 80 HTTP/1.1 keep-alive: drained must be EAGAIN, not EOF --- */
    fd = connect_port("example.com", 80);
    if (fd < 0) return 1;
    const char *req11 =
        "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\r\n";
    send(fd, req11, strlen(req11), 0);
    fcntl(fd, F_SETFL, O_NONBLOCK);
    printf("NB_KA_POLL ");
    poll_ev(fd, 3000);
    total = 0;
    const char *outcome = "none";
    for (;;) {
        errno = 0;
        ssize_t n = recvmsg(fd, &msg, 0);
        if (n > 0) { total += n; continue; }
        if (n == 0) outcome = "EOF_OPEN_CONN";
        else if (errno == EAGAIN || errno == EWOULDBLOCK) outcome = "eagain_drained";
        else outcome = "error";
        printf("NB_KA_DRAIN_END ret=%zd errno=%d outcome=%s total=%ld\n",
               n, errno, outcome, total);
        break;
    }
    fionread(fd, "NB_KA_FIONREAD_DRAINED");
    printf("NB_KA_POLL_AFTER ");
    poll_ev(fd, 200);
    show("NB_KA_RECVMSG_EMPTY", recvmsg(fd, &msg, 0));
    close(fd);

    /* --- MSG_PEEK: copy without consuming (NSS record-header peek).
     * Pre-fix DragOS ignored MSG_PEEK on TCP (peek consumed), which
     * desync'd NSS's first app-data record read -> NS_ERROR_FAILURE.
     * PEEK1/PEEK2/PEEKMSG must agree, CONSUME1 must repeat them. --- */
    fd = connect_port("example.com", 80);
    if (fd < 0) return 1;
    send(fd, req10, strlen(req10), 0);
    printf("NB_PEEK_POLL ");
    poll_ev(fd, 3000);
    {
        char head[13];
        ssize_t n1 = recv(fd, buf, 64, MSG_PEEK);
        if (n1 >= 12) { memcpy(head, buf, 12); head[12] = 0; }
        else head[0] = 0;
        printf("NB_PEEK1 ret=%zd head=%s\n", n1, head);
        ssize_t n2 = recv(fd, buf, 64, MSG_PEEK | MSG_DONTWAIT);
        if (n2 >= 12) { memcpy(head, buf, 12); head[12] = 0; }
        else head[0] = 0;
        printf("NB_PEEK2 ret=%zd head=%s\n", n2, head);
        memset(&msg, 0, sizeof msg);
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        ssize_t n3 = recvmsg(fd, &msg, MSG_PEEK | MSG_DONTWAIT);
        if (n3 >= 12) { memcpy(head, buf, 12); head[12] = 0; }
        else head[0] = 0;
        printf("NB_PEEKMSG ret=%zd head=%s\n", n3, head);
        ssize_t n4 = read(fd, buf, 64);
        if (n4 >= 12) { memcpy(head, buf, 12); head[12] = 0; }
        else head[0] = 0;
        printf("NB_CONSUME1 ret=%zd head=%s\n", n4, head);
        fflush(stdout);
    }
    close(fd);
    printf("NBPROBE_DONE\n");
    fflush(stdout);
    return 0;
}
