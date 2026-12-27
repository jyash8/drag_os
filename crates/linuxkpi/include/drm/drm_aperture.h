#ifndef _DRAGOS_DRM_APERTURE_H
#define _DRAGOS_DRM_APERTURE_H
#include <drm/drm_device.h>
struct pci_dev;
static inline int drm_aperture_remove_conflicting_pci_framebuffers(struct pci_dev *pdev, const struct drm_driver *drv) {
    (void)pdev; (void)drv; return 0;
}
#define devm_drm_dev_alloc(dev, drv, type, member) ({ \
    (void)(dev); \
    (type *)drm_dev_alloc((drv), (dev)); \
})
#endif
