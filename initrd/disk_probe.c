/* disk_probe: verify multi-disk registry, /dev block nodes, BLKGETSIZE64 /
 * BLKSSZGET, GPT primary/backup, MBR extended/logical partitions, and
 * mounting by device path, UUID= and PARTUUID=. Output goes to /dev/ttyS0. */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static int failures;

static void fail(const char *what)
{
    printf("DISK_FAIL %s errno=%d (%s)\n", what, errno, strerror(errno));
    fflush(stdout);
    failures++;
}

static void ok(const char *what)
{
    printf("DISK_OK %s\n", what);
    fflush(stdout);
}

static void check_blk(const char *path, uint64_t expect_bytes, int check_sig)
{
    struct stat st;
    if (stat(path, &st) != 0) {
        fail(path);
        return;
    }
    if (!S_ISBLK(st.st_mode)) {
        printf("DISK_FAIL %s mode=%o (not block)\n", path, st.st_mode);
        failures++;
        return;
    }
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail(path);
        return;
    }
    uint64_t size = 0;
    uint32_t ssz = 0;
    if (ioctl(fd, BLKGETSIZE64, &size) != 0) {
        fail("BLKGETSIZE64");
        close(fd);
        return;
    }
    if (ioctl(fd, BLKSSZGET, &ssz) != 0) {
        fail("BLKSSZGET");
        close(fd);
        return;
    }
    if (ssz != 512) {
        printf("DISK_FAIL %s sector_size=%u\n", path, ssz);
        failures++;
    }
    if (expect_bytes != 0 && size != expect_bytes) {
        printf("DISK_FAIL %s size=%llu want=%llu\n", path,
               (unsigned long long)size, (unsigned long long)expect_bytes);
        failures++;
    }
    if (size == 0) {
        printf("DISK_FAIL %s size=0\n", path);
        failures++;
    }
    if (check_sig) {
        unsigned char buf[512];
        if (pread(fd, buf, sizeof(buf), 0) != (ssize_t)sizeof(buf)) {
            fail("pread sector0");
        } else if (buf[510] != 0x55 || buf[511] != 0xAA) {
            printf("DISK_FAIL %s sig=%02x%02x\n", path, buf[510], buf[511]);
            failures++;
        }
    }
    close(fd);
    ok(path);
}

static void check_mount(const char *src, const char *fstype, const char *marker)
{
    mkdir("/mnt", 0755);
    if (mount(src, "/mnt", fstype, 0, NULL) != 0) {
        printf("DISK_FAIL mount %s (%s) errno=%d (%s)\n",
               src, fstype, errno, strerror(errno));
        failures++;
        fflush(stdout);
        return;
    }
    int fd = open("/mnt/marker.txt", O_RDONLY);
    if (fd < 0) {
        printf("DISK_FAIL marker %s errno=%d\n", src, errno);
        failures++;
    } else {
        char buf[128];
        ssize_t n = read(fd, buf, sizeof(buf) - 1);
        close(fd);
        if (n < 0) n = 0;
        buf[n] = 0;
        if (!strstr(buf, marker)) {
            printf("DISK_FAIL marker %s got='%s' want='%s'\n", src, buf, marker);
            failures++;
        } else {
            printf("DISK_OK mount %s -> %s\n", src, fstype);
        }
    }
    if (umount2("/mnt", 0) != 0)
        fail("umount");
    fflush(stdout);
}

int main(void)
{
    int out = open("/dev/ttyS0", O_WRONLY);
    if (out >= 0) {
        dup2(out, 1);
        dup2(out, 2);
        if (out > 2) close(out);
    }

    check_blk("/dev/vda", 0, 0);
    check_blk("/dev/sda", 64ULL << 20, 0);
    check_blk("/dev/sda1", 16ULL << 20, 1);
    check_blk("/dev/sda2", 32ULL << 20, 0);
    check_blk("/dev/sdb", 64ULL << 20, 0);
    check_blk("/dev/sdb1", 4ULL << 20, 1);
    check_blk("/dev/sdb5", 8ULL << 20, 0);
    check_blk("/dev/sdb6", 8ULL << 20, 1);
    check_blk("/dev/sdc", 32ULL << 20, 0);
    check_blk("/dev/sdc1", 8ULL << 20, 1);

    check_mount("/dev/sda1", "vfat", "GPT-FAT");
    check_mount("UUID=CAFE-BABE", "vfat", "GPT-FAT");
    check_mount("PARTUUID=11111111-2222-3333-4444-555555555555", "vfat", "GPT-FAT");
    check_mount("/dev/sda2", "ext4", "GPT-EXT4");
    check_mount("UUID=12345678-1234-5678-9abc-def012345678", "ext4", "GPT-EXT4");
    check_mount("PARTUUID=66666666-7777-8888-9999-AAAAAAAAAAAA", "ext4", "GPT-EXT4");

    check_mount("/dev/sdb1", "vfat", "MBR-FAT1");
    check_mount("PARTUUID=deadbeef-01", "vfat", "MBR-FAT1");
    check_mount("/dev/sdb5", "ext4", "MBR-LOG5");
    check_mount("PARTUUID=deadbeef-05", "ext4", "MBR-LOG5");
    check_mount("/dev/sdb6", "vfat", "MBR-LOG6");
    check_mount("PARTUUID=deadbeef-06", "vfat", "MBR-LOG6");

    check_mount("/dev/sdc1", "vfat", "BAK-FAT");
    check_mount("UUID=0BAD-F00D", "vfat", "BAK-FAT");
    check_mount("PARTUUID=77777777-8888-9999-AAAA-BBBBBBBBBBBB", "vfat", "BAK-FAT");

    if (failures == 0) {
        printf("DISK_PASS\n");
    } else {
        printf("DISK_DONE failures=%d\n", failures);
    }
    fflush(stdout);
    return failures ? 1 : 0;
}
