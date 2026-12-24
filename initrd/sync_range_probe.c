// sync_file_range gate for the delivered sync-range track: valid call on a
// regular file -> 0; bad flags -> EINVAL; pipe fd -> ESPIPE; bad fd -> EBADF.
#define _GNU_SOURCE
#include <stdio.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <string.h>

int main(void) {
    int fd = open("/tmp/sfr_probe_file", O_CREAT | O_RDWR, 0644);
    if (fd < 0) { printf("SFR_OPEN_FAIL %s\n", strerror(errno)); return 1; }
    if (write(fd, "hello", 5) != 5) { printf("SFR_WRITE_FAIL\n"); return 2; }
    if (sync_file_range(fd, 0, 0, 0) != 0) { printf("SFR_VALID_FAIL errno=%s\n", strerror(errno)); return 3; }
    errno = 0;
    if (sync_file_range(fd, 0, 0, 8) != -1 || errno != EINVAL) { printf("SFR_FLAGS_NOT_EINVAL errno=%s\n", strerror(errno)); return 4; }
    int pp[2]; if (pipe(pp)) { printf("SFR_PIPE_CREATE_FAIL\n"); return 5; }
    errno = 0;
    if (sync_file_range(pp[0], 0, 0, 0) != -1 || errno != ESPIPE) { printf("SFR_PIPE_NOT_ESPIPE errno=%s\n", strerror(errno)); return 6; }
    errno = 0;
    if (sync_file_range(9999, 0, 0, 0) != -1 || errno != EBADF) { printf("SFR_BADFD_NOT_EBADF errno=%s\n", strerror(errno)); return 7; }
    close(fd); unlink("/tmp/sfr_probe_file");
    printf("SYNC_RANGE_OK\n");
    return 0;
}
