/* Clean-room DragOS LinuxKPI header: drm/ttm/ttm_bo.h */
#ifndef _DRAGOS_TTM_BO_H
#define _DRAGOS_TTM_BO_H

#include <drm/drm_gem.h>
#include <drm/ttm/ttm_device.h>
#include <drm/ttm/ttm_placement.h>
#include <linux/dma-resv.h>
#include <linux/types.h>

enum ttm_bo_type {
    ttm_bo_type_device = 0,
    ttm_bo_type_kernel = 1,
    ttm_bo_type_sg     = 2,
};

struct ttm_operation_ctx {
    bool interruptible;
    bool no_wait_gpu;
    bool gfp_retry_mayfail;
    bool allow_res_evict;
    bool force_alloc;
    u8 _pad[3];
    u64 bytes_moved;
    struct dma_resv *resv;
};

#ifndef TTM_MAX_BO_PRIORITY
#define TTM_MAX_BO_PRIORITY 4U
#endif

struct ttm_tt;

struct ttm_buffer_object {
    struct drm_gem_object base;
    struct ttm_device *bdev;
    u32 type;
    u32 page_alignment;
    struct ttm_resource *resource;
    u32 mem_type;
    u32 pin_count;
    u64 offset;
    u8 *backing;
    size_t backing_size;
    size_t backing_align;
    bool owns_backing;
    u8 _pad[3];
    u32 kmap_ref;
    void *kmap_addr;
    void (*destroy)(struct ttm_buffer_object *bo);
    struct dma_resv *resv;
    bool owns_resv;
    u8 _pad_resv[3];
    u32 priority;
    struct ttm_tt *ttm;
};

struct ttm_bo_kmap_obj {
    struct ttm_buffer_object *bo;
    void *virtual;
    bool is_iomem;
    u8 _pad[7];
};

_Static_assert(sizeof(struct ttm_operation_ctx) == 24, "ttm_operation_ctx size mismatch");
_Static_assert(__builtin_offsetof(struct ttm_buffer_object, base) == 0,
               "ttm_buffer_object.base must be at offset 0");
_Static_assert(sizeof(struct ttm_bo_kmap_obj) == 24, "ttm_bo_kmap_obj size mismatch");

int ttm_bo_init_validate(struct ttm_device *bdev,
                         struct ttm_buffer_object *bo,
                         u32 bo_type,
                         struct ttm_placement *placement,
                         u32 alignment,
                         struct ttm_operation_ctx *ctx,
                         void (*destroy)(struct ttm_buffer_object *));
void ttm_bo_put(struct ttm_buffer_object *bo);
void ttm_bo_pin(struct ttm_buffer_object *bo);
void ttm_bo_unpin(struct ttm_buffer_object *bo);
int ttm_bo_validate(struct ttm_buffer_object *bo,
                    struct ttm_placement *placement,
                    struct ttm_operation_ctx *ctx);
void ttm_bo_move_null(struct ttm_buffer_object *bo, struct ttm_resource *new_mem);
int ttm_bo_kmap(struct ttm_buffer_object *bo,
                size_t start_page,
                size_t num_pages,
                struct ttm_bo_kmap_obj *map);
void ttm_bo_kunmap(struct ttm_bo_kmap_obj *map);
struct ttm_buffer_object *ttm_bo_get(struct ttm_buffer_object *bo);
int ttm_bo_wait_ctx(struct ttm_buffer_object *bo, struct ttm_operation_ctx *ctx);
int ttm_bo_reserve(struct ttm_buffer_object *bo, bool interruptible, bool no_wait, void *ticket);
void ttm_bo_unreserve(struct ttm_buffer_object *bo);
#ifndef TTM_NO_DECL_BO_WAIT
int ttm_bo_wait(struct ttm_buffer_object *bo, bool interruptible, bool no_wait);
#endif
void ttm_bo_move_to_lru_tail(struct ttm_buffer_object *bo);
int ttm_resource_manager_evict_all(struct ttm_device *bdev, u32 mem_type);

#endif /* _DRAGOS_TTM_BO_H */
