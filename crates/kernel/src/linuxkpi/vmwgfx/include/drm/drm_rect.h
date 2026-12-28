/* Clean-room vmwgfx shim: drm/drm_rect.h */
#ifndef _VMWGFX_SHIM_DRM_RECT_H
#define _VMWGFX_SHIM_DRM_RECT_H

#include <linux/types.h>

struct drm_rect {
    int x1, y1, x2, y2;
};

static inline int drm_rect_width(const struct drm_rect *r) { return r->x2 - r->x1; }
static inline int drm_rect_height(const struct drm_rect *r) { return r->y2 - r->y1; }
static inline bool drm_rect_visible(const struct drm_rect *r) {
    return drm_rect_width(r) > 0 && drm_rect_height(r) > 0;
}

#endif
