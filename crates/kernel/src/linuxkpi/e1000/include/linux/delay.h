/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Delay helpers: the canonical DragOS <linux/kernel.h> already declares
 * udelay/mdelay/msleep/usleep_range, so <linux/delay.h> is an alias for it
 * plus the mdelay loop macro spelling stock code uses.
 */
#ifndef _DRAGOS_KPI_LINUX_DELAY_H_
#define _DRAGOS_KPI_LINUX_DELAY_H_

#include <linux/kernel.h>

#endif /* _DRAGOS_KPI_LINUX_DELAY_H_ */
