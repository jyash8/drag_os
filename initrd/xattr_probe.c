// xattr gate for the delivered xattr track: set/get/list/remove round-trip,
// size query, ERANGE on a small buffer, EEXIST with XATTR_CREATE, ENODATA
// after removal. FINAL verdict, no worker could run it.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <sys/xattr.h>
#include <fcntl.h>
#include <unistd.h>

int main(void) {
    const char *p = "/tmp/xattr_probe_file";
    const char *name = "user.test";
    const char *val = "hello-xattr";
    unlink(p);
    int fd = open(p, O_CREAT | O_RDWR, 0644);
    if (fd < 0) { printf("XA_OPEN_FAIL %s\n", strerror(errno)); return 1; }
    if (setxattr(p, name, val, strlen(val), 0)) { printf("XA_SET_FAIL %s\n", strerror(errno)); return 2; }
    char buf[64] = {0};
    ssize_t n = getxattr(p, name, buf, sizeof buf);
    if (n != (ssize_t)strlen(val) || memcmp(buf, val, n)) { printf("XA_GET_MISMATCH n=%zd\n", n); return 3; }
    if (getxattr(p, name, NULL, 0) != n) { printf("XA_SIZE_QUERY_BAD\n"); return 4; }
    errno = 0; char tiny[4];
    if (getxattr(p, name, tiny, sizeof tiny) != -1 || errno != ERANGE) { printf("XA_NO_ERANGE errno=%d\n", errno); return 5; }
    char list[256]; ssize_t ln = listxattr(p, list, sizeof list);
    if (ln <= 0 || memcmp(list, name, strlen(name) + 1)) { printf("XA_LIST_BAD ln=%zd\n", ln); return 6; }
    errno = 0;
    if (setxattr(p, name, val, strlen(val), XATTR_CREATE) != -1 || errno != EEXIST) { printf("XA_NO_EEXIST errno=%d\n", errno); return 7; }
    if (removexattr(p, name)) { printf("XA_REMOVE_FAIL %s\n", strerror(errno)); return 8; }
    errno = 0;
    if (getxattr(p, name, buf, sizeof buf) != -1 || errno != ENODATA) { printf("XA_NO_ENODATA errno=%d\n", errno); return 9; }
    close(fd); unlink(p);
    printf("XATTR_OK\n");
    return 0;
}
