#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <stdbool.h>
#include <GL/gl.h>
#include <virgl/virglrenderer.h>

typedef void (*glBindFramebuffer_fn)(GLenum target, GLuint framebuffer);
typedef void (*glGenFramebuffers_fn)(GLsizei n, GLuint *framebuffers);
typedef void (*glDeleteFramebuffers_fn)(GLsizei n, const GLuint *framebuffers);
typedef void (*glFramebufferTexture2D_fn)(GLenum target, GLenum attachment, GLenum textarget, GLuint texture, GLint level);
typedef void (*glReadPixels_fn)(GLint x, GLint y, GLsizei width, GLsizei height, GLenum format, GLenum type, void *pixels);

static void *resolve_gl(const char *name) {
    static void *gl_handle = NULL;
    static void *egl_handle = NULL;
    typedef void *(*eglGetProcAddress_fn)(const char *);
    static eglGetProcAddress_fn p_eglGetProcAddress = NULL;

    if (!gl_handle) gl_handle = dlopen("libGL.so.1", RTLD_LAZY | RTLD_GLOBAL);
    if (!gl_handle) gl_handle = dlopen("libGLESv2.so.2", RTLD_LAZY | RTLD_GLOBAL);
    if (!egl_handle) egl_handle = dlopen("libEGL.so.1", RTLD_LAZY | RTLD_GLOBAL);
    if (!p_eglGetProcAddress && egl_handle) {
        p_eglGetProcAddress = (eglGetProcAddress_fn)dlsym(egl_handle, "eglGetProcAddress");
    }

    void *sym = NULL;
    if (gl_handle) sym = dlsym(gl_handle, name);
    if (!sym && p_eglGetProcAddress) sym = p_eglGetProcAddress(name);
    if (!sym) sym = dlsym(RTLD_DEFAULT, name);
    return sym;
}

static void dump_texture(GLuint tex_id, int width, int height, const char *raw_path, const char *ppm_path) {
    glGenFramebuffers_fn p_glGenFramebuffers = (glGenFramebuffers_fn)resolve_gl("glGenFramebuffers");
    glBindFramebuffer_fn p_glBindFramebuffer = (glBindFramebuffer_fn)resolve_gl("glBindFramebuffer");
    glDeleteFramebuffers_fn p_glDeleteFramebuffers = (glDeleteFramebuffers_fn)resolve_gl("glDeleteFramebuffers");
    glFramebufferTexture2D_fn p_glFramebufferTexture2D = (glFramebufferTexture2D_fn)resolve_gl("glFramebufferTexture2D");
    glReadPixels_fn p_glReadPixels = (glReadPixels_fn)resolve_gl("glReadPixels");

    if (!p_glGenFramebuffers || !p_glBindFramebuffer || !p_glFramebufferTexture2D || !p_glReadPixels) {
        fprintf(stderr, "[TRACE_TEX] Missing GL FBO symbols: gen=%p bind=%p fb_tex=%p read=%p\n",
                p_glGenFramebuffers, p_glBindFramebuffer, p_glFramebufferTexture2D, p_glReadPixels);
        return;
    }

    typedef void (*glFinish_fn)(void);
    glFinish_fn p_glFinish = (glFinish_fn)resolve_gl("glFinish");
    if (p_glFinish) p_glFinish();

    GLint prev_fbo = 0;
    glGetIntegerv(GL_FRAMEBUFFER_BINDING, &prev_fbo);

    GLuint fbo = 0;
    p_glGenFramebuffers(1, &fbo);
    p_glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    p_glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_id, 0);

    typedef GLenum (*glCheckFramebufferStatus_fn)(GLenum);
    glCheckFramebufferStatus_fn p_glCheckFramebufferStatus = (glCheckFramebufferStatus_fn)resolve_gl("glCheckFramebufferStatus");
    typedef GLenum (*glGetError_fn)(void);
    glGetError_fn p_glGetError = (glGetError_fn)resolve_gl("glGetError");

    GLenum status = p_glCheckFramebufferStatus ? p_glCheckFramebufferStatus(GL_FRAMEBUFFER) : 0;
    GLenum err1 = p_glGetError ? p_glGetError() : 0;
    fprintf(stderr, "[TRACE_TEX] FBO status for tex %u: status=0x%x err=0x%x\n", tex_id, status, err1);

    size_t size = (size_t)width * height * 4;
    uint8_t *buf = (uint8_t *)calloc(1, size);
    if (!buf) {
        p_glBindFramebuffer(GL_FRAMEBUFFER, prev_fbo);
        if (p_glDeleteFramebuffers) p_glDeleteFramebuffers(1, &fbo);
        return;
    }

    p_glReadPixels(0, 0, width, height, GL_RGBA, GL_UNSIGNED_BYTE, buf);
    GLenum err2 = p_glGetError ? p_glGetError() : 0;
    fprintf(stderr, "[TRACE_TEX] After readPixels tex %u: err=0x%x buf[0..4]=%u,%u,%u,%u\n",
            tex_id, err2, buf[0], buf[1], buf[2], buf[3]);
    p_glBindFramebuffer(GL_FRAMEBUFFER, prev_fbo);
    if (p_glDeleteFramebuffers) p_glDeleteFramebuffers(1, &fbo);

    // Save RAW
    FILE *f = fopen(raw_path, "wb");
    if (f) {
        fwrite(buf, 1, size, f);
        fclose(f);
        fprintf(stderr, "[TRACE_TEX] Dumped %dx%d (tex %u) to %s\n", width, height, tex_id, raw_path);
    }

    // Save PPM (P6, RGB, flipped vertically for PPM)
    if (ppm_path) {
        FILE *fp = fopen(ppm_path, "wb");
        if (fp) {
            fprintf(fp, "P6\n%d %d\n255\n", width, height);
            for (int y = height - 1; y >= 0; y--) {
                for (int x = 0; x < width; x++) {
                    uint8_t *px = &buf[(y * width + x) * 4];
                    fputc(px[0], fp); // R
                    fputc(px[1], fp); // G
                    fputc(px[2], fp); // B
                }
            }
            fclose(fp);
            fprintf(stderr, "[TRACE_TEX] Dumped PPM to %s\n", ppm_path);
        }
    }

    free(buf);
    fflush(stderr);
}

