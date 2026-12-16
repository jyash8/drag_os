/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Virtual-memory allocation declarations. The kernel global allocator
 * backs both; definitions are a future linuxkpi addition (reported as a
 * linker blocker, not silently stubbed).
 */
#ifndef _DRAGOS_KPI_LINUX_VMALLOC_H_
#define _DRAGOS_KPI_LINUX_VMALLOC_H_

#include <linux/types.h>
#include <linux/slab.h>
#include <stddef.h>

void *vmalloc(unsigned long size);
void *vzalloc(unsigned long size);
void vfree(const void *addr);

#endif /* _DRAGOS_KPI_LINUX_VMALLOC_H_ */
