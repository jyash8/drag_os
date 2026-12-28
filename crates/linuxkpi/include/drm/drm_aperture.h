#ifndef _DRAGOS_DRM_APERTURE_H
#define _DRAGOS_DRM_APERTURE_H
#include <drm/drm_device.h>
struct pci_dev;
static inline int drm_aperture_remove_conflicting_pci_framebuffers(struct pci_dev *pdev, const struct drm_driver *drv) {
    (void)pdev; (void)drv; return 0;
}
/* Allocate a zeroed driver object carrying an embedded drm_device at
 * `member_offset`. The object is released with the parent device. */
void *drm_devm_alloc(void *dev, const struct drm_driver *drv, size_t size, size_t member_offset);
#define devm_drm_dev_alloc(dev, drv, type, member) \
    ((type *)drm_devm_alloc((void *)(dev), (drv), sizeof(type), offsetof(type, member)))
#endif
