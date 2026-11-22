#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <GL/gl.h>

void egl_fb_setup_for_tex(void *fb, int width, int height, uint32_t tex_id, int y0_top)
{
    static void (*orig)(void*, int, int, uint32_t, int) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "egl_fb_setup_for_tex");
    
    // Read 4 pixels from tex_id to see what is in it
    static uint32_t pix[16];
    static void (*orig_bind)(GLenum, GLuint) = NULL;
    static void (*orig_gettex)(GLenum, GLint, GLenum, GLenum, void*) = NULL;
    if (!orig_bind) orig_bind = dlsym(RTLD_NEXT, "glBindTexture");
    if (!orig_gettex) orig_gettex = dlsym(RTLD_NEXT, "glGetTexImage");
    
    uint32_t sample = 0;
    if (orig_bind && orig_gettex) {
        orig_bind(GL_TEXTURE_2D, tex_id);
        orig_gettex(GL_TEXTURE_2D, 0, GL_RGBA, GL_UNSIGNED_BYTE, pix);
        sample = pix[0];
    }

    fprintf(stderr, "[EGL_TEX_SAMPLE] tex=%u sample_px0=0x%08x\n", tex_id, sample);
    fflush(stderr);
    if (orig) orig(fb, width, height, tex_id, y0_top);
}
