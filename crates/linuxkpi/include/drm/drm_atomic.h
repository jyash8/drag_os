/* Clean-room DragOS LinuxKPI header: drm/drm_atomic.h */
#ifndef _DRAGOS_DRM_ATOMIC_H
#define _DRAGOS_DRM_ATOMIC_H

#include <drm/drm_device.h>

struct drm_atomic_state {
    struct kref refcount;
    struct drm_device *dev;
    bool allow_modeset;
    bool legacy_cursor_update;
    bool async_update;
    bool duplicated;
    void *driver_priv;
    void *acquire_ctx;
};

struct drm_atomic_state *drm_atomic_state_alloc(struct drm_device *dev);
void drm_atomic_state_get(struct drm_atomic_state *state);
void drm_atomic_state_put(struct drm_atomic_state *state);
void drm_atomic_state_clear(struct drm_atomic_state *state);
int drm_atomic_helper_check(struct drm_device *dev, struct drm_atomic_state *state);
int drm_atomic_commit(struct drm_atomic_state *state);
int drm_atomic_nonblocking_commit(struct drm_atomic_state *state);
int drm_atomic_helper_commit(struct drm_device *dev, struct drm_atomic_state *state, bool nonblock);

#endif /* _DRAGOS_DRM_ATOMIC_H */
