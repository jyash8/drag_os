/* Clean-room vmwgfx shim: linux/hrtimer_types.h */
#ifndef _VMWGFX_SHIM_LINUX_HRTIMER_TYPES_H
#define _VMWGFX_SHIM_LINUX_HRTIMER_TYPES_H

#include <linux/types.h>

enum hrtimer_restart {
    HRTIMER_NORESTART = 0,
    HRTIMER_RESTART   = 1,
};

struct hrtimer {
    enum hrtimer_restart (*function)(struct hrtimer *);
    u64 expires;
};

#endif
