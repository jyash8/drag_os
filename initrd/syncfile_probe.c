/* syncfile_probe: DRM syncobj <-> sync_file interop.
 * CREATE syncobjs, EXPORT_SYNC_FILE to fds, poll/F/SIGNAL,
 * SYNC_IOC_FILE_INFO, MERGE two sync_files, IMPORT_SYNC_FILE back
 * into a fresh syncobj and WAIT it. Prints SYNC_PASS/SYNC_FAIL markers. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <unistd.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <errno.h>
#include <drm/drm.h>

#ifndef DRM_IOCTL_SYNCOBJ_CREATE
#define DRM_IOCTL_SYNCOBJ_CREATE DRM_IOWR(0xBF, struct drm_syncobj_create)
#endif

struct sync_merge_data {
    char name[32];
    int32_t fd2;
    int32_t fence;
    uint32_t flags;
    uint32_t pad;
};
struct sync_fence_info {
    char obj_name[32];
    char driver_name[32];
    int32_t status;
    uint32_t flags;
    uint64_t timestamp_ns;
};
struct sync_file_info {
    char name[32];
    int32_t status;
    uint32_t flags;
    uint32_t num_fences;
    uint32_t pad;
    uint64_t sync_fence_info;
};
/* linux/sync_file.h: type '>' (0x3e), not '!'. */
#define SYNC_IOC_MERGE      _IOWR('>', 3, struct sync_merge_data)
#define SYNC_IOC_FILE_INFO  _IOWR('>', 4, struct sync_file_info)

static int failures;
static void check(const char *name, int ok) {
    printf("SYNC %s %s\n", ok ? "PASS" : "FAIL", name);
    fflush(stdout);
    if (!ok) failures++;
}

static int pollin(int fd, int timeout_ms) {
    struct pollfd p = { .fd = fd, .events = POLLIN };
    int r = poll(&p, 1, timeout_ms);
    return r > 0 && (p.revents & POLLIN);
}

int main(void) {
    alarm(30);
    setvbuf(stdout, NULL, _IONBF, 0);
    int drm = open("/dev/dri/card0", O_RDWR);
    check("OPEN_DRM", drm >= 0);
    if (drm < 0) { printf("SYNC_DONE failures=%d\n", failures); return 1; }

    struct drm_syncobj_create c1 = { 0, 0 };
    check("CREATE1", ioctl(drm, DRM_IOCTL_SYNCOBJ_CREATE, &c1) == 0);
    struct drm_syncobj_create c2 = { 0, 1 }; /* initially signaled */
    check("CREATE2_SIGNALED", ioctl(drm, DRM_IOCTL_SYNCOBJ_CREATE, &c2) == 0);

    /* EXPORT_SYNC_FILE handle1 (unsignaled) -> fd1 */
    struct drm_syncobj_handle h = { .handle = c1.handle, .flags = 1 /*EXPORT_SYNC_FILE*/ };
    check("EXPORT1", ioctl(drm, DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &h) == 0 && h.fd >= 0);
    int fd1 = h.fd;
    check("POLL_UNSIGNALED", !pollin(fd1, 0));

    /* FILE_INFO before signal: status 0, one fence, info block readable */
    {
        struct sync_fence_info fi;
        struct sync_file_info info;
        memset(&info, 0, sizeof(info));
        info.num_fences = 1;
        info.sync_fence_info = (uint64_t)&fi;
        memset(&fi, 0, sizeof(fi));
        int r = ioctl(fd1, SYNC_IOC_FILE_INFO, &info);
        check("FILE_INFO_PRE", r == 0 && info.status == 0 && info.num_fences == 1);
    }

    /* SIGNAL handle1 -> fd1 polls ready */
    {
        uint32_t hs[1] = { c1.handle };
        struct drm_syncobj_array sig = { .handles = (uintptr_t)hs, .count_handles = 1 };
        check("SIGNAL1", ioctl(drm, DRM_IOCTL_SYNCOBJ_SIGNAL, &sig) == 0);
    }
    check("POLL_SIGNALED", pollin(fd1, 1000));

    {
        struct sync_fence_info fi;
        struct sync_file_info info;
        memset(&info, 0, sizeof(info));
        info.num_fences = 1;
        info.sync_fence_info = (uint64_t)&fi;
        memset(&fi, 0, sizeof(fi));
        int r = ioctl(fd1, SYNC_IOC_FILE_INFO, &info);
        check("FILE_INFO_POST", r == 0 && info.status == 1 && fi.status == 1
              && fi.timestamp_ns > 0);
        printf("SYNC info name=%.31s driver=%.31s ts=%llu\n", fi.obj_name,
               fi.driver_name, (unsigned long long)fi.timestamp_ns);
        fflush(stdout);
    }

    /* EXPORT handle2 (signaled) -> fd2; MERGE fd1+fd2 -> fd3 ready now */
    h.handle = c2.handle; h.flags = 1; h.fd = -1;
    check("EXPORT2", ioctl(drm, DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &h) == 0 && h.fd >= 0);
    int fd2 = h.fd;
    {
        struct sync_merge_data md;
        memset(&md, 0, sizeof(md));
        strcpy(md.name, "probe-merge");
        md.fd2 = fd2;
        int r = ioctl(fd1, SYNC_IOC_MERGE, &md);
        check("MERGE", r == 0 && md.fence >= 0);
        check("MERGE_READY", md.fence >= 0 && pollin(md.fence, 1000));
        if (md.fence >= 0) close(md.fence);
    }

    /* IMPORT_SYNC_FILE fd1 fence into fresh handle3 point 0; WAIT(0) ok */
    {
        struct drm_syncobj_create c3 = { 0, 0 };
        check("CREATE3", ioctl(drm, DRM_IOCTL_SYNCOBJ_CREATE, &c3) == 0);
        struct drm_syncobj_handle imp = {
            .handle = c3.handle, .flags = 1 /*IMPORT_SYNC_FILE*/,
            .fd = fd1, .point = 0,
        };
        check("IMPORT", ioctl(drm, DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &imp) == 0);
        uint32_t hs[1] = { c3.handle };
        struct drm_syncobj_wait w = {
            .handles = (uintptr_t)hs, .timeout_nsec = 100000000LL,
            .count_handles = 1, .flags = 0 /*WAIT_ALL*/,
        };
        check("WAIT_IMPORTED", ioctl(drm, DRM_IOCTL_SYNCOBJ_WAIT, &w) == 0);
    }

    printf("SYNC_DONE failures=%d\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
