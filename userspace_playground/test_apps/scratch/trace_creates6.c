#define _GNU_SOURCE
#include <stdio.h>
#include <unistd.h>
#include <dlfcn.h>
#include <stdint.h>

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

int virgl_renderer_resource_create(struct virgl_renderer_resource_create_args *args, void *iov, uint32_t num_iovs) {
    static int (*real_fn)(struct virgl_renderer_resource_create_args *, void *, uint32_t) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_resource_create");
    int ret = real_fn(args, iov, num_iovs);
    fprintf(stderr, "[VIRGL_RES_CREATE] handle=%u target=%u fmt=%u bind=0x%x %ux%ux%u flags=0x%x ret=%d\n",
        args->handle, args->target, args->format, args->bind, args->width, args->height, args->depth, args->flags, ret);
    fflush(stderr);
    return ret;
}
