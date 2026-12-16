/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Memory-management surface the driver names. `struct page` is opaque here:
 * the DragOS kernel has no struct page in its KPI yet, so only the
 * declarations the driver's calls resolve against are provided; the
 * implementations are reported as blockers.
 */
#ifndef _DRAGOS_KPI_LINUX_MM_H_
#define _DRAGOS_KPI_LINUX_MM_H_

#include <linux/types.h>
#include <linux/pagemap.h>
#include <linux/vmalloc.h>
#include <linux/slab.h>
#include <linux/gfp.h>

#endif /* _DRAGOS_KPI_LINUX_MM_H_ */
