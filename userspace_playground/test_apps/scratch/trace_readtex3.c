#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <GL/gl.h>

void egl_fb_setup_for_tex(void *fb, int width, int height, uint32_t tex_id, int y0_top)
{
    static void (*orig)(void*, int, int, uint32_t, int) = NULL;
    static void (*epoxy_get_tex)(GLenum, GLint, GLenum, GLenum, void*) = NULL;
    static void (*epoxy_bind)(GLenum, GLuint) = NULL;

    if (!orig) orig = dlsym(RTLD_NEXT, "egl_fb_setup_for_tex");
    if (!epoxy_get_tex) epoxy_get_tex = dlsym(RTLD_DEFAULT, "glGetTexImage");
    if (!epoxy_bind) epoxy_bind = dlsym(RTLD_DEFAULT, "glBindTexture");

    if (orig) orig(fb, width, height, tex_id, y0_top);

    // Call after setup_for_tex when GL context is guaranteed current
    uint32_t px[16] = {0};
    if (epoxy_bind && epoxy_get_tex) {
        epoxy_bind(GL_TEXTURE_2D, tex_id);
        epoxy_get_tex(GL_TEXTURE_2D, 0, GL_RGBA, GL_UNSIGNED_BYTE, px);
    }
    fprintf(stderr, "[EGL_TEX_PIX] tex=%u px0=0x%08x px1=0x%08x px2=0x%08x\n", tex_id, px[0], px[1], px[2]);
    fflush(stderr);
}
