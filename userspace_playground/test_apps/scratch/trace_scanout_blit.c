#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <stdbool.h>
#include <GL/gl.h>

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

static void dump_tex_fbo(GLuint tex_id, int width, int height, const char *raw_path, const char *ppm_path) {
    typedef void (*glGenFramebuffers_fn)(GLsizei n, GLuint *framebuffers);
    typedef void (*glBindFramebuffer_fn)(GLenum target, GLuint framebuffer);
    typedef void (*glDeleteFramebuffers_fn)(GLsizei n, const GLuint *framebuffers);
    typedef void (*glFramebufferTexture2D_fn)(GLenum target, GLenum attachment, GLenum textarget, GLuint texture, GLint level);
    typedef void (*glReadPixels_fn)(GLint x, GLint y, GLsizei width, GLsizei height, GLenum format, GLenum type, void *pixels);
    typedef GLenum (*glCheckFramebufferStatus_fn)(GLenum);
    typedef GLenum (*glGetError_fn)(void);
    typedef void (*glFinish_fn)(void);

    glGenFramebuffers_fn p_glGenFramebuffers = (glGenFramebuffers_fn)resolve_gl("glGenFramebuffers");
    glBindFramebuffer_fn p_glBindFramebuffer = (glBindFramebuffer_fn)resolve_gl("glBindFramebuffer");
    glDeleteFramebuffers_fn p_glDeleteFramebuffers = (glDeleteFramebuffers_fn)resolve_gl("glDeleteFramebuffers");
    glFramebufferTexture2D_fn p_glFramebufferTexture2D = (glFramebufferTexture2D_fn)resolve_gl("glFramebufferTexture2D");
    glReadPixels_fn p_glReadPixels = (glReadPixels_fn)resolve_gl("glReadPixels");
    glCheckFramebufferStatus_fn p_glCheckFramebufferStatus = (glCheckFramebufferStatus_fn)resolve_gl("glCheckFramebufferStatus");
    glGetError_fn p_glGetError = (glGetError_fn)resolve_gl("glGetError");
    glFinish_fn p_glFinish = (glFinish_fn)resolve_gl("glFinish");

    if (!p_glGenFramebuffers || !p_glBindFramebuffer || !p_glFramebufferTexture2D || !p_glReadPixels) {
        fprintf(stderr, "[SCANOUT_BLIT] Missing GL FBO symbols!\n");
        return;
    }

    if (p_glFinish) p_glFinish();

    GLint prev_fbo = 0;
    glGetIntegerv(GL_FRAMEBUFFER_BINDING, &prev_fbo);

    GLuint fbo = 0;
    p_glGenFramebuffers(1, &fbo);
    p_glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    p_glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_id, 0);

    GLenum status = p_glCheckFramebufferStatus ? p_glCheckFramebufferStatus(GL_FRAMEBUFFER) : 0;
    GLenum err1 = p_glGetError ? p_glGetError() : 0;
    fprintf(stderr, "[SCANOUT_BLIT] FBO status for tex %u: status=0x%x err=0x%x\n", tex_id, status, err1);

    size_t size = (size_t)width * height * 4;
    uint8_t *buf = (uint8_t *)calloc(1, size);
    if (!buf) {
        p_glBindFramebuffer(GL_FRAMEBUFFER, prev_fbo);
        if (p_glDeleteFramebuffers) p_glDeleteFramebuffers(1, &fbo);
        return;
    }

    p_glReadPixels(0, 0, width, height, GL_RGBA, GL_UNSIGNED_BYTE, buf);
    GLenum err2 = p_glGetError ? p_glGetError() : 0;
    fprintf(stderr, "[SCANOUT_BLIT] readPixels tex %u: err=0x%x buf[0..4]=%u,%u,%u,%u\n",
            tex_id, err2, buf[0], buf[1], buf[2], buf[3]);

    p_glBindFramebuffer(GL_FRAMEBUFFER, prev_fbo);
    if (p_glDeleteFramebuffers) p_glDeleteFramebuffers(1, &fbo);

    FILE *f = fopen(raw_path, "wb");
    if (f) {
        fwrite(buf, 1, size, f);
        fclose(f);
        fprintf(stderr, "[SCANOUT_BLIT] Dumped %dx%d to %s\n", width, height, raw_path);
    }

    FILE *fp = fopen(ppm_path, "wb");
    if (fp) {
        fprintf(fp, "P6\n%d %d\n255\n", width, height);
        for (int y = height - 1; y >= 0; y--) {
            for (int x = 0; x < width; x++) {
                uint8_t *px = &buf[(y * width + x) * 4];
                fputc(px[0], fp);
                fputc(px[1], fp);
                fputc(px[2], fp);
            }
        }
        fclose(fp);
        fprintf(stderr, "[SCANOUT_BLIT] Dumped PPM to %s\n", ppm_path);
    }

    free(buf);
    fflush(stderr);
}

void egl_fb_setup_for_tex(void *fb, int width, int height, uint32_t tex_id, bool y_0_top) {
    static void (*orig)(void *, int, int, uint32_t, bool) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "egl_fb_setup_for_tex");

    fprintf(stderr, "[EGL_FB_SETUP] fb=%p %dx%d tex_id=%u y_0_top=%d\n", fb, width, height, tex_id, y_0_top);
    fflush(stderr);

    static int setup_count = 0;
    setup_count++;
    if (setup_count >= 2 && tex_id > 0) {
        char raw[128], ppm[128];
        snprintf(raw, sizeof(raw), "/tmp/scanout_tex_%u.raw", tex_id);
        snprintf(ppm, sizeof(ppm), "/tmp/scanout_tex_%u.ppm", tex_id);
        fprintf(stderr, "[EGL_FB_SETUP] Dumping scanout texture %u\n", tex_id);
        dump_tex_fbo(tex_id, width, height, raw, ppm);
    }

    if (orig) orig(fb, width, height, tex_id, y_0_top);
}

void gd_egl_scanout_flush(void *dcl, uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
    static void (*orig)(void *, uint32_t, uint32_t, uint32_t, uint32_t) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "gd_egl_scanout_flush");

    fprintf(stderr, "[GD_EGL_FLUSH] dcl=%p rect=[%u,%u %ux%u]\n", dcl, x, y, w, h);
    fflush(stderr);

    if (orig) orig(dcl, x, y, w, h);
}
