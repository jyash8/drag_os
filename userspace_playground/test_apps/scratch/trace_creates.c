#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <stdbool.h>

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
    int ret = orig ? orig(args, iov, num_iovs) : -1;
    if (args) {
        fprintf(stderr, "[VIRGL_CREATE] handle=%u %ux%u fmt=%u bind=0x%x flags=0x%x -> ret=%d\n",
                args->handle, args->width, args->height, args->format, args->bind, args->flags, ret);
        fflush(stderr);
    }
    return ret;
}

void virgl_renderer_resource_unref(uint32_t res_handle)
{
    static void (*orig)(uint32_t) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "virgl_renderer_resource_unref");
    fprintf(stderr, "[VIRGL_UNREF] handle=%u\n", res_handle);
    fflush(stderr);
    if (orig) orig(res_handle);
}
