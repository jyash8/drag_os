/* Clean-room vmwgfx shim: drm/drm_gem_ttm_helper.h */
#ifndef _VMWGFX_SHIM_DRM_GEM_TTM_HELPER_H
#define _VMWGFX_SHIM_DRM_GEM_TTM_HELPER_H

#include <drm/drm_gem.h>
#include <drm/ttm/ttm_bo.h>

static inline void drm_gem_ttm_print_info(struct drm_printer *p, unsigned int indent,
                                          const struct drm_gem_object *gem) {
    (void)p; (void)indent; (void)gem;
}
static inline struct ttm_buffer_object *drm_gem_ttm_of_gem(struct drm_gem_object *gem_obj) {
    return (struct ttm_buffer_object *)gem_obj;
}

#endif
