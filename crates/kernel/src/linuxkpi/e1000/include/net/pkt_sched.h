/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Traffic-control declarations the driver's header list names. The
 * e1000 driver only needs the types pulled in by <linux/netdevice.h>;
 * qdisc internals are not used.
 */
#ifndef _DRAGOS_KPI_NET_PKT_SCHED_H_
#define _DRAGOS_KPI_NET_PKT_SCHED_H_

#include <linux/netdevice.h>

struct Qdisc;

#endif /* _DRAGOS_KPI_NET_PKT_SCHED_H_ */
