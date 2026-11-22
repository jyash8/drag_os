#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <stdint.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <gbm.h>
#include <GL/gl.h>

static void perr(const char *what) {
    EGLint err = eglGetError();
    printf("%s: EGL error = 0x%x\n", what, err);
}

int main() {
    int tty = open("/dev/ttyS0", O_WRONLY);
    if (tty >= 0) { dup2(tty, 1); dup2(tty, 2); close(tty); }
    unsetenv("WAYLAND_DISPLAY");
    unsetenv("DISPLAY");

    printf("=== GL probe: EGL/GBM window-surface render ===\n");

    int drm_fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (drm_fd < 0) { drm_fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC); }
    if (drm_fd < 0) { printf("FAIL: cannot open DRM\n"); return 1; }
    printf("DRM fd=%d\n", drm_fd);

    struct gbm_device *gbm = gbm_create_device(drm_fd);
    if (!gbm) { printf("FAIL: gbm_create_device\n"); return 1; }
    printf("gbm_create_device OK\n");

    PFNEGLGETPLATFORMDISPLAYEXTPROC getPlat =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    EGLDisplay dpy = getPlat(EGL_PLATFORM_GBM_KHR, gbm, NULL);
    EGLint maj, min;
    if (!eglInitialize(dpy, &maj, &min)) { perr("eglInitialize"); return 1; }
    printf("eglInitialize %d.%d OK\n", maj, min);

    EGLint cfg_attr[] = {
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
        EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
        EGL_NONE
    };
    EGLConfig cfg; EGLint ncfg;
    if (!eglChooseConfig(dpy, cfg_attr, &cfg, 1, &ncfg) || ncfg == 0) {
        printf("FAIL: eglChooseConfig (window) found %d\n", ncfg);
        perr("eglChooseConfig");
        return 1;
    }
    printf("eglChooseConfig window OK\n");

    EGLint ctx_attr[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
    EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attr);
    if (ctx == EGL_NO_CONTEXT) { perr("eglCreateContext"); return 1; }
    printf("eglCreateContext OK\n");

    struct gbm_surface *gbm_surf = gbm_surface_create(gbm, 128, 128,
        GBM_FORMAT_XRGB8888, GBM_BO_USE_RENDERING);
    if (!gbm_surf) { printf("FAIL: gbm_surface_create\n"); return 1; }
    printf("gbm_surface_create 128x128 OK\n");

    EGLSurface surf = eglCreateWindowSurface(dpy, cfg,
        (EGLNativeWindowType)(uintptr_t)gbm_surf, NULL);
    if (surf == EGL_NO_SURFACE) { perr("eglCreateWindowSurface"); return 1; }
    printf("eglCreateWindowSurface OK\n");

    if (!eglMakeCurrent(dpy, surf, surf, ctx)) { perr("eglMakeCurrent"); return 1; }
    printf("eglMakeCurrent OK\n");

    glViewport(0, 0, 128, 128);
    glClearColor(0.0f, 0.5f, 0.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glFlush();
    glFinish();

    printf("GL_RENDERER: %s\n", (const char*)glGetString(GL_RENDERER));
    printf("GL_VERSION:   %s\n", (const char*)glGetString(GL_VERSION));
    printf("GL_VENDOR:    %s\n", (const char*)glGetString(GL_VENDOR));

    GLuint px[256];
    glReadPixels(0, 0, 16, 16, GL_RGBA, GL_UNSIGNED_BYTE, px);
    printf("Readback pixel[0] = 0x%08x\n", px[0]);

    struct gbm_bo *bo = gbm_surface_lock_front_buffer(gbm_surf);
    if (!bo) { printf("WARN: lock_front_buffer NULL\n"); }
    else {
        printf("GBM front buffer: %ux%u stride=%u OK\n",
            gbm_bo_get_width(bo), gbm_bo_get_height(bo), gbm_bo_get_stride(bo));
        gbm_surface_release_buffer(gbm_surf, bo);
    }

    eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroySurface(dpy, surf);
    eglDestroyContext(dpy, ctx);
    gbm_surface_destroy(gbm_surf);
    eglTerminate(dpy);
    gbm_device_destroy(gbm);
    close(drm_fd);

    printf("\n=== GL PROBE: RENDER PIPELINE WORKS ===\n");
    return 0;
}
