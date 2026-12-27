/* Clean-room DragOS LinuxKPI header: drm/drm_gem_vram_helper.h */
#ifndef _DRAGOS_DRM_GEM_VRAM_HELPER_H
#define _DRAGOS_DRM_GEM_VRAM_HELPER_H

#include <drm/drm_gem.h>

struct drm_gem_vram_object {
    struct drm_gem_object bo;
    s64 offset;
    u32 pin_count;
    u32 map_count;
    void *kmap_addr;
    u8 *backing;
    size_t backing_layout_size;
    size_t backing_layout_align;
    bool owns_backing;
};

struct drm_gem_vram_object *drm_gem_vram_create(struct drm_device *dev, size_t size, size_t pg_align);
void drm_gem_vram_put(struct drm_gem_vram_object *gbo);
void drm_gem_vram_free(struct drm_gem_vram_object *gbo);
int drm_gem_vram_pin(struct drm_gem_vram_object *gbo, u64 pl_flag);
int drm_gem_vram_unpin(struct drm_gem_vram_object *gbo);
s64 drm_gem_vram_offset(struct drm_gem_vram_object *gbo);
void *drm_gem_vram_kmap(struct drm_gem_vram_object *gbo, bool *is_iomem);
void drm_gem_vram_kunmap(struct drm_gem_vram_object *gbo);
void *drm_gem_vram_vmap(struct drm_gem_vram_object *gbo);
void drm_gem_vram_vunmap(struct drm_gem_vram_object *gbo);
size_t drm_gem_vram_size(const struct drm_gem_vram_object *gbo);

static inline int drmm_vram_helper_init(struct drm_device *dev, unsigned long vram_base, size_t vram_size) {
    (void)dev; (void)vram_base; (void)vram_size; return 0;
}
static inline struct drm_gem_vram_object *drm_gem_vram_of_gem(struct drm_gem_object *gem) { return container_of(gem, struct drm_gem_vram_object, bo); }
#ifndef DRM_GEM_VRAM_DRIVER
#define DRM_GEM_VRAM_DRIVER .gem_free_object = NULL
#endif
#endif /* _DRAGOS_DRM_GEM_VRAM_HELPER_H */
