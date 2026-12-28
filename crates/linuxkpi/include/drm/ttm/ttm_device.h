/* Clean-room DragOS LinuxKPI header: drm/ttm/ttm_device.h */
#ifndef _DRAGOS_TTM_DEVICE_H
#define _DRAGOS_TTM_DEVICE_H

#include <drm/ttm/ttm_placement.h>
#include <linux/types.h>

struct ttm_buffer_object;
struct ttm_operation_ctx;
struct ttm_resource_manager;
struct ttm_resource;
struct ttm_device;
struct ttm_tt;

struct ttm_range_man_state;

struct ttm_resource_manager {
    bool use_type;
    bool use_tt;
    u8 _pad[6];
    u64 size;
    u64 usage;
    struct ttm_range_man_state *state;
    const void *func;
};

struct ttm_bus_placement {
    u64 offset;
    u32 caching;
    bool is_iomem;
    u8 _pad[3];
};

struct ttm_resource {
    u64 start;
    size_t size;
    u32 mem_type;
    u32 placement;
    u64 bus_addr;
    struct ttm_buffer_object *bo;
    struct ttm_resource_manager *man;
    struct ttm_bus_placement bus;
};

struct ttm_device_funcs {
    void (*evict_flags)(struct ttm_buffer_object *bo, struct ttm_placement *placement);
    int (*move)(struct ttm_buffer_object *bo,
                bool evict,
                struct ttm_operation_ctx *ctx,
                struct ttm_resource *new_mem,
                struct ttm_place *hop);
    void (*delete_mem_notify)(struct ttm_buffer_object *bo);
    int (*io_mem_reserve)(struct ttm_device *bdev, struct ttm_resource *mem);
    void (*io_mem_free)(struct ttm_device *bdev, struct ttm_resource *mem);
    int (*ttm_tt_populate)(struct ttm_device *bdev, struct ttm_tt *ttm, struct ttm_operation_ctx *ctx);
    struct ttm_tt *(*ttm_tt_create)(struct ttm_buffer_object *bo, u32 page_flags);
    void (*ttm_tt_unpopulate)(struct ttm_device *bdev, struct ttm_tt *ttm);
    void (*ttm_tt_destroy)(struct ttm_device *bdev, struct ttm_tt *ttm);
    bool (*eviction_valuable)(struct ttm_buffer_object *bo, const struct ttm_place *place);
    void (*swap_notify)(struct ttm_buffer_object *bo);
};

struct ttm_device {
    const struct ttm_device_funcs *funcs;
    void *dev_mapping;
    void *vma_manager;
    struct ttm_resource_manager *man_drv[TTM_NUM_MEM_TYPES];
    bool use_dma_alloc;
    bool use_dma32;
    u8 _pad[6];
    void *pool;
};

_Static_assert(sizeof(struct ttm_resource_manager) == 40, "ttm_resource_manager size mismatch");
_Static_assert(sizeof(struct ttm_resource) == 64, "ttm_resource size mismatch");
_Static_assert(sizeof(struct ttm_device_funcs) == 88, "ttm_device_funcs size mismatch");
_Static_assert(sizeof(struct ttm_device) == 104, "ttm_device size mismatch");

int ttm_device_init(struct ttm_device *bdev,
                    const struct ttm_device_funcs *funcs,
                    void *dev,
                    void *mapping,
                    void *vma_manager,
                    bool use_dma_alloc,
                    bool use_dma32);
void ttm_device_fini(struct ttm_device *bdev);

int ttm_range_man_init(struct ttm_device *bdev, u32 mem_type, bool use_tt, u64 size);
int ttm_range_man_fini(struct ttm_device *bdev, u32 mem_type);

int ttm_resource_alloc(struct ttm_buffer_object *bo,
                       const struct ttm_place *place,
                       struct ttm_resource **res_out);
void ttm_resource_free(struct ttm_buffer_object *bo, struct ttm_resource **res_slot);

#endif /* _DRAGOS_TTM_DEVICE_H */
