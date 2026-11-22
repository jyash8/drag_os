#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>

void egl_fb_setup_for_tex(void *fb, int width, int height, uint32_t tex_id, int y0_top)
{
    static void (*orig)(void*, int, int, uint32_t, int) = NULL;
    if (!orig) {
        void *h = dlopen("libqemu-ui-gtk.so", RTLD_LAZY | RTLD_NOLOAD);
        if (!h) h = dlopen("/usr/lib/qemu/ui-gtk.so", RTLD_LAZY | RTLD_GLOBAL);
        if (h) orig = dlsym(h, "egl_fb_setup_for_tex");
        if (!orig) orig = dlsym(RTLD_NEXT, "egl_fb_setup_for_tex");
    }
    fprintf(stderr, "[EGL_FB_HIT] fb=%p tex=%u %dx%d\n", fb, tex_id, width, height);
    fflush(stderr);
    if (orig) orig(fb, width, height, tex_id, y0_top);
}
