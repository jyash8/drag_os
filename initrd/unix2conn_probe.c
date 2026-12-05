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
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static int fail(const char *what)
{
    printf("UNIX2CONN_FAIL:%s errno=%d (%s)\n", what, errno, strerror(errno));
    failures++;
    return -1;
}

static int peercred_fail(const char *what)
{
    printf("PEERCRED_FAIL:%s errno=%d (%s)\n", what, errno, strerror(errno));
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

// Forked-server SO_PEERCRED case (AGENTS.md §11): the client end must
// report the listener/binder's credentials (parent pid), and the accepted
// end must report the connector's credentials (child pid). uid/gid are the
// same for both processes in the guest, so pid is the discriminating field.
static int run_peercred_case(void)
{
    pid_t parent_pid = getpid();
    uid_t uid = getuid();
    gid_t gid = getgid();
    char path[64];
    snprintf(path, sizeof(path), "/tmp/u2c-peer-%d.sock", (int)parent_pid);
    unlink(path);

    int listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (listener < 0)
        return peercred_fail("peercred-listener-socket");
    struct sockaddr_un un;
    memset(&un, 0, sizeof(un));
    un.sun_family = AF_UNIX;
    strncpy(un.sun_path, path, sizeof(un.sun_path) - 1);
    if (bind(listener, (struct sockaddr *)&un, sizeof(un)) < 0) {
        peercred_fail("peercred-bind");
        close(listener);
        unlink(path);
        return -1;
    }
    if (listen(listener, 5) < 0) {
        peercred_fail("peercred-listen");
        close(listener);
        unlink(path);
        return -1;
    }

    fflush(stdout);
    pid_t child_pid = fork();
    if (child_pid < 0) {
        peercred_fail("peercred-fork");
        close(listener);
        unlink(path);
        return -1;
    }

    if (child_pid == 0) {
        pid_t self_pid = getpid();
        close(listener);
        int c = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (c < 0) {
            printf("PEERCRED_CLIENT_FAIL:socket errno=%d (%s)\n",
                   errno, strerror(errno));
            fflush(stdout);
            _exit(1);
        }
        if (connect(c, (struct sockaddr *)&un, sizeof(un)) < 0) {
            printf("PEERCRED_CLIENT_FAIL:connect errno=%d (%s)\n",
                   errno, strerror(errno));
            fflush(stdout);
            _exit(1);
        }
        struct ucred cred;
        socklen_t cred_len = sizeof(cred);
        memset(&cred, 0, sizeof(cred));
        if (getsockopt(c, SOL_SOCKET, SO_PEERCRED, &cred, &cred_len) < 0) {
            printf("PEERCRED_CLIENT_FAIL:getsockopt errno=%d (%s)\n",
                   errno, strerror(errno));
            fflush(stdout);
            _exit(1);
        }
        if (cred.pid != parent_pid || cred.pid == self_pid ||
            cred.uid != uid || cred.gid != gid) {
            printf("PEERCRED_CLIENT_FAIL:cred pid=%d uid=%u gid=%u "
                   "expected_parent=%d child=%d uid=%u gid=%u\n",
                   (int)cred.pid, (unsigned int)cred.uid,
                   (unsigned int)cred.gid, (int)parent_pid, (int)self_pid,
                   (unsigned int)uid, (unsigned int)gid);
            fflush(stdout);
            _exit(1);
        }
        printf("PEERCRED_CLIENT_OK pid=%d\n", (int)cred.pid);
        fflush(stdout);
        _exit(0);
    }

    // Parent: bounded wait for the child's connection before accept4, so a
    // dead child cannot leave us blocked in accept forever.
    int conn = -1;
    int ok = 1;
    struct pollfd pfd = { .fd = listener, .events = POLLIN };
    int pr;
    do {
        pr = poll(&pfd, 1, 5000);
    } while (pr < 0 && errno == EINTR);
    if (pr <= 0) {
        printf("PEERCRED_FAIL:accept-poll poll=%d errno=%d (%s)\n",
               pr, errno, strerror(errno));
        failures++;
        ok = 0;
        kill(child_pid, SIGKILL);
    } else {
        conn = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
        if (conn < 0) {
            peercred_fail("peercred-accept");
            ok = 0;
        } else {
            struct ucred cred;
            socklen_t cred_len = sizeof(cred);
            memset(&cred, 0, sizeof(cred));
            if (getsockopt(conn, SOL_SOCKET, SO_PEERCRED, &cred,
                           &cred_len) < 0) {
                peercred_fail("peercred-server-getsockopt");
                ok = 0;
            } else if (cred.pid != child_pid || cred.uid != uid ||
                       cred.gid != gid) {
                printf("PEERCRED_FAIL:server-cred pid=%d uid=%u gid=%u "
                       "expected_child=%d uid=%u gid=%u\n",
                       (int)cred.pid, (unsigned int)cred.uid,
                       (unsigned int)cred.gid, (int)child_pid,
                       (unsigned int)uid, (unsigned int)gid);
                failures++;
                ok = 0;
            } else {
                printf("PEERCRED_SERVER_OK pid=%d\n", (int)cred.pid);
                fflush(stdout);
            }
        }
    }

    // The child exits independently of accept (connect + getsockopt +
    // _exit), or was SIGKILLed on the poll-timeout path above.
    int status = 0;
    pid_t waited;
    do {
        waited = waitpid(child_pid, &status, 0);
    } while (waited < 0 && errno == EINTR);
    if (waited < 0) {
        printf("PEERCRED_FAIL:waitpid errno=%d (%s)\n",
               errno, strerror(errno));
        failures++;
        ok = 0;
    } else if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("PEERCRED_FAIL:child-exit status=%d\n", status);
        failures++;
        ok = 0;
    }

    if (conn >= 0)
        close(conn);
    close(listener);
    unlink(path);
    return ok ? 0 : -1;
}

int main(void)
{
    run_phase(0, "level");
    run_phase(1, "edge");
    run_peercred_case();
    if (failures == 0) {
        printf("UNIX2CONN_PASS\n");
        return 0;
    }
    printf("UNIX2CONN_FAILURES=%d\n", failures);
    return 1;
}
