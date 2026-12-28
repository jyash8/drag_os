/* Clean-room vmwgfx shim: drm/drm_vblank.h */
#ifndef _VMWGFX_SHIM_DRM_VBLANK_H
#define _VMWGFX_SHIM_DRM_VBLANK_H

#include <drm/drm_device.h>

struct drm_vblank_crtc;
static inline int drm_vblank_init(struct drm_device *dev, unsigned int num_crtcs) {
    (void)dev; (void)num_crtcs;
    return 0;
}

#endif
