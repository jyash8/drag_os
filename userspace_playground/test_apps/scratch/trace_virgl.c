#define _GNU_SOURCE
#include <stdio.h>
#include <unistd.h>
#include <dlfcn.h>
#include <stdint.h>
#include <sys/uio.h>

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

__attribute__((constructor)) static void init(void) {
    fprintf(stderr, "[HOST_TRACE] Loaded into PID %d\n", getpid());
    fflush(stderr);
}

int virgl_renderer_resource_create(struct virgl_renderer_resource_create_args *args, struct iovec *iov, uint32_t num_iovs) {
    static int (*real_fn)(struct virgl_renderer_resource_create_args *, struct iovec *, uint32_t) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_resource_create");
    int ret = real_fn ? real_fn(args, iov, num_iovs) : -1;
    fprintf(stderr, "[HOST_CREATE] handle=%u target=%u fmt=%u bind=0x%x %ux%ux%u num_iovs=%u ret=%d\n",
        args->handle, args->target, args->format, args->bind, args->width, args->height, args->depth, num_iovs, ret);
    fflush(stderr);
    return ret;
}

static void dump_cmds(const char *tag, void *buffer, int ctx_id, int ndw) {
    uint32_t *dw = (uint32_t*)buffer;
    int offset = 0;
    while (offset < ndw) {
        uint32_t hdr = dw[offset];
        uint32_t cmd = hdr & 0xff;
        uint32_t len = (hdr >> 16) & 0xffff;
        if (cmd == 45 /* COPY_TRANSFER3D */) {
            fprintf(stderr, "[HOST_CMD45] ctx=%d len=%u:\n", ctx_id, len);
            for (int i = 0; i <= len && offset + i < ndw; i++) {
                fprintf(stderr, "  w[%d]=%u (0x%x)\n", i, dw[offset+i], dw[offset+i]);
            }
            fflush(stderr);
        }
        if (len == 0) break;
        offset += 1 + len;
    }
}

int virgl_renderer_submit_cmd(void *buffer, int ctx_id, int ndw) {
    static int (*real_fn)(void *, int, int) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_submit_cmd");
    dump_cmds("submit_cmd", buffer, ctx_id, ndw);
    return real_fn ? real_fn(buffer, ctx_id, ndw) : -1;
}

int virgl_renderer_submit_cmd2(void *buffer, int ctx_id, int ndw, uint64_t *in_fence_ids, uint32_t num_in_fences) {
    static int (*real_fn)(void *, int, int, uint64_t *, uint32_t) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_submit_cmd2");
    dump_cmds("submit_cmd2", buffer, ctx_id, ndw);
    return real_fn ? real_fn(buffer, ctx_id, ndw, in_fence_ids, num_in_fences) : -1;
}
