/* abstract_unix.c — AF_UNIX abstract-namespace probe.
 *
 * Verifies that the kernel's AF_UNIX implementation supports the Linux
 * abstract namespace (sun_path[0] == '\0'):
 *   - bind() an abstract name, listen(), accept()
 *   - connect() to the same abstract name from a second socket
 *   - getpeername() on the accepted socket returns the client's abstract name
 *   - a filesystem-path socket with the same name does not collide with the
 *     abstract socket
 *
 * Prints ABSTRACT_UNIX_PASS on success, ABSTRACT_UNIX_FAIL:<reason> on failure.
 * Exit code 0 on success, 1 on failure.
 */
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <stddef.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#define ABSTRACT_NAME "dragos_abstract_test"
#define FS_PATH "/tmp/dragos_abstract_fs_test"

static int fail(const char *reason) {
    printf("ABSTRACT_UNIX_FAIL:%s\n", reason);
    return 1;
}

int main(void) {
    /* 1. Server binds an abstract name and listens. */
    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (srv < 0) return fail("server socket");

    struct sockaddr_un saddr;
    memset(&saddr, 0, sizeof(saddr));
    saddr.sun_family = AF_UNIX;
    saddr.sun_path[0] = '\0';
    size_t nlen = strlen(ABSTRACT_NAME);
    memcpy(saddr.sun_path + 1, ABSTRACT_NAME, nlen);
    socklen_t slen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + nlen);

    if (bind(srv, (struct sockaddr *)&saddr, slen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:bind_abstract errno=%d\n", errno);
        return 1;
    }
    if (listen(srv, 4) < 0) {
        printf("ABSTRACT_UNIX_FAIL:listen errno=%d\n", errno);
        return 1;
    }

    /* 2. Client binds its own abstract name, then connects to the server's. */
    int cli = socket(AF_UNIX, SOCK_STREAM, 0);
    if (cli < 0) return fail("client socket");

    struct sockaddr_un caddr;
    memset(&caddr, 0, sizeof(caddr));
    caddr.sun_family = AF_UNIX;
    caddr.sun_path[0] = '\0';
    const char *cname = "dragos_abstract_client";
    size_t clen = strlen(cname);
    memcpy(caddr.sun_path + 1, cname, clen);
    socklen_t clen_total = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + clen);

    if (bind(cli, (struct sockaddr *)&caddr, clen_total) < 0) {
        printf("ABSTRACT_UNIX_FAIL:client_bind errno=%d\n", errno);
        return 1;
    }
    if (connect(cli, (struct sockaddr *)&saddr, slen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:connect errno=%d\n", errno);
        return 1;
    }

    /* 3. Server accepts. */
    int acc = accept(srv, NULL, NULL);
    if (acc < 0) {
        printf("ABSTRACT_UNIX_FAIL:accept errno=%d\n", errno);
        return 1;
    }

    /* 4. getpeername on the accepted socket must return the client's abstract name. */
    struct sockaddr_un paddr;
    socklen_t plen = sizeof(paddr);
    memset(&paddr, 0, sizeof(paddr));
    if (getpeername(acc, (struct sockaddr *)&paddr, &plen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:getpeername errno=%d\n", errno);
        return 1;
    }
    if (paddr.sun_family != AF_UNIX) {
        printf("ABSTRACT_UNIX_FAIL:getpeername family=%d\n", paddr.sun_family);
        return 1;
    }
    if (paddr.sun_path[0] != '\0') {
        printf("ABSTRACT_UNIX_FAIL:getpeername not abstract\n");
        return 1;
    }
    size_t plen_name = plen > (offsetof(struct sockaddr_un, sun_path) + 1)
        ? (size_t)(plen - (offsetof(struct sockaddr_un, sun_path) + 1)) : 0;
    if (plen_name != clen || memcmp(paddr.sun_path + 1, cname, clen) != 0) {
        printf("ABSTRACT_UNIX_FAIL:getpeername name mismatch\n");
        return 1;
    }

    /* 5. getpeername on the client must return the server's abstract name. */
    struct sockaddr_un cpeer;
    socklen_t cplen = sizeof(cpeer);
    memset(&cpeer, 0, sizeof(cpeer));
    if (getpeername(cli, (struct sockaddr *)&cpeer, &cplen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:client_getpeername errno=%d\n", errno);
        return 1;
    }
    if (cpeer.sun_family != AF_UNIX || cpeer.sun_path[0] != '\0') {
        printf("ABSTRACT_UNIX_FAIL:client_getpeername not abstract\n");
        return 1;
    }
    size_t cpeer_name = cplen > (offsetof(struct sockaddr_un, sun_path) + 1)
        ? (size_t)(cplen - (offsetof(struct sockaddr_un, sun_path) + 1)) : 0;
    if (cpeer_name != nlen || memcmp(cpeer.sun_path + 1, ABSTRACT_NAME, nlen) != 0) {
        printf("ABSTRACT_UNIX_FAIL:client_getpeername name mismatch\n");
        return 1;
    }

    /* 6. A filesystem-path socket with the same name must NOT collide. */
    int fsrv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fsrv < 0) return fail("fs server socket");
    struct sockaddr_un fsaddr;
    memset(&fsaddr, 0, sizeof(fsaddr));
    fsaddr.sun_family = AF_UNIX;
    strncpy(fsaddr.sun_path, FS_PATH, sizeof(fsaddr.sun_path) - 1);
    socklen_t fslen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(FS_PATH) + 1);
    unlink(FS_PATH);
    if (bind(fsrv, (struct sockaddr *)&fsaddr, fslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:fs_bind errno=%d\n", errno);
        return 1;
    }
    if (listen(fsrv, 4) < 0) {
        printf("ABSTRACT_UNIX_FAIL:fs_listen errno=%d\n", errno);
        return 1;
    }

    /* Connecting to the abstract name must still reach the abstract server,
     * not the filesystem socket. */
    int cli2 = socket(AF_UNIX, SOCK_STREAM, 0);
    if (cli2 < 0) return fail("client2 socket");
    if (connect(cli2, (struct sockaddr *)&saddr, slen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:connect2 errno=%d\n", errno);
        return 1;
    }

    /* The abstract server should accept client2. */
    int acc2 = accept(srv, NULL, NULL);
    if (acc2 < 0) {
        printf("ABSTRACT_UNIX_FAIL:accept2 errno=%d\n", errno);
        return 1;
    }

    /* The filesystem listener must NOT have a pending connection. */
    struct pollfd pfd = { .fd = fsrv, .events = POLLIN };
    if (poll(&pfd, 1, 100) > 0) {
        int acc3 = accept(fsrv, NULL, NULL);
        if (acc3 >= 0) {
            printf("ABSTRACT_UNIX_FAIL:fs_listener_accepted\n");
            return 1;
        }
    }

    /* 7. getsockname on the abstract server returns the abstract name. */
    struct sockaddr_un gaddr;
    socklen_t glen = sizeof(gaddr);
    memset(&gaddr, 0, sizeof(gaddr));
    if (getsockname(srv, (struct sockaddr *)&gaddr, &glen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:getsockname errno=%d\n", errno);
        return 1;
    }
    if (gaddr.sun_family != AF_UNIX || gaddr.sun_path[0] != '\0') {
        printf("ABSTRACT_UNIX_FAIL:getsockname not abstract\n");
        return 1;
    }
    size_t gname = glen > (offsetof(struct sockaddr_un, sun_path) + 1)
        ? (size_t)(glen - (offsetof(struct sockaddr_un, sun_path) + 1)) : 0;
    if (gname != nlen || memcmp(gaddr.sun_path + 1, ABSTRACT_NAME, nlen) != 0) {
        printf("ABSTRACT_UNIX_FAIL:getsockname name mismatch\n");
        return 1;
    }

    close(acc);
    close(acc2);
    close(cli);
    close(cli2);
    close(srv);
    close(fsrv);
    unlink(FS_PATH);
    printf("ABSTRACT_UNIX_PASS\n");
    return 0;
}
