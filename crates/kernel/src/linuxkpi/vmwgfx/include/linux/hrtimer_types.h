/* Clean-room vmwgfx shim: linux/hrtimer_types.h */
#ifndef _VMWGFX_SHIM_LINUX_HRTIMER_TYPES_H
#define _VMWGFX_SHIM_LINUX_HRTIMER_TYPES_H

#include <linux/types.h>

enum hrtimer_restart {
    HRTIMER_NORESTART = 0,
    HRTIMER_RESTART   = 1,
};

#ifndef CLOCK_MONOTONIC
#define CLOCK_MONOTONIC 1
#endif
#ifndef HRTIMER_MODE_REL
#define HRTIMER_MODE_REL 1
#endif

struct hrtimer {
    enum hrtimer_restart (*function)(struct hrtimer *);
    u64 expires;
    struct { s64 expires; } node;
};

#endif
