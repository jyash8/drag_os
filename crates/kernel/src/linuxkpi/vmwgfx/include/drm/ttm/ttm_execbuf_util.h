/* Clean-room vmwgfx shim: drm/ttm/ttm_execbuf_util.h */
#ifndef _VMWGFX_SHIM_TTM_EXECBUF_UTIL_H
#define _VMWGFX_SHIM_TTM_EXECBUF_UTIL_H

#include <drm/ttm/ttm_bo.h>
#include <linux/list.h>

struct ttm_validate_buffer {
    struct list_head head;
    struct ttm_buffer_object *bo;
    u32 num_shared;
};

struct ww_acquire_ctx {
    u32 stamp;
};

static inline void ttm_eu_backoff_reservation(struct ww_acquire_ctx *ticket, struct list_head *list) {
    (void)ticket; (void)list;
}
static inline int ttm_eu_reserve_buffers(struct ww_acquire_ctx *ticket, struct list_head *list,
                                         bool intr, struct list_head *dups) {
    (void)ticket; (void)list; (void)intr; (void)dups;
    return 0;
}
static inline void ttm_eu_fence_buffer_objects(struct ww_acquire_ctx *ticket, struct list_head *list,
                                               struct dma_fence *fence) {
    (void)ticket; (void)list; (void)fence;
}

#endif
