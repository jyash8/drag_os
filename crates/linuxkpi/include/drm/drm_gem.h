/* Clean-room DragOS LinuxKPI header: drm/drm_gem.h */
#ifndef _DRAGOS_DRM_GEM_H
#define _DRAGOS_DRM_GEM_H

#include <drm/drm_device.h>

struct dma_resv;
struct dma_buf_attachment;
struct drm_gem_object_funcs;

struct drm_gem_object {
    struct kref refcount;
    struct drm_device *dev;
    size_t size;
    u32 handle_count;
    u32 _pad;
    struct dma_resv *resv;
    const struct drm_gem_object_funcs *funcs;
    u64 vma_node;
    struct dma_buf_attachment *import_attach;
    void *dma_buf;
};

int drm_gem_private_object_init(struct drm_device *dev, struct drm_gem_object *obj, size_t size);
int drm_gem_object_init(struct drm_device *dev, struct drm_gem_object *obj, size_t size);
void drm_gem_object_get(struct drm_gem_object *obj);
void drm_gem_object_put(struct drm_gem_object *obj);
void drm_gem_object_release(struct drm_gem_object *obj);
int drm_gem_handle_create(struct drm_file *file_priv, struct drm_gem_object *obj, u32 *handlep);
struct drm_gem_object *drm_gem_object_lookup(struct drm_file *file_priv, u32 handle);
int drm_gem_handle_delete(struct drm_file *file_priv, u32 handle);

#endif /* _DRAGOS_DRM_GEM_H */
