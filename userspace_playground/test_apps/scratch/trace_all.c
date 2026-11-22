#define _GNU_SOURCE
#include <stdio.h>
#include <unistd.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdbool.h>
#include <GL/gl.h>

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
    fprintf(stderr, "[TRACE_ALL] Initialized in PID %d\n", getpid());
    fflush(stderr);
}

int virgl_renderer_resource_create(struct virgl_renderer_resource_create_args *args, void *iov, uint32_t num_iovs) {
    static int (*real_fn)(struct virgl_renderer_resource_create_args *, void *, uint32_t) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_resource_create");
    int ret = real_fn ? real_fn(args, iov, num_iovs) : -1;
    fprintf(stderr, "[VIRGL_RES_CREATE] handle=%u target=%u fmt=%u bind=0x%x %ux%ux%u flags=0x%x ret=%d\n",
        args->handle, args->target, args->format, args->bind, args->width, args->height, args->depth, args->flags, ret);
    fflush(stderr);
    return ret;
}

int virgl_renderer_submit_cmd(void *cookie, void *buf, int ndw) {
    static int (*real_fn)(void *, void *, int) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_submit_cmd");
    
    uint32_t *dw = (uint32_t*)buf;
    int offset = 0;
    while (offset < ndw) {
        uint32_t hdr = dw[offset];
        uint32_t cmd = hdr & 0xff;
        uint32_t len = (hdr >> 16) & 0xffff;
        if (cmd == 45 /* COPY_TRANSFER3D */) {
            fprintf(stderr, "[VIRGL_CMD_45] len=%u:\n", len);
            for (int i = 0; i <= len && offset + i < ndw; i++) {
                fprintf(stderr, "  w[%d]=%u (0x%x)\n", i, dw[offset+i], dw[offset+i]);
            }
            fflush(stderr);
        }
        if (len == 0) break;
        offset += 1 + len;
    }
    return real_fn ? real_fn(cookie, buf, ndw) : -1;
}

int virgl_renderer_submit_cmd2(void *cookie, void *buf, int ndw) {
    static int (*real_fn)(void *, void *, int) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_submit_cmd2");
    
    uint32_t *dw = (uint32_t*)buf;
    int offset = 0;
    while (offset < ndw) {
        uint32_t hdr = dw[offset];
        uint32_t cmd = hdr & 0xff;
        uint32_t len = (hdr >> 16) & 0xffff;
        if (cmd == 45 /* COPY_TRANSFER3D */) {
            fprintf(stderr, "[VIRGL_CMD2_45] len=%u:\n", len);
            for (int i = 0; i <= len && offset + i < ndw; i++) {
                fprintf(stderr, "  w[%d]=%u (0x%x)\n", i, dw[offset+i], dw[offset+i]);
            }
            fflush(stderr);
        }
        if (len == 0) break;
        offset += 1 + len;
    }
    return real_fn ? real_fn(cookie, buf, ndw) : -1;
}

void glTexSubImage2D(GLenum target, GLint level, GLint xoffset, GLint yoffset, GLsizei width, GLsizei height, GLenum format, GLenum type, const void *pixels) {
    static void (*orig)(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, const void*) = NULL;
    static void (*orig_get_int)(GLenum, GLint*) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "glTexSubImage2D");
    if (!orig_get_int) orig_get_int = dlsym(RTLD_NEXT, "glGetIntegerv");
    GLint unpack_row = 0;
    if (orig_get_int) orig_get_int(GL_UNPACK_ROW_LENGTH, &unpack_row);
    fprintf(stderr, "[GL_TEX] glTexSubImage2D at (%d,%d) %dx%d fmt=0x%x type=0x%x unpack_row=%d pix=%p\n",
            xoffset, yoffset, width, height, format, type, unpack_row, pixels);
    fflush(stderr);
    if (orig) orig(target, level, xoffset, yoffset, width, height, format, type, pixels);
}
