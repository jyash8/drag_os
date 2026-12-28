/* Clean-room vmwgfx shim: linux/delay.h */
#ifndef _VMWGFX_SHIM_LINUX_DELAY_H
#define _VMWGFX_SHIM_LINUX_DELAY_H

#include <linux/types.h>
void udelay(u32 us);
void mdelay(u32 ms);
void msleep(u32 ms);

#endif
