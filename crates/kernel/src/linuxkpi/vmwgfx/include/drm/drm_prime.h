/* Clean-room vmwgfx shim: drm/drm_prime.h */
#ifndef _VMWGFX_SHIM_DRM_PRIME_H
#define _VMWGFX_SHIM_DRM_PRIME_H

#include <drm/drm_gem.h>
#include <linux/dma-buf.h>

static inline int drm_gem_prime_fd_to_handle(struct drm_device *dev,
                                             struct drm_file *file_priv,
                                             int prime_fd, u32 *handle) {
    (void)dev; (void)file_priv; (void)prime_fd;
    if (handle) *handle = 0;
    return -95; /* -EOPNOTSUPP */
}
static inline int drm_gem_prime_handle_to_fd(struct drm_device *dev,
                                             struct drm_file *file_priv,
                                             u32 handle, u32 flags, int *prime_fd) {
    (void)dev; (void)file_priv; (void)handle; (void)flags;
    if (prime_fd) *prime_fd = -1;
    return -95; /* -EOPNOTSUPP */
}

#endif
