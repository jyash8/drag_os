#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>
#include <GL/gl.h>

void glBindTexture(GLenum target, GLuint texture) {
    static void (*orig)(GLenum, GLuint) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "glBindTexture");
    if (texture == 2 || texture == 9 || texture == 0) {
        fprintf(stderr, "[GL_BIND] target=0x%x tex=%u\n", target, texture);
        fflush(stderr);
    }
    if (orig) orig(target, texture);
}

void glDrawArrays(GLenum mode, GLint first, GLsizei count) {
    static void (*orig)(GLenum, GLint, GLsizei) = NULL;
    static void (*orig_get_int)(GLenum, GLint*) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "glDrawArrays");
    if (!orig_get_int) orig_get_int = dlsym(RTLD_NEXT, "glGetIntegerv");
    GLint cur_tex = 0;
    if (orig_get_int) orig_get_int(GL_TEXTURE_BINDING_2D, &cur_tex);
    fprintf(stderr, "[GL_DRAW] mode=0x%x count=%d cur_tex=%d\n", mode, count, cur_tex);
    fflush(stderr);
    if (orig) orig(mode, first, count);
}
