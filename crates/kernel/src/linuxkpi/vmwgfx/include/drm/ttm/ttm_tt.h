/* Clean-room vmwgfx shim: drm/ttm/ttm_tt.h */
#ifndef _VMWGFX_SHIM_TTM_TT_H
#define _VMWGFX_SHIM_TTM_TT_H

#include <drm/ttm/ttm_device.h>
#include <linux/mm.h>

struct ttm_tt {
    struct page **pages;
    u32 page_flags;
    u32 num_pages;
    void *dma_address;
    struct sg_table *sg;
};

#define TTM_TT_FLAG_SWAPPED       (1U << 0)
#define TTM_TT_FLAG_ZERO_ALLOC    (1U << 1)
#define TTM_TT_FLAG_EXTERNAL      (1U << 2)
#define TTM_TT_FLAG_EXTERNAL_MAPPABLE (1U << 3)
#define TTM_TT_FLAG_DECRYPTED     (1U << 4)
#define TTM_TT_FLAG_PRIV_POPULATED (1U << 31)

static inline int ttm_tt_init(struct ttm_tt *ttm, struct ttm_buffer_object *bo,
                              u32 page_flags, u32 caching, unsigned long extra_pages) {
    (void)ttm; (void)bo; (void)page_flags; (void)caching; (void)extra_pages;
    return 0;
}
static inline void ttm_tt_fini(struct ttm_tt *ttm) { (void)ttm; }

#endif