static bool dumped_105 = false;
static int submit_count = 0;

typedef int (*virgl_renderer_resource_get_info_fn)(int res_handle, struct virgl_renderer_resource_info *info);

static virgl_renderer_resource_get_info_fn get_virgl_info_fn(void) {
    static virgl_renderer_resource_get_info_fn fn = NULL;
    if (!fn) fn = (virgl_renderer_resource_get_info_fn)dlsym(RTLD_DEFAULT, "virgl_renderer_resource_get_info");
    return fn;
}

static void check_and_dump_res(int res_id, const char *prefix) {
    virgl_renderer_resource_get_info_fn p_info = get_virgl_info_fn();
    if (!p_info) {
        fprintf(stderr, "[TRACE_TEX] virgl_renderer_resource_get_info symbol not found!\n");
        return;
    }
    struct virgl_renderer_resource_info info;
    memset(&info, 0, sizeof(info));
    int ret = p_info(res_id, &info);
    if (ret == 0 && info.tex_id > 0 && info.width > 0 && info.height > 0) {
        char raw[128], ppm[128];
        snprintf(raw, sizeof(raw), "/tmp/%s_%d.raw", prefix, res_id);
        snprintf(ppm, sizeof(ppm), "/tmp/%s_%d.ppm", prefix, res_id);
        dump_texture(info.tex_id, info.width, info.height, raw, ppm);
    } else {
        fprintf(stderr, "[TRACE_TEX] resource_get_info(%d) returned %d (tex=%u)\n", res_id, ret, info.tex_id);
    }
}

int virgl_renderer_submit_cmd(void *buffer, int ctx_id, int ndw) {
    static int (*real_fn)(void *, int, int) = NULL;
    if (!real_fn) real_fn = dlsym(RTLD_NEXT, "virgl_renderer_submit_cmd");
    int ret = real_fn ? real_fn(buffer, ctx_id, ndw) : -1;

    submit_count++;
    // Check if cmd 45 was executed or after submit #3-#15
    if (!dumped_105 && submit_count >= 3 && submit_count <= 10) {
        virgl_renderer_resource_get_info_fn p_info = get_virgl_info_fn();
        struct virgl_renderer_resource_info info;
        memset(&info, 0, sizeof(info));
        if (p_info && p_info(105, &info) == 0 && info.tex_id > 0) {
            fprintf(stderr, "[TRACE_TEX] At submit #%d: found res 105 tex_id=%u %ux%u stride=%u fmt=%u\n",
                    submit_count, info.tex_id, info.width, info.height, info.stride, info.virgl_format);
            check_and_dump_res(105, "host_tex");
            dumped_105 = true;
        }
    }

    // Dump scanout 102 and 111 around submit #25 (when multiple frames have been rendered)
    static bool dumped_scanouts = false;
    if (!dumped_scanouts && submit_count >= 25) {
        fprintf(stderr, "[TRACE_TEX] At submit #%d: dumping scanout 102 and 111\n", submit_count);
        check_and_dump_res(102, "host_scanout");
        check_and_dump_res(111, "host_scanout");
        dumped_scanouts = true;
    }


    return ret;
}

