#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>

void egl_fb_setup_for_tex(void *fb, int width, int height, uint32_t tex_id, int y0_top)
{
    static void (*orig)(void*, int, int, uint32_t, int) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "egl_fb_setup_for_tex");
    fprintf(stderr, "[EGL_FB] setup_for_tex fb=%p %dx%d tex=%u y0_top=%d\n", fb, width, height, tex_id, y0_top);
    fflush(stderr);
    if (orig) orig(fb, width, height, tex_id, y0_top);
}

void egl_fb_blit(void *dst, void *src, int flip)
{
    static void (*orig)(void*, void*, int) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "egl_fb_blit");
    fprintf(stderr, "[EGL_FB] blit dst=%p src=%p flip=%d\n", dst, src, flip);
    fflush(stderr);
    if (orig) orig(dst, src, flip);
}
