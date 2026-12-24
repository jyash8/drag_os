/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Opaque page descriptor. The DragOS KPI does not expose a page model yet,
 * so `struct page` is a forward-only placeholder that lets the driver's
 * pointer types and declarations compile; any dereference is a blocker.
 */
#ifndef _DRAGOS_KPI_LINUX_MM_TYPES_H_
#define _DRAGOS_KPI_LINUX_MM_TYPES_H_

#include <linux/types.h>

struct page;

#endif /* _DRAGOS_KPI_LINUX_MM_TYPES_H_ */
