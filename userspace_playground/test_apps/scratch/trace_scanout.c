#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <stdbool.h>
#include <GL/gl.h>

struct virgl_renderer_resource_info {
   uint32_t handle;
   uint32_t virgl_format;
   uint32_t width;
   uint32_t height;
   uint32_t depth;
   uint32_t flags;
   uint32_t tex_id;
   uint32_t stride;
   int drm_fourcc;
   int fd;
};

struct virgl_renderer_resource_info_ext {
   int version;
   struct virgl_renderer_resource_info base;
   bool has_dmabuf_export;
   int planes;
   uint64_t modifiers;
   void *d3d_tex2d;
};

__attribute__((constructor)) static void init(void) {
    fprintf(stderr, "[HOST_TRACE] libtrace_scanout loaded into pid %d\n", getpid());
    fflush(stderr);
}

int virgl_renderer_resource_get_info_ext(int res_handle, struct virgl_renderer_resource_info_ext *info)
{
    static int (*orig)(int, struct virgl_renderer_resource_info_ext*) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "virgl_renderer_resource_get_info_ext");
    int ret = orig ? orig(res_handle, info) : -1;
    if (ret == 0 && info) {
        fprintf(stderr, "[VIRGL_INFO] res=%d tex=%u %ux%u fmt=%u stride=%u drm_fourcc=0x%x mod=0x%lx\n",
                res_handle, info->base.tex_id, info->base.width, info->base.height,
                info->base.virgl_format, info->base.stride, info->base.drm_fourcc,
                (unsigned long)info->modifiers);
        fflush(stderr);
    }
    return ret;
}

void *gbm_bo_create(void *device, uint32_t width, uint32_t height, uint32_t format, uint32_t flags) {
    static void *(*orig)(void*, uint32_t, uint32_t, uint32_t, uint32_t) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "gbm_bo_create");
    void *bo = orig ? orig(device, width, height, format, flags) : NULL;
    fprintf(stderr, "[GBM] gbm_bo_create %ux%u fmt=0x%x flags=0x%x -> %p\n", width, height, format, flags, bo);
    fflush(stderr);
    return bo;
}

void *gbm_bo_map(void *bo, uint32_t x, uint32_t y, uint32_t width, uint32_t height, uint32_t flags, uint32_t *stride, void **map_data) {
    static void *(*orig)(void*, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t*, void**) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "gbm_bo_map");
    void *ptr = orig ? orig(bo, x, y, width, height, flags, stride, map_data) : NULL;
    fprintf(stderr, "[GBM] gbm_bo_map bo=%p %ux%u flags=0x%x stride=%u -> %p\n", bo, width, height, flags, stride ? *stride : 0, ptr);
    fflush(stderr);
    return ptr;
}

void glTexImage2D(GLenum target, GLint level, GLint internalformat, GLsizei width, GLsizei height, GLint border, GLenum format, GLenum type, const void *pixels) {
    static void (*orig)(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "glTexImage2D");
    fprintf(stderr, "[GL_TEX] glTexImage2D target=0x%x ifmt=0x%x %dx%d fmt=0x%x type=0x%x pix=%p\n",
            target, internalformat, width, height, format, type, pixels);
    fflush(stderr);
    if (orig) orig(target, level, internalformat, width, height, border, format, type, pixels);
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
