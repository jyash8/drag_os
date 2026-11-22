#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <errno.h>

struct virgl_renderer_resource_create_args {
   uint32_t handle;
   uint32_t target;
   uint32_t format;
   uint32_t bind;
   uint32_t width;
   uint32_t height;
   uint32_t depth;
   uint32_t array_size;
   uint32_t last_level;
   uint32_t nr_samples;
   uint32_t flags;
};

int virgl_renderer_resource_create(struct virgl_renderer_resource_create_args *args, void *iov, uint32_t num_iovs)
{
    static int (*orig)(struct virgl_renderer_resource_create_args*, void*, uint32_t) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "virgl_renderer_resource_create");
    errno = 0;
    int ret = orig ? orig(args, iov, num_iovs) : -999;
    int err = errno;
    if (args) {
        fprintf(stderr, "[REAL_CREATE] handle=%u %ux%u fmt=%u bind=0x%x flags=0x%x num_iovs=%u -> ret=%d (errno=%d)\n",
                args->handle, args->width, args->height, args->format, args->bind, args->flags, num_iovs, ret, err);
        fflush(stderr);
    }
    return ret;
}
