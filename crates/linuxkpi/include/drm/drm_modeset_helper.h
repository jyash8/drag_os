#ifndef _DRAGOS_DRM_MODESET_HELPER_H
#define _DRAGOS_DRM_MODESET_HELPER_H
#include <drm/drm_modeset.h>
static inline int drm_mode_config_helper_suspend(struct drm_device *dev) { (void)dev; return 0; }
static inline int drm_mode_config_helper_resume(struct drm_device *dev) { (void)dev; return 0; }
#endif
