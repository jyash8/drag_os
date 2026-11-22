#define _GNU_SOURCE
#include <stdio.h>
#include <unistd.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdbool.h>
#include <GL/gl.h>

__attribute__((constructor)) static void init(void) {
    fprintf(stderr, "[TRACE_QEMU] Loaded into PID %d\n", getpid());
    fflush(stderr);
}

void glPixelStorei(GLenum pname, GLint param) {
    static void (*orig)(GLenum, GLint) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "glPixelStorei");
    if (pname == GL_UNPACK_ROW_LENGTH || pname == GL_UNPACK_IMAGE_HEIGHT || pname == GL_UNPACK_ALIGNMENT) {
        fprintf(stderr, "[GL_PIXELSTORE] pname=0x%x param=%d\n", pname, param);
        fflush(stderr);
    }
    if (orig) orig(pname, param);
}

void glTexSubImage2D(GLenum target, GLint level, GLint xoffset, GLint yoffset, GLsizei width, GLsizei height, GLenum format, GLenum type, const void *pixels) {
    static void (*orig)(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, const void*) = NULL;
    static void (*orig_get_int)(GLenum, GLint*) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "glTexSubImage2D");
    if (!orig_get_int) orig_get_int = dlsym(RTLD_NEXT, "glGetIntegerv");
    GLint unpack_row = 0;
    if (orig_get_int) orig_get_int(GL_UNPACK_ROW_LENGTH, &unpack_row);
    fprintf(stderr, "[GL_TEXSUB] at (%d,%d) %dx%d fmt=0x%x type=0x%x unpack_row=%d pix=%p\n",
            xoffset, yoffset, width, height, format, type, unpack_row, pixels);
    fflush(stderr);
    if (orig) orig(target, level, xoffset, yoffset, width, height, format, type, pixels);
}
