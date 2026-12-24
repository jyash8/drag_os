/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Allocation-flag forward: the canonical KPI declares gfp_t and the GFP_*
 * constants in <linux/slab.h>; stock code includes <linux/gfp.h>.
 */
#ifndef _DRAGOS_KPI_LINUX_GFP_H_
#define _DRAGOS_KPI_LINUX_GFP_H_

#include <linux/slab.h>

#endif /* _DRAGOS_KPI_LINUX_GFP_H_ */
