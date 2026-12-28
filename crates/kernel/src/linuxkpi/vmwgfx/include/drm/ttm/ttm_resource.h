/* Clean-room vmwgfx shim: drm/ttm/ttm_resource.h */
#ifndef _VMWGFX_SHIM_TTM_RESOURCE_H
#define _VMWGFX_SHIM_TTM_RESOURCE_H

#include <drm/ttm/ttm_device.h>
#include <drm/drm_print.h>

struct ttm_resource_manager_func {
    int (*alloc)(struct ttm_resource_manager *man,
                 struct ttm_buffer_object *bo,
                 const struct ttm_place *place,
                 struct ttm_resource **res);
    void (*free)(struct ttm_resource_manager *man, struct ttm_resource *res);
    bool (*intersects)(struct ttm_resource_manager *man,
                       struct ttm_resource *res,
                       const struct ttm_place *place,
                       size_t size);
    bool (*compatible)(struct ttm_resource_manager *man,
                       struct ttm_resource *res,
                       const struct ttm_place *place,
                       size_t size);
    void (*debug)(struct ttm_resource_manager *man, struct drm_printer *printer);
};

static inline void ttm_resource_init(struct ttm_buffer_object *bo,
                                     const struct ttm_place *place,
                                     struct ttm_resource *res) {
    (void)bo;
    if (res && place) res->mem_type = place->mem_type;
}
static inline void ttm_resource_fini(struct ttm_resource_manager *man,
                                     struct ttm_resource *res) {
    (void)man; (void)res;
}
static inline void ttm_resource_manager_init(struct ttm_resource_manager *man,
                                             struct ttm_device *bdev,
                                             size_t size) {
    (void)bdev;
    if (man) { man->use_type = true; man->size = size; }
}
static inline void ttm_set_driver_manager(struct ttm_device *bdev,
                                          int type,
                                          struct ttm_resource_manager *manager) {
    if (bdev && type >= 0 && type < TTM_NUM_MEM_TYPES)
        bdev->man_drv[type] = manager;
}
static inline void ttm_resource_manager_set_used(struct ttm_resource_manager *man, bool used) {
    if (man) man->use_type = used;
}
static inline struct ttm_resource_manager *ttm_manager_type(struct ttm_device *bdev, int type) {
    if (bdev && type >= 0 && type < TTM_NUM_MEM_TYPES)
        return bdev->man_drv[type];
    return NULL;
}
static inline int ttm_resource_manager_cleanup(struct ttm_resource_manager *man) {
    (void)man;
    return 0;
}
#include <drm/ttm/ttm_bo.h>
#define ttm_resource_manager_evict_all(bdev, man) ({ (void)(bdev); (void)(man); 0; })

#endif
