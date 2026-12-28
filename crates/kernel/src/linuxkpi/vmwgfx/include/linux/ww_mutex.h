/* Clean-room vmwgfx shim: linux/ww_mutex.h */
#ifndef _VMWGFX_SHIM_LINUX_WW_MUTEX_H
#define _VMWGFX_SHIM_LINUX_WW_MUTEX_H

#include <linux/mutex.h>
#include <linux/types.h>

struct ww_class {
    const char *name;
    u32 stamp;
};

struct ww_mutex {
    struct mutex base;
    void *ctx;
};

#ifndef _VMWGFX_WW_ACQUIRE_CTX_DEFINED
#define _VMWGFX_WW_ACQUIRE_CTX_DEFINED
#endif

static inline void ww_acquire_init(struct ww_acquire_ctx *ctx, struct ww_class *ww_class) {
    (void)ww_class;
    if (ctx) ctx->stamp = 0;
}
static inline void ww_acquire_done(struct ww_acquire_ctx *ctx) { (void)ctx; }
static inline void ww_acquire_fini(struct ww_acquire_ctx *ctx) { (void)ctx; }
static inline int ww_mutex_lock(struct ww_mutex *lock, struct ww_acquire_ctx *ctx) {
    (void)ctx;
    mutex_lock(&lock->base);
    return 0;
}
static inline void ww_mutex_unlock(struct ww_mutex *lock) { mutex_unlock(&lock->base); }

#endif
