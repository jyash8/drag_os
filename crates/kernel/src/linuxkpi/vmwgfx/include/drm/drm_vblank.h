/* Clean-room vmwgfx shim: drm/drm_vblank.h */
#ifndef _VMWGFX_SHIM_DRM_VBLANK_H
#define _VMWGFX_SHIM_DRM_VBLANK_H

#include <drm/drm_device.h>

struct drm_vblank_crtc {
    u64 count;
    u64 time;
    s64 framedur_ns;
    int linedur_ns;
    bool enabled;
    struct { u64 v; } seqlock;
};
static inline int drm_vblank_init(struct drm_device *dev, unsigned int num_crtcs) {
    (void)dev; (void)num_crtcs;
    return 0;
}

#endif
