/* Clean-room vmwgfx shim: linux/sched/signal.h */
#ifndef _VMWGFX_SHIM_LINUX_SCHED_SIGNAL_H
#define _VMWGFX_SHIM_LINUX_SCHED_SIGNAL_H

#include <linux/types.h>

static inline int signal_pending(void *p) { (void)p; return 0; }
static inline int fatal_signal_pending(void *p) { (void)p; return 0; }

#endif
