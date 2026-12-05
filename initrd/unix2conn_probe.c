// Two sequential AF_UNIX stream clients against one epoll-driven listener.
//
// Reproduces the dbus-daemon/Epiphany stall pattern in isolation: the first
// client completes an AUTH-style exchange and disconnects; the second client
// connects, writes AUTH, and waits for the server to accept+read+reply.
// Run in both level-triggered and edge-triggered modes (GLib sources use ET).

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static int failures;

static int fail(const char *what)
{
    printf("UNIX2CONN_FAIL:%s errno=%d (%s)\n", what, errno, strerror(errno));
    failures++;
    return -1;
}

static int read_with_timeout(int fd, char *buf, size_t cap, int timeout_ms)
{
    struct pollfd pfd = { .fd = fd, .events = POLLIN };
    int r;
    do {
        r = poll(&pfd, 1, timeout_ms);
    } while (r < 0 && errno == EINTR);
    if (r <= 0) {
        errno = ETIMEDOUT;
        return -1;
    }
    ssize_t n = read(fd, buf, cap);
    return n < 0 ? -1 : (int)n;
}

static int write_all(int fd, const char *buf, size_t len)
{
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

// One server-side accept+read+reply cycle. Returns accepted fd or -1.
static int server_accept_read_reply(int epfd, int listener, const char *tag)
{
    struct epoll_event ev;
    int n = epoll_wait(epfd, &ev, 1, 1000);
    if (n <= 0) {
        char what[64];
        snprintf(what, sizeof(what), "%s-listener-wait", tag);
        return fail(what) - 1;
    }
    if (ev.data.fd != listener) {
        printf("UNIX2CONN_FAIL:%s-wrong-fd fd=%d\n", tag, ev.data.fd);
        failures++;
        return -1;
    }
    int conn = accept4(listener, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
    if (conn < 0) {
        char what[64];
        snprintf(what, sizeof(what), "%s-accept", tag);
        fail(what);
        return -1;
    }
    // Wait for the AUTH bytes (client may have written before accept).
    char buf[64];
    int got = read_with_timeout(conn, buf, sizeof(buf) - 1, 1000);
    if (got <= 0) {
        char what[64];
        snprintf(what, sizeof(what), "%s-read", tag);
        fail(what);
        close(conn);
        return -1;
    }
    buf[got] = '\0';
    if (write_all(conn, "REJECTED EXTERNAL\r\n", 19) < 0) {
        char what[64];
        snprintf(what, sizeof(what), "%s-reply", tag);
        fail(what);
        close(conn);
        return -1;
    }
    return conn;
}

static int client_exchange(int listener_path_fd, const char *path, const char *tag)
{
    (void)listener_path_fd;
    int c = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (c < 0)
        return fail("client-socket");
    struct sockaddr_un un;
    memset(&un, 0, sizeof(un));
    un.sun_family = AF_UNIX;
    strncpy(un.sun_path, path, sizeof(un.sun_path) - 1);
    if (connect(c, (struct sockaddr *)&un, sizeof(un)) < 0) {
        char what[64];
        snprintf(what, sizeof(what), "%s-connect", tag);
        fail(what);
        close(c);
        return -1;
    }
    if (write_all(c, "AUTH\r\n", 6) < 0) {
        char what[64];
        snprintf(what, sizeof(what), "%s-write", tag);
        fail(what);
        close(c);
        return -1;
    }
    return c;
}

static int run_phase(int edge, const char *name)
{
    char path[64];
    snprintf(path, sizeof(path), "/tmp/u2c-%s.sock", name);
    unlink(path);

    int listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (listener < 0)
        return fail("listener-socket");
    struct sockaddr_un un;
    memset(&un, 0, sizeof(un));
    un.sun_family = AF_UNIX;
    strncpy(un.sun_path, path, sizeof(un.sun_path) - 1);
    if (bind(listener, (struct sockaddr *)&un, sizeof(un)) < 0)
        return fail("bind");
    if (listen(listener, 10) < 0)
        return fail("listen");

    int epfd = epoll_create1(EPOLL_CLOEXEC);
    if (epfd < 0)
        return fail("epoll-create");
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = EPOLLIN | (edge ? EPOLLET : 0);
    ev.data.fd = listener;
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, listener, &ev) < 0)
        return fail("epoll-add-listener");

    for (int round = 1; round <= 2; round++) {
        char tag[32];
        snprintf(tag, sizeof(tag), "%s-c%d", name, round);
        int client = client_exchange(listener, path, tag);
        if (client < 0)
            return fail(tag);
        int conn = server_accept_read_reply(epfd, listener, tag);
        if (conn < 0) {
            close(client);
            return -1;
        }
        char buf[64];
        int got = read_with_timeout(client, buf, sizeof(buf) - 1, 1000);
        if (got <= 0 || memcmp(buf, "REJECTED", 8) != 0) {
            char what[64];
            snprintf(what, sizeof(what), "%s-client-read", tag);
            fail(what);
            close(conn);
            close(client);
            return -1;
        }
        close(conn);
        close(client);
        printf("UNIX2CONN_%s_C%d_OK\n", name, round);
        fflush(stdout);
    }

    close(epfd);
    close(listener);
    unlink(path);
    printf("UNIX2CONN_%s_OK\n", name);
    fflush(stdout);
    return 0;
}

int main(void)
{
    run_phase(0, "level");
    run_phase(1, "edge");
    if (failures == 0) {
        printf("UNIX2CONN_PASS\n");
        return 0;
    }
    printf("UNIX2CONN_FAILURES=%d\n", failures);
    return 1;
}
