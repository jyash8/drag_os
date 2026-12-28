/* Clean-room vmwgfx shim: linux/cc_platform.h */
#ifndef _VMWGFX_SHIM_LINUX_CC_PLATFORM_H
#define _VMWGFX_SHIM_LINUX_CC_PLATFORM_H

#include <linux/types.h>

enum cc_attr {
    CC_ATTR_MEM_ENCRYPT = 0,
    CC_ATTR_GUEST_MEM_ENCRYPT = 1,
    CC_ATTR_GUEST_STATE_ENCRYPT = 2,
};

static inline bool cc_platform_has(enum cc_attr attr) { (void)attr; return false; }

#endif
