// sendfile(2) probe: file -> socket both with and without an explicit offset.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define SRC "/tmp/sendfile_src"
#define SIZE 200000

static int fill_file(void)
{
    unsigned char buf[4096];
    int fd = open(SRC, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0)
        return -1;
    for (int i = 0; i < SIZE; i += (int)sizeof(buf)) {
        int n = SIZE - i < (int)sizeof(buf) ? SIZE - i : (int)sizeof(buf);
        for (int j = 0; j < n; j++)
            buf[j] = (unsigned char)((i + j) & 0xFF);
        if (write(fd, buf, n) != n) {
            close(fd);
            return -1;
        }
    }
    close(fd);
    return 0;
}

int main(void)
{
    if (fill_file() != 0) {
        printf("SENDFILE_FAIL:fill errno=%d\n", errno);
        return 1;
    }

    // Explicit offset: the file position must not move, and the offset must
    // be advanced by the bytes transferred.
    {
        int fd = open(SRC, O_RDONLY);
        int sv[2];
        if (fd < 0 || socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
            printf("SENDFILE_FAIL:setup errno=%d\n", errno);
            return 1;
        }
        off_t off = 1000;
        ssize_t n = sendfile(sv[0], fd, &off, 500);
        if (n != 500) {
            printf("SENDFILE_FAIL:explicit ret=%ld errno=%d\n", (long)n, errno);
            return 1;
        }
        if (off != 1500) {
            printf("SENDFILE_FAIL:offset=%ld\n", (long)off);
            return 1;
        }
        if (lseek(fd, 0, SEEK_CUR) != 0) {
            printf("SENDFILE_FAIL:cursor moved\n");
            return 1;
        }
        // Verify the bytes actually sent match the file at 1000.
        unsigned char want[500], got[500];
        if (pread(fd, want, sizeof(want), 1000) != (ssize_t)sizeof(want))
            return 1;
        ssize_t r = read(sv[1], got, sizeof(got));
        if (r != 500 || memcmp(want, got, 500) != 0) {
            printf("SENDFILE_FAIL:content r=%ld\n", (long)r);
            return 1;
        }
        close(fd);
        close(sv[0]);
        close(sv[1]);
    }

    // NULL offset: send the whole file and advance the source position.
    {
        int fd = open(SRC, O_RDONLY);
        int sv[2];
        if (fd < 0 || socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
            printf("SENDFILE_FAIL:setup2 errno=%d\n", errno);
            return 1;
        }
        pid_t child = fork();
        if (child < 0) {
            printf("SENDFILE_FAIL:fork errno=%d\n", errno);
            return 1;
        }
        if (child == 0) {
            close(sv[0]);
            unsigned char buf[8192];
            size_t total = 0;
            ssize_t r;
            while ((r = read(sv[1], buf, sizeof(buf))) > 0) {
                for (ssize_t i = 0; i < r; i++) {
                    if (buf[i] != (unsigned char)((total + (size_t)i) & 0xFF)) {
                        printf("SENDFILE_FAIL:stream byte %zu\n", total + (size_t)i);
                        _exit(1);
                    }
                }
                total += (size_t)r;
            }
            _exit(total == SIZE ? 0 : 1);
        }
        close(sv[1]);
        ssize_t n = sendfile(sv[0], fd, NULL, SIZE);
        if (n != SIZE) {
            printf("SENDFILE_FAIL:whole ret=%ld errno=%d\n", (long)n, errno);
            return 1;
        }
        if (lseek(fd, 0, SEEK_CUR) != SIZE) {
            printf("SENDFILE_FAIL:cursor=%ld\n", (long)lseek(fd, 0, SEEK_CUR));
            return 1;
        }
        // EOF: another sendfile returns 0. Checked before closing the write
        // end, because that fd is the destination.
        if (sendfile(sv[0], fd, NULL, 10) != 0) {
            printf("SENDFILE_FAIL:eof\n");
            return 1;
        }
        close(sv[0]);
        int st = 0;
        waitpid(child, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            printf("SENDFILE_FAIL:child st=%d\n", st);
            return 1;
        }
        close(fd);
    }

    // A socket is not a valid sendfile source.
    {
        int sv[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0)
            return 1;
        errno = 0;
        ssize_t n = sendfile(sv[0], sv[1], NULL, 10);
        if (n != -1 || errno != EINVAL) {
            printf("SENDFILE_FAIL:source ret=%ld errno=%d\n", (long)n, errno);
            return 1;
        }
        close(sv[0]);
        close(sv[1]);
    }

    unlink(SRC);
    printf("SENDFILE_PASS\n");
    return 0;
}
