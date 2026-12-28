/* Clean-room vmwgfx shim: drm/drm_auth.h */
#ifndef _VMWGFX_SHIM_DRM_AUTH_H
#define _VMWGFX_SHIM_DRM_AUTH_H

#include <drm/drm_device.h>

struct drm_master {
    void *driver_priv;
};

static inline bool drm_is_current_master(struct drm_file *file_priv) {
    return file_priv ? file_priv->master : false;
}

#endif
