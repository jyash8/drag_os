// TCP keepalive options gate: TCP_KEEPIDLE/KEEPINTVL/KEEPCNT must set,
// round-trip through getsockopt, and reject <= 0 with EINVAL (Chromium's
// tcp_socket_posix hit ENOPROTOOPT before this fix).
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <unistd.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>

int main(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) { printf("TCPKA_SOCKET_FAIL %s\n", strerror(errno)); return 1; }
    int one = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof one)) { printf("TCPKA_SO_FAIL %s\n", strerror(errno)); return 2; }
    int idle = 60;
    if (setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof idle)) { printf("TCPKA_IDLE_FAIL %s\n", strerror(errno)); return 3; }
    int got = 0; socklen_t gl = sizeof got;
    if (getsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &got, &gl)) { printf("TCPKA_GET_FAIL %s\n", strerror(errno)); return 4; }
    if (got != 60) { printf("TCPKA_ROUNDTRIP_BAD got=%d\n", got); return 5; }
    int cnt = 5;
    if (setsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, &cnt, sizeof cnt)) { printf("TCPKA_CNT_FAIL\n"); return 6; }
    int ivl = 30;
    if (setsockopt(fd, IPPROTO_TCP, TCP_KEEPINTVL, &ivl, sizeof ivl)) { printf("TCPKA_IVL_FAIL\n"); return 7; }
    got = 0; gl = sizeof got;
    if (getsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, &got, &gl) || got != 5) { printf("TCPKA_CNT_BAD got=%d\n", got); return 8; }
    int zero = 0; errno = 0;
    if (setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &zero, sizeof zero) != -1 || errno != EINVAL) { printf("TCPKA_ZERO_NOT_EINVAL errno=%d\n", errno); return 9; }
    close(fd);
    printf("TCPKA_OK\n");
    return 0;
}
