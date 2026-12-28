/* Clean-room vmwgfx shim: linux/suspend.h */
#ifndef _VMWGFX_SHIM_LINUX_SUSPEND_H
#define _VMWGFX_SHIM_LINUX_SUSPEND_H

#include <linux/types.h>

typedef int suspend_state_t;
#define PM_SUSPEND_ON 0
#define PM_SUSPEND_MEM 3

struct notifier_block;
static inline int register_pm_notifier(struct notifier_block *nb) { (void)nb; return 0; }
static inline int unregister_pm_notifier(struct notifier_block *nb) { (void)nb; return 0; }

#endif
