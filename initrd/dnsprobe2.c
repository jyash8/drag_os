#define _GNU_SOURCE
/* dnsprobe2: discriminate musl/glibc getaddrinfo failure modes.
 * Step 1: connected UDP + poll (what getaddrinfo does internally).
 * Step 2: getaddrinfo AF_UNSPEC (wrapper/FF path).
 * Step 3: getaddrinfo AF_INET only. */
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>
#include <netdb.h>
#include <poll.h>
#include <ifaddrs.h>
#include <time.h>
#include <fcntl.h>
#include <sys/file.h>
#include <sys/wait.h>
#include <sys/syscall.h>
#include <dirent.h>
#include <linux/netlink.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <arpa/inet.h>

static const unsigned char q[] = {
    0xab,0xcd, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
    7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1};

int main(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) { printf("DNS2_SOCKET_FAIL errno=%d\n", errno); return 1; }
    struct sockaddr_in sa = {0};
    sa.sin_family = AF_INET; sa.sin_port = htons(53);
    inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        printf("DNS2_CONNECT_FAIL errno=%d\n", errno); return 1;
    }
    ssize_t sn = send(fd, q, sizeof(q), 0);
    printf("DNS2_SEND len=%zd errno=%d\n", sn, errno); fflush(stdout);
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    int pr = poll(&pfd, 1, 5000);
    printf("DNS2_POLL r=%d revents=0x%x errno=%d\n", pr, pfd.revents, errno);
    fflush(stdout);
    if (pr > 0 && (pfd.revents & POLLIN)) {
        unsigned char resp[512];
        ssize_t rn = recv(fd, resp, sizeof(resp), 0);
        printf("DNS2_RECV len=%zd txid=%02x%02x\n", rn,
               rn > 1 ? resp[0] : 0, rn > 1 ? resp[1] : 0);
        if (rn >= 12 && resp[0] == 0xab && resp[1] == 0xcd)
            printf("DNS2_POLL_OK\n");
    }
    fflush(stdout);
    close(fd);
    for (int fam = 0; fam < 6; fam++) {
        struct addrinfo hints = {0}, *res = NULL;
        const char *fname = "?";
        struct timespec t0, t1;
        switch (fam) {
            case 0: hints.ai_family = AF_UNSPEC; hints.ai_socktype = SOCK_STREAM; fname = "UNSPEC+STREAM"; break;
            case 1: hints.ai_family = AF_INET; hints.ai_socktype = SOCK_STREAM; fname = "INET+STREAM"; break;
            case 2: hints.ai_family = AF_UNSPEC; hints.ai_socktype = SOCK_DGRAM; fname = "UNSPEC+DGRAM"; break;
            case 3: hints.ai_family = AF_UNSPEC; hints.ai_socktype = 0; fname = "UNSPEC+TYPE0"; break;
            case 4: hints.ai_family = AF_UNSPEC; hints.ai_socktype = SOCK_STREAM; hints.ai_flags = 0x8 /*AI_V4MAPPED*/; fname = "UNSPEC+V4MAPPED"; break;
            default: hints.ai_family = AF_INET6; hints.ai_socktype = SOCK_STREAM; fname = "INET6+STREAM"; break;
        }
        clock_gettime(CLOCK_MONOTONIC, &t0);
        int gai = getaddrinfo("example.com", "443", &hints, &res);
        clock_gettime(CLOCK_MONOTONIC, &t1);
        long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
        printf("DNS2_GAI fam=%s gai=%d %s elapsed_ms=%ld\n", fname,
               gai, gai_strerror(gai), ms);
        if (gai == 0 && res) {
            char ip[64] = "?";
            if (res->ai_family == AF_INET)
                inet_ntop(AF_INET, &((struct sockaddr_in *)res->ai_addr)->sin_addr, ip, sizeof(ip));
            else if (res->ai_family == AF_INET6)
                inet_ntop(AF_INET6, &((struct sockaddr_in6 *)res->ai_addr)->sin6_addr, ip, sizeof(ip));
            printf("DNS2_GAI_OK fam=%d ip=%s\n", res->ai_family, ip);
            freeaddrinfo(res);
        }
        fflush(stdout);
    }
    /* sendmsg + recvmsg on connected UDP (glibc res_send shape). */
    {
        int s = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in sa = {0};
        sa.sin_family = AF_INET; sa.sin_port = htons(53);
        inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
        connect(s, (struct sockaddr *)&sa, sizeof(sa));
        unsigned char qq[29] = {
            0x12,0x36, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,1, 0,1};
        struct iovec iov = {.iov_base = qq, .iov_len = sizeof(qq)};
        struct msghdr msg = {0};
        msg.msg_iov = &iov; msg.msg_iovlen = 1;
        ssize_t sn = sendmsg(s, &msg, 0);
        printf("DNS2_SENDMSG len=%zd errno=%d\n", sn, errno); fflush(stdout);
        struct pollfd p = {.fd = s, .events = POLLIN};
        int pr = poll(&p, 1, 5000);
        unsigned char resp[512];
        struct iovec riov = {.iov_base = resp, .iov_len = sizeof(resp)};
        struct msghdr rmsg = {0};
        char ctrl[64];
        rmsg.msg_iov = &riov; rmsg.msg_iovlen = 1;
        rmsg.msg_control = ctrl; rmsg.msg_controllen = sizeof(ctrl);
        ssize_t rn = pr > 0 ? recvmsg(s, &rmsg, 0) : -1;
        printf("DNS2_RECVMSG poll=%d len=%zd errno=%d namelen=%u txid=%02x%02x\n",
               pr, rn, errno, (unsigned)rmsg.msg_namelen,
               rn > 1 ? resp[0] : 0, rn > 1 ? resp[1] : 0);
        fflush(stdout);
        close(s);
    }
    /* Netlink dump isolation: raw RTM_GETADDR dump + getifaddrs. */
    {
        int s = socket(AF_NETLINK, SOCK_RAW, 0);
        if (s < 0) { printf("DNS2_NL_SOCKET_FAIL errno=%d\n", errno); }
        else {
            struct { struct nlmsghdr h; unsigned char fam; } req = {0};
            req.h.nlmsg_len = sizeof(req);
            req.h.nlmsg_type = 22; /* RTM_GETADDR */
            req.h.nlmsg_flags = 0x301; /* REQUEST|ROOT|MATCH */
            req.h.nlmsg_seq = 42;
            req.fam = 0;
            ssize_t sn = send(s, &req, sizeof(req), 0);
            printf("DNS2_NL_SEND len=%zd errno=%d\n", sn, errno);
            fflush(stdout);
            int msgs = 0, done = 0;
            for (int iter = 0; iter < 8 && !done; iter++) {
                struct pollfd p = {.fd = s, .events = POLLIN};
                int pr = poll(&p, 1, 3000);
                printf("DNS2_NL_POLL r=%d revents=0x%x\n", pr, p.revents);
                fflush(stdout);
                if (pr <= 0) break;
                unsigned char buf[4096];
                ssize_t rn = recv(s, buf, sizeof(buf), 0);
                printf("DNS2_NL_RECV len=%zd errno=%d\n", rn, errno);
                fflush(stdout);
                if (rn < 16) break;
                for (ssize_t off = 0; off + 16 <= rn; ) {
                    unsigned ml = *(unsigned*)(buf + off);
                    unsigned short mt = *(unsigned short*)(buf + off + 4);
                    unsigned ms = *(unsigned*)(buf + off + 8);
                    unsigned mp = *(unsigned*)(buf + off + 12);
                    printf("DNS2_NL_MSG len=%u type=%u seq=%u pid=%u\n", ml, mt, ms, mp);
                    msgs++;
                    if (mt == 3) done = 1;
                    if (ml == 0) break;
                    off += (ml + 3) & ~3u;
                }
                fflush(stdout);
            }
            printf("DNS2_NL_DONE msgs=%d done=%d\n", msgs, done);
            close(s);
        }
        fflush(stdout);
    }
    {
        struct ifaddrs *ifa = NULL;
        int rc = getifaddrs(&ifa);
        printf("DNS2_GIFADDRS rc=%d errno=%d\n", rc, errno);
        for (struct ifaddrs *p = ifa; p; p = p->ifa_next) {
            char ip[64] = "?";
            if (p->ifa_addr && p->ifa_addr->sa_family == AF_INET)
                inet_ntop(AF_INET, &((struct sockaddr_in *)p->ifa_addr)->sin_addr, ip, sizeof(ip));
            printf("DNS2_IF %s fam=%d ip=%s flags=0x%x\n", p->ifa_name,
                   p->ifa_addr ? p->ifa_addr->sa_family : -1, ip, p->ifa_flags);
        }
        if (ifa) freeifaddrs(ifa);
        fflush(stdout);
    }
    /* AAAA raw query over IPv4 transport + AF_INET6 getaddrinfo. */
    {
        static const unsigned char q6[] = {
            0x12,0x35, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
            7,'e','x','a','m','p','l','e', 3,'c','o','m', 0, 0,28, 0,1};
        int s = socket(AF_INET, SOCK_DGRAM, 0);
        struct timeval tv = {.tv_sec = 5, .tv_usec = 0};
        setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        struct sockaddr_in sa = {0};
        sa.sin_family = AF_INET; sa.sin_port = htons(53);
        inet_pton(AF_INET, "10.0.2.3", &sa.sin_addr);
        ssize_t sn = sendto(s, q6, sizeof(q6), 0, (struct sockaddr *)&sa, sizeof(sa));
        unsigned char resp[1024];
        ssize_t rn = sn > 0 ? recv(s, resp, sizeof(resp), 0) : -1;
        printf("DNS2_AAAA_SEND len=%zd RECV len=%zd errno=%d\n", sn, rn, errno);
        fflush(stdout);
        if (rn >= 12)
            printf("DNS2_AAAA_RCODE=%d AN=%d\n", resp[3] & 0xF,
                   (resp[6] << 8) | resp[7]);
        fflush(stdout);
        close(s);
        struct addrinfo hints = {0}, *res = NULL;
        hints.ai_family = AF_INET6;
        hints.ai_socktype = SOCK_STREAM;
        int gai = getaddrinfo("example.com", "443", &hints, &res);
        printf("DNS2_GAI6 gai=%d %s\n", gai, gai_strerror(gai));
        fflush(stdout);
    }
    /* Raw RTM_GETROUTE single + dump-flag variants. */
    for (int variant = 0; variant < 2; variant++) {
        int s = socket(AF_NETLINK, SOCK_RAW, 0);
        if (s < 0) { printf("DNS2_RT_SOCKET_FAIL errno=%d\n", errno); continue; }
        struct { struct nlmsghdr h; unsigned char rtmsg[12]; unsigned char attrs[16]; } req = {0};
        req.h.nlmsg_len = sizeof(req);
        req.h.nlmsg_type = 26; /* RTM_GETROUTE */
        req.h.nlmsg_flags = variant == 0 ? 0x1 : 0x301;
        req.h.nlmsg_seq = variant == 0 ? 77 : 78;
        req.rtmsg[0] = 2; /* AF_INET */
        /* RTA_DST 8.8.8.8 */
        unsigned short alen = 8;
        memcpy(req.attrs, &alen, 2);
        unsigned short atype = 1;
        memcpy(req.attrs + 2, &atype, 2);
        req.attrs[4] = 8; req.attrs[5] = 8; req.attrs[6] = 8; req.attrs[7] = 8;
        ssize_t sn = send(s, &req, sizeof(req), 0);
        struct pollfd p = {.fd = s, .events = POLLIN};
        int pr = poll(&p, 1, 3000);
        printf("DNS2_RT var=%d SEND len=%zd POLL r=%d rev=0x%x errno=%d\n",
               variant, sn, pr, p.revents, errno);
        fflush(stdout);
        if (pr > 0) {
            unsigned char buf[4096];
            ssize_t rn = recv(s, buf, sizeof(buf), 0);
            printf("DNS2_RT_RECV len=%zd\n", rn);
            for (ssize_t off = 0; off + 16 <= rn; ) {
                unsigned ml = *(unsigned*)(buf + off);
                unsigned short mt = *(unsigned short*)(buf + off + 4);
                printf("DNS2_RT_MSG len=%u type=%u\n", ml, mt);
                if (ml == 0) break;
                off += (ml + 3) & ~3u;
            }
        }
        fflush(stdout);
        close(s);
    }
    /* GETADDR dump with rtgenmsg family=AF_INET6 (glibc __check_pf shape). */
    {
        int s = socket(AF_NETLINK, SOCK_RAW, 0);
        struct sockaddr_nl sa = {0};
        sa.nl_family = AF_NETLINK;
        int br = bind(s, (struct sockaddr *)&sa, sizeof(sa));
        struct { struct nlmsghdr h; unsigned char fam; unsigned char pad[3]; } req = {0};
        req.h.nlmsg_len = sizeof(req);
        req.h.nlmsg_type = 22;
        req.h.nlmsg_flags = 0x301;
        req.h.nlmsg_seq = 4242;
        req.fam = 10; /* AF_INET6 */
        struct iovec iov = {.iov_base = &req, .iov_len = sizeof(req)};
        struct msghdr msg = {0};
        msg.msg_name = &sa; msg.msg_namelen = sizeof(sa);
        msg.msg_iov = &iov; msg.msg_iovlen = 1;
        ssize_t sn = sendmsg(s, &msg, 0);
        printf("DNS2_NL6 bind=%d SEND len=%zd errno=%d\n", br, sn, errno);
        fflush(stdout);
        for (int iter = 0; iter < 4; iter++) {
            struct pollfd p = {.fd = s, .events = POLLIN};
            int pr = poll(&p, 1, 2000);
            if (pr <= 0) { printf("DNS2_NL6_POLL r=%d\n", pr); break; }
            unsigned char buf[4096];
            char ctrl[256];
            struct iovec iov2 = {.iov_base = buf, .iov_len = sizeof(buf)};
            struct msghdr m2 = {0};
            struct sockaddr_nl from = {0};
            m2.msg_name = &from; m2.msg_namelen = sizeof(from);
            m2.msg_iov = &iov2; m2.msg_iovlen = 1;
            m2.msg_control = ctrl; m2.msg_controllen = sizeof(ctrl);
            ssize_t rn = recvmsg(s, &m2, 0);
            printf("DNS2_NL6_RECV len=%zd from_pid=%u\n", rn, from.nl_pid);
            for (ssize_t off = 0; rn > 0 && off + 16 <= rn; ) {
                unsigned ml = *(unsigned*)(buf + off);
                unsigned short mt = *(unsigned short*)(buf + off + 4);
                unsigned char fam = ml >= 17 ? buf[off + 16] : 99;
                printf("DNS2_NL6_MSG len=%u type=%u ifam=%u\n", ml, mt, fam);
                fflush(stdout);
                if (ml == 0 || mt == 3) break;
                off += (ml + 3) & ~3u;
            }
            fflush(stdout);
        }
        close(s);
    }
    /* Forkserver pattern: socketpair + fork, child reads request,
     * parent writes, child replies, child exits 0. */
    {
        int sv[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
            printf("DNS2_SP_SOCKETPAIR_FAIL errno=%d\n", errno);
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                close(sv[0]);
                char buf[16] = {0};
                ssize_t rn = read(sv[1], buf, sizeof(buf) - 1);
                dprintf(2, "DNS2_SP_CHILD_READ len=%zd %s errno=%d\n", rn, buf, errno);
                ssize_t wn = write(sv[1], "REPLY", 5);
                dprintf(2, "DNS2_SP_CHILD_WRITE len=%zd errno=%d\n", wn, errno);
                _exit(0);
            }
            close(sv[1]);
            ssize_t wn = write(sv[0], "HELLO", 5);
            char buf[16] = {0};
            ssize_t rn = read(sv[0], buf, sizeof(buf) - 1);
            int st = 0;
            pid_t wr = waitpid(pid, &st, 0);
            printf("DNS2_SP write=%zd read=%zd %s wait=%d status=%x\n",
                   wn, rn, buf, (int)wr, st);
            fflush(stdout);
            close(sv[0]);
        }
    }
    /* Socketpair peer-close EOF: child exits at once; parent poll+read
     * must observe EOF promptly (FF forkserver-death shape). */
    {
        int sv[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
            printf("DNS2_EOF_SOCKETPAIR_FAIL errno=%d\n", errno);
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                close(sv[0]);
                close(sv[1]);
                _exit(0);
            }
            close(sv[1]);
            struct pollfd p = {.fd = sv[0], .events = POLLIN};
            int pr = poll(&p, 1, 5000);
            char b[8];
            ssize_t rn = pr > 0 ? read(sv[0], b, sizeof(b)) : -99;
            int st = 0;
            waitpid(pid, &st, 0);
            printf("DNS2_EOF poll=%d rev=0x%x read=%zd errno=%d status=%x\n",
                   pr, p.revents, rn, errno, st);
            fflush(stdout);
            close(sv[0]);
        }
    }
    /* Forkserver pattern: child dup2s its socketpair end to fd 3,
     * closes both originals, then reads/writes fd 3. */
    {
        int sv[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
            printf("DNS2_FS_SOCKETPAIR_FAIL errno=%d\n", errno);
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                close(sv[0]);
                int dr = dup2(sv[1], 3);
                if (sv[1] != 3) close(sv[1]);
                char buf[16] = {0};
                ssize_t rn = read(3, buf, sizeof(buf) - 1);
                dprintf(2, "DNS2_FS_CHILD dup2=%d read=%zd %s errno=%d\n", dr, rn, buf, errno);
                ssize_t wn = write(3, "REPLY", 5);
                dprintf(2, "DNS2_FS_CHILD_WRITE len=%zd errno=%d\n", wn, errno);
                _exit(0);
            }
            close(sv[1]);
            ssize_t wn = write(sv[0], "HELLO", 5);
            char buf[16] = {0};
            struct pollfd p = {.fd = sv[0], .events = POLLIN};
            int pr = poll(&p, 1, 5000);
            ssize_t rn = pr > 0 ? read(sv[0], buf, sizeof(buf) - 1) : -99;
            int st = 0;
            waitpid(pid, &st, 0);
            printf("DNS2_FS write=%zd poll=%d read=%zd %s status=%x\n",
                   wn, pr, rn, buf, st);
            fflush(stdout);
            close(sv[0]);
        }
    }
    /* SCM_RIGHTS fd passing over socketpair (Gecko forkserver launch). */
    {
        int sv[2], pf[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0 || pipe(pf) != 0) {
            printf("DNS2_RTS_SETUP_FAIL errno=%d\n", errno);
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                close(sv[0]);
                close(pf[1]);
                struct pollfd cp = {.fd = sv[1], .events = POLLIN};
                int cpr = poll(&cp, 1, 3000);
                dprintf(2, "DNS2_RTS_CHILD_POLL r=%d rev=0x%x errno=%d\n", cpr, cp.revents, errno);
                char buf[64];
                struct iovec riov = {.iov_base = buf, .iov_len = sizeof(buf)};
                char ctrl[CMSG_SPACE(sizeof(int))];
                struct msghdr msg = {0};
                msg.msg_iov = &riov; msg.msg_iovlen = 1;
                msg.msg_control = ctrl; msg.msg_controllen = sizeof(ctrl);
                ssize_t rn = recvmsg(sv[1], &msg, 0);
                int gotfd = -1;
                for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
                    if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
                        memcpy(&gotfd, CMSG_DATA(c), sizeof(int));
                        break;
                    }
                }
                char pbuf[8] = {0};
                ssize_t pn = gotfd >= 0 ? read(gotfd, pbuf, sizeof(pbuf) - 1) : -99;
                dprintf(2, "DNS2_RTS_CHILD recv=%zd gotfd=%d pipe_read=%zd %s errno=%d\n",
                        rn, gotfd, pn, pbuf, errno);
                _exit(0);
            }
            close(sv[1]);
            ssize_t wn = write(pf[1], "PING", 4);
            char iob = 'X';
            struct iovec wiov = {.iov_base = &iob, .iov_len = 1};
            char ctrl[CMSG_SPACE(sizeof(int))];
            struct msghdr msg = {0};
            msg.msg_iov = &wiov; msg.msg_iovlen = 1;
            msg.msg_control = ctrl; msg.msg_controllen = sizeof(ctrl);
            struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
            c->cmsg_level = SOL_SOCKET;
            c->cmsg_type = SCM_RIGHTS;
            c->cmsg_len = CMSG_LEN(sizeof(int));
            memcpy(CMSG_DATA(c), &pf[0], sizeof(int));
            ssize_t sn = sendmsg(sv[0], &msg, 0);
            printf("DNS2_RTS_SENDMSG sn=%zd errno=%d\n", sn, errno);
            close(pf[0]);
            fflush(stdout);
            int st = 0;
            waitpid(pid, &st, 0);
            printf("DNS2_RTS pipe_write=%zd sendmsg=%zd errno=%d status=%x\n",
                   wn, sn, errno, st);
            fflush(stdout);
            close(sv[0]); close(pf[0]); close(pf[1]);
        }
    }
    /* Forkserver-faithful: child dup2s control end to fd3, enumerates
     * /proc/self/fd, close_range(4..) preserving fd3, reads launch. */
    {
        int sv[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
            printf("DNS2_FX_SOCKETPAIR_FAIL errno=%d\n", errno);
        } else {
            pid_t pid = fork();
            if (pid == 0) {
                close(sv[0]);
                int dr = dup2(sv[1], 3);
                if (sv[1] != 3) close(sv[1]);
                DIR *d = opendir("/proc/self/fd");
                char list[256] = {0};
                if (d) {
                    struct dirent *de;
                    while ((de = readdir(d)) != NULL) {
                        if (de->d_name[0] >= '0' && de->d_name[0] <= '9') {
                            strncat(list, de->d_name, sizeof(list) - strlen(list) - 2);
                            strncat(list, ",", sizeof(list) - strlen(list) - 1);
                        }
                    }
                    closedir(d);
                }
                long cr = syscall(SYS_close_range, 4u, ~0u, 0);
                int cr_errno = errno;
                struct pollfd p = {.fd = 3, .events = POLLIN};
                int pr = poll(&p, 1, 5000);
                char buf[16] = {0};
                ssize_t rn = pr > 0 ? read(3, buf, sizeof(buf) - 1) : -99;
                dprintf(2, "DNS2_FX_CHILD dup2=%d fds=[%s] close_range=%ld(%d) poll=%d rev=0x%x read=%zd %s errno=%d\n",
                        dr, list, cr, cr_errno, pr, p.revents, rn, buf, errno);
                ssize_t wn = write(3, "OK", 2);
                dprintf(2, "DNS2_FX_CHILD_WRITE len=%zd errno=%d\n", wn, errno);
                _exit(0);
            }
            close(sv[1]);
            usleep(500000);
            ssize_t wn = write(sv[0], "LAUNCH", 6);
            char buf[16] = {0};
            struct pollfd p = {.fd = sv[0], .events = POLLIN};
            int pr = poll(&p, 1, 5000);
            ssize_t rn = pr > 0 ? read(sv[0], buf, sizeof(buf) - 1) : -99;
            int st = 0;
            waitpid(pid, &st, 0);
            printf("DNS2_FX write=%zd poll=%d read=%zd %s status=%x\n",
                   wn, pr, rn, buf, st);
            fflush(stdout);
            close(sv[0]);
        }
    }
    /* OFD flock pattern (FF profile lock): F_OFD_SETLK whole-file
     * WRLCK on open #1, second OFD must EAGAIN, unlock+reopen. */
    {
        int fd1 = open("/tmp/dnsprobe2.lock", O_CREAT | O_RDWR, 0600);
        struct flock fl = {0};
        fl.l_type = F_WRLCK; fl.l_whence = SEEK_SET; fl.l_start = 0; fl.l_len = 0;
        int r1 = fcntl(fd1, 37 /*F_OFD_SETLK*/, &fl);
        int e1 = errno;
        int fd2 = open("/tmp/dnsprobe2.lock", O_RDWR);
        struct flock fl2 = {0};
        fl2.l_type = F_WRLCK; fl2.l_whence = SEEK_SET;
        int r2 = fd2 >= 0 ? fcntl(fd2, 37, &fl2) : -99;
        int e2 = errno;
        int r3 = flock(fd2, LOCK_EX | LOCK_NB);
        int e3 = errno;
        printf("DNS2_OFD fd1=%d setlk1=%d(%d) fd2=%d setlk2=%d(%d) flocknb=%d(%d)\n",
               fd1, r1, e1, fd2, r2, e2, r3, e3);
        fflush(stdout);
        fl.l_type = F_UNLCK;
        int r4 = fcntl(fd1, 37, &fl);
        int r5 = fd2 >= 0 ? fcntl(fd2, 37, &fl2) : -99;
        printf("DNS2_OFD unlock=%d relock=%d(%d)\n", r4, r5, errno);
        fflush(stdout);
        if (fd1 >= 0) close(fd1);
        if (fd2 >= 0) close(fd2);
    }
    printf("DNS2_DONE\n");
    return 0;
}
