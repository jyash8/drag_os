/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Capability declarations (public capability numbers and the capable()
 * check the driver's ioctl path uses).
 */
#ifndef _DRAGOS_KPI_LINUX_CAPABILITY_H_
#define _DRAGOS_KPI_LINUX_CAPABILITY_H_

#include <linux/types.h>

#define CAP_NET_ADMIN		12
#define CAP_NET_RAW		13

int capable(int cap);

#endif /* _DRAGOS_KPI_LINUX_CAPABILITY_H_ */
