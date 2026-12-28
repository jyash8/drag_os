/* Clean-room vmwgfx shim: drm/drm_print.h */
#ifndef _VMWGFX_SHIM_DRM_PRINT_H
#define _VMWGFX_SHIM_DRM_PRINT_H

struct drm_printer {
    void (*printfn)(struct drm_printer *p, const char *fmt, ...);
    void *arg;
};

#endif
