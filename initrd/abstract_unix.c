/* abstract_unix.c — AF_UNIX abstract-namespace probe.
 *
 * Verifies that the kernel's AF_UNIX implementation supports the Linux
 * abstract namespace (sun_path[0] == '\0'):
 *   - bind() an abstract name, listen(), accept()
 *   - connect() to the same abstract name from a second socket
 *   - getpeername() on the accepted socket returns the client's abstract name
 *   - getsockname() on both sides round-trips with addrlen = 2 + 1 + namelen
 *   - a filesystem path with the same leaf name does NOT collide with an
 *     abstract name
 *   - embedded NUL bytes in abstract names are preserved
 *   - len == 2 (unnamed) binds report addrlen = 2
 *   - connect() to a non-existent abstract socket returns ECONNREFUSED
 *   - duplicate abstract bind returns EADDRINUSE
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
#define COLLIDE_NAME "collide_test"
#define COLLIDE_FS_PATH "/tmp/collide_test"
#define EMBED_NAME "ab\0cd"
#define EMBED_LEN 5  /* bytes after the leading NUL: a b \0 c d */
/* The client must bind its OWN embedded-NUL abstract name: getpeername() on
 * the accepted socket reports the client's address, not the listener's, and
 * binding the listener's name again is (correctly) EADDRINUSE. */
#define EMBED_CLIENT_NAME "wx\0yz"
#define EMBED_CLIENT_LEN 5

static int fail(const char *reason) {
    printf("ABSTRACT_UNIX_FAIL:%s\n", reason);
    return 1;
}

/* Helper: check an abstract sockaddr's sun_path holds name[0..nlen) with a
 * leading NUL and report the name length as plen - (offsetof + 1). */
static int check_abstract(const struct sockaddr_un *addr, socklen_t plen,
                          const char *name, size_t nlen, const char *which) {
    if (addr->sun_family != AF_UNIX) {
        printf("ABSTRACT_UNIX_FAIL:%s family=%d\n", which, addr->sun_family);
        return 1;
    }
    if (addr->sun_path[0] != '\0') {
        printf("ABSTRACT_UNIX_FAIL:%s not abstract\n", which);
        return 1;
    }
    size_t name_off = offsetof(struct sockaddr_un, sun_path) + 1;
    size_t got = plen > name_off ? (size_t)(plen - name_off) : 0;
    if (got != nlen || memcmp(addr->sun_path + 1, name, nlen) != 0) {
        printf("ABSTRACT_UNIX_FAIL:%s name mismatch (got=%zu want=%zu)\n",
               which, got, nlen);
        return 1;
    }
    return 0;
}

