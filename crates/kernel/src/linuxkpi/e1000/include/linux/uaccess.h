/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * User-copy declarations. The driver includes the header but (in this
 * version) performs no user copies itself - the ethtool core does. Kept
 * as declarations only, never faked.
 */
#ifndef _DRAGOS_KPI_LINUX_UACCESS_H_
#define _DRAGOS_KPI_LINUX_UACCESS_H_

#include <linux/types.h>
#include <stddef.h>

unsigned long copy_to_user(void *to, const void *from, unsigned long n);
unsigned long copy_from_user(void *to, const void *from, unsigned long n);
int access_ok(const void *addr, unsigned long size);

#endif /* _DRAGOS_KPI_LINUX_UACCESS_H_ */
