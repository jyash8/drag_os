#define _GNU_SOURCE
#include <stdio.h>
#include <dlfcn.h>
#include <unistd.h>
#include <stdint.h>

int virgl_renderer_create_fence(int client_fence_id, uint32_t ctx_id) {
    static int (*orig)(int, uint32_t) = NULL;
    if (!orig) orig = dlsym(RTLD_NEXT, "virgl_renderer_create_fence");
    return orig ? orig(client_fence_id, ctx_id) : 0;
}