int main(void) {
    /* ------------------------------------------------------------------
     * Case (1)+(2): abstract bind + listen + connect + getpeername/
     * getsockname round-trip with addrlen = 2 + 1 + namelen.
     * ------------------------------------------------------------------ */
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

    int acc = accept(srv, NULL, NULL);
    if (acc < 0) {
        printf("ABSTRACT_UNIX_FAIL:accept errno=%d\n", errno);
        return 1;
    }

    /* getpeername on accepted socket -> client's abstract name. */
    struct sockaddr_un paddr;
    socklen_t plen = sizeof(paddr);
    memset(&paddr, 0, sizeof(paddr));
    if (getpeername(acc, (struct sockaddr *)&paddr, &plen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:getpeername errno=%d\n", errno);
        return 1;
    }
    if (check_abstract(&paddr, plen, cname, clen, "getpeername") != 0) return 1;

    /* getsockname on accepted socket -> listener's abstract name (the server's
     * local address), not the client's. addrlen = 2 + 1 + namelen. */
    struct sockaddr_un apeer;
    socklen_t aplen = sizeof(apeer);
    memset(&apeer, 0, sizeof(apeer));
    if (getsockname(acc, (struct sockaddr *)&apeer, &aplen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:acc_getsockname errno=%d\n", errno);
        return 1;
    }
    if (check_abstract(&apeer, aplen, ABSTRACT_NAME, nlen, "acc_getsockname") != 0) return 1;

    /* getpeername on client -> server's abstract name. */
    struct sockaddr_un cpeer;
    socklen_t cplen = sizeof(cpeer);
    memset(&cpeer, 0, sizeof(cpeer));
    if (getpeername(cli, (struct sockaddr *)&cpeer, &cplen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:client_getpeername errno=%d\n", errno);
        return 1;
    }
    if (check_abstract(&cpeer, cplen, ABSTRACT_NAME, nlen, "client_getpeername") != 0) return 1;

    /* getsockname on server -> server's abstract name. */
    struct sockaddr_un gaddr;
    socklen_t glen = sizeof(gaddr);
    memset(&gaddr, 0, sizeof(gaddr));
    if (getsockname(srv, (struct sockaddr *)&gaddr, &glen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:getsockname errno=%d\n", errno);
        return 1;
    }
    if (check_abstract(&gaddr, glen, ABSTRACT_NAME, nlen, "getsockname") != 0) return 1;

    close(acc);
    close(cli);
    close(srv);

    /* ------------------------------------------------------------------
     * Case (3): filesystem-path sockets unchanged (bind/listen/connect).
     * ------------------------------------------------------------------ */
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

    int fscli = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fscli < 0) return fail("fs client socket");
    if (connect(fscli, (struct sockaddr *)&fsaddr, fslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:fs_connect errno=%d\n", errno);
        return 1;
    }
    int facc = accept(fsrv, NULL, NULL);
    if (facc < 0) {
        printf("ABSTRACT_UNIX_FAIL:fs_accept errno=%d\n", errno);
        return 1;
    }

    /* getsockname on the fs listener must be a filesystem path (not abstract). */
    struct sockaddr_un fgs;
    socklen_t fgslen = sizeof(fgs);
    memset(&fgs, 0, sizeof(fgs));
    if (getsockname(fsrv, (struct sockaddr *)&fgs, &fgslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:fs_getsockname errno=%d\n", errno);
        return 1;
    }
    if (fgs.sun_family != AF_UNIX || fgs.sun_path[0] == '\0') {
        printf("ABSTRACT_UNIX_FAIL:fs_getsockname not a path\n");
        return 1;
    }

    close(facc);
    close(fscli);
    close(fsrv);
    unlink(FS_PATH);

    /* ------------------------------------------------------------------
     * Case (4): same-leaf non-collision. Bind abstract "collide_test" AND
     * filesystem path "/tmp/collide_test" (identical leaf) simultaneously.
     * Both binds must succeed. Connecting to the abstract name must reach
     * the abstract listener, not the fs listener.
     * ------------------------------------------------------------------ */
    int abs_srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (abs_srv < 0) return fail("abs collide server socket");
    struct sockaddr_un absaddr;
    memset(&absaddr, 0, sizeof(absaddr));
    absaddr.sun_family = AF_UNIX;
    absaddr.sun_path[0] = '\0';
    size_t collen = strlen(COLLIDE_NAME);
    memcpy(absaddr.sun_path + 1, COLLIDE_NAME, collen);
    socklen_t abslen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + collen);
    if (bind(abs_srv, (struct sockaddr *)&absaddr, abslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:collide_abstract_bind errno=%d\n", errno);
        return 1;
    }
    if (listen(abs_srv, 4) < 0) {
        printf("ABSTRACT_UNIX_FAIL:collide_abstract_listen errno=%d\n", errno);
        return 1;
    }

    int fs_srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fs_srv < 0) return fail("fs collide server socket");
    struct sockaddr_un collide_fs;
    memset(&collide_fs, 0, sizeof(collide_fs));
    collide_fs.sun_family = AF_UNIX;
    strncpy(collide_fs.sun_path, COLLIDE_FS_PATH, sizeof(collide_fs.sun_path) - 1);
    socklen_t collide_fslen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(COLLIDE_FS_PATH) + 1);
    unlink(COLLIDE_FS_PATH);
    if (bind(fs_srv, (struct sockaddr *)&collide_fs, collide_fslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:collide_fs_bind errno=%d\n", errno);
        return 1;
    }
    if (listen(fs_srv, 4) < 0) {
        printf("ABSTRACT_UNIX_FAIL:collide_fs_listen errno=%d\n", errno);
        return 1;
    }

    /* Connecting to the abstract name must reach the abstract listener. */
    int collide_cli = socket(AF_UNIX, SOCK_STREAM, 0);
    if (collide_cli < 0) return fail("collide client socket");
    if (connect(collide_cli, (struct sockaddr *)&absaddr, abslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:collide_connect errno=%d\n", errno);
        return 1;
    }
    int collide_acc = accept(abs_srv, NULL, NULL);
    if (collide_acc < 0) {
        printf("ABSTRACT_UNIX_FAIL:collide_accept errno=%d\n", errno);
        return 1;
    }

    /* The fs listener must NOT have a pending connection. */
    struct pollfd pfd = { .fd = fs_srv, .events = POLLIN };
    if (poll(&pfd, 1, 100) > 0) {
        int acc3 = accept(fs_srv, NULL, NULL);
        if (acc3 >= 0) {
            printf("ABSTRACT_UNIX_FAIL:collide_fs_listener_accepted\n");
            return 1;
        }
    }

    close(collide_acc);
    close(collide_cli);
    close(abs_srv);
    close(fs_srv);
    unlink(COLLIDE_FS_PATH);

    /* ------------------------------------------------------------------
     * Case (5): embedded NUL byte in abstract name "ab\0cd" (5 name bytes
     * after the leading NUL). Connect with the exact byte length and
     * round-trip via getpeername/getsockname.
     * ------------------------------------------------------------------ */
    int emb_srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (emb_srv < 0) return fail("embed server socket");
    struct sockaddr_un embaddr;
    memset(&embaddr, 0, sizeof(embaddr));
    embaddr.sun_family = AF_UNIX;
    embaddr.sun_path[0] = '\0';
    memcpy(embaddr.sun_path + 1, EMBED_NAME, EMBED_LEN);
    socklen_t embslen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + EMBED_LEN);
    if (bind(emb_srv, (struct sockaddr *)&embaddr, embslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_bind errno=%d\n", errno);
        return 1;
    }
    if (listen(emb_srv, 4) < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_listen errno=%d\n", errno);
        return 1;
    }

    int emb_cli = socket(AF_UNIX, SOCK_STREAM, 0);
    if (emb_cli < 0) return fail("embed client socket");
    /* Bind a DIFFERENT embedded-NUL name. Binding EMBED_NAME would collide
     * with the listener (EADDRINUSE, covered by case 8); binding our own
     * name gives getpeername(emb_acc) a well-defined peer to round-trip. */
    struct sockaddr_un embcaddr;
    memset(&embcaddr, 0, sizeof(embcaddr));
    embcaddr.sun_family = AF_UNIX;
    embcaddr.sun_path[0] = '\0';
    memcpy(embcaddr.sun_path + 1, EMBED_CLIENT_NAME, EMBED_CLIENT_LEN);
    socklen_t embclen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + EMBED_CLIENT_LEN);
    if (bind(emb_cli, (struct sockaddr *)&embcaddr, embclen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_client_bind errno=%d\n", errno);
        return 1;
    }
    if (connect(emb_cli, (struct sockaddr *)&embaddr, embslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_connect errno=%d\n", errno);
        return 1;
    }
    int emb_acc = accept(emb_srv, NULL, NULL);
    if (emb_acc < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_accept errno=%d\n", errno);
        return 1;
    }

    struct sockaddr_un embp;
    socklen_t embplen = sizeof(embp);
    memset(&embp, 0, sizeof(embp));
    if (getpeername(emb_acc, (struct sockaddr *)&embp, &embplen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_getpeername errno=%d\n", errno);
        return 1;
    }
    if (check_abstract(&embp, embplen, EMBED_CLIENT_NAME, EMBED_CLIENT_LEN, "embed_getpeername") != 0) return 1;

    struct sockaddr_un embg;
    socklen_t embglen = sizeof(embg);
    memset(&embg, 0, sizeof(embg));
    if (getsockname(emb_srv, (struct sockaddr *)&embg, &embglen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:embed_getsockname errno=%d\n", errno);
        return 1;
    }
    if (check_abstract(&embg, embglen, EMBED_NAME, EMBED_LEN, "embed_getsockname") != 0) return 1;

    close(emb_acc);
    close(emb_cli);
    close(emb_srv);

    /* ------------------------------------------------------------------
     * Case (6): len == 2 unnamed case. bind() with addrlen == sizeof(sa_family_t)
     * == 2; getsockname must return addrlen == 2 (unnamed).
     * ------------------------------------------------------------------ */
    int un_srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (un_srv < 0) return fail("unnamed server socket");
    struct sockaddr_un unaddr;
    memset(&unaddr, 0, sizeof(unaddr));
    unaddr.sun_family = AF_UNIX;
    if (bind(un_srv, (struct sockaddr *)&unaddr, (socklen_t)sizeof(sa_family_t)) < 0) {
        printf("ABSTRACT_UNIX_FAIL:unnamed_bind errno=%d\n", errno);
        return 1;
    }
    struct sockaddr_un ungs;
    socklen_t ungslen = sizeof(ungs);
    memset(&ungs, 0, sizeof(ungs));
    if (getsockname(un_srv, (struct sockaddr *)&ungs, &ungslen) < 0) {
        printf("ABSTRACT_UNIX_FAIL:unnamed_getsockname errno=%d\n", errno);
        return 1;
    }
    if (ungs.sun_family != AF_UNIX || ungslen != (socklen_t)sizeof(sa_family_t)) {
        printf("ABSTRACT_UNIX_FAIL:unnamed_getsockname family=%d len=%zu want=%zu\n",
               ungs.sun_family, (size_t)ungslen, sizeof(sa_family_t));
        return 1;
    }
    close(un_srv);

    /* ------------------------------------------------------------------
     * Case (7): connect() to a non-existent abstract socket -> ECONNREFUSED.
     * ------------------------------------------------------------------ */
    int nx_cli = socket(AF_UNIX, SOCK_STREAM, 0);
    if (nx_cli < 0) return fail("nonexistent client socket");
    struct sockaddr_un nxaddr;
    memset(&nxaddr, 0, sizeof(nxaddr));
    nxaddr.sun_family = AF_UNIX;
    nxaddr.sun_path[0] = '\0';
    const char *nxname = "does_not_exist_abstract";
    size_t nxlen = strlen(nxname);
    memcpy(nxaddr.sun_path + 1, nxname, nxlen);
    socklen_t nxslen = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + nxlen);
    if (connect(nx_cli, (struct sockaddr *)&nxaddr, nxslen) >= 0) {
        printf("ABSTRACT_UNIX_FAIL:nonexistent_connect_succeeded\n");
        return 1;
    }
    if (errno != ECONNREFUSED) {
        printf("ABSTRACT_UNIX_FAIL:nonexistent_connect errno=%d want=%d\n",
               errno, ECONNREFUSED);
        return 1;
    }
    close(nx_cli);

    /* ------------------------------------------------------------------
     * Case (8): duplicate abstract bind -> EADDRINUSE.
     * ------------------------------------------------------------------ */
    int dup1 = socket(AF_UNIX, SOCK_STREAM, 0);
    if (dup1 < 0) return fail("dup socket 1");
    struct sockaddr_un dupaddr;
    memset(&dupaddr, 0, sizeof(dupaddr));
    dupaddr.sun_family = AF_UNIX;
    dupaddr.sun_path[0] = '\0';
    const char *dupname = "dup_abstract_bind";
    size_t duplen = strlen(dupname);
    memcpy(dupaddr.sun_path + 1, dupname, duplen);
    socklen_t duplen_total = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + duplen);
    if (bind(dup1, (struct sockaddr *)&dupaddr, duplen_total) < 0) {
        printf("ABSTRACT_UNIX_FAIL:dup_bind1 errno=%d\n", errno);
        return 1;
    }
    int dup2 = socket(AF_UNIX, SOCK_STREAM, 0);
    if (dup2 < 0) return fail("dup socket 2");
    if (bind(dup2, (struct sockaddr *)&dupaddr, duplen_total) >= 0) {
        printf("ABSTRACT_UNIX_FAIL:dup_bind2_succeeded\n");
        return 1;
    }
    if (errno != EADDRINUSE) {
        printf("ABSTRACT_UNIX_FAIL:dup_bind2 errno=%d want=%d\n",
               errno, EADDRINUSE);
        return 1;
    }
    close(dup1);
    close(dup2);

    printf("ABSTRACT_UNIX_PASS\n");
    return 0;
}
