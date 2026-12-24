/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 */
#ifndef _DRAGOS_KPI_LINUX_PREFETCH_H_
#define _DRAGOS_KPI_LINUX_PREFETCH_H_

#define prefetch(x)		__builtin_prefetch(x)
#define prefetchw(x)		__builtin_prefetch((x), 1)

#endif /* _DRAGOS_KPI_LINUX_PREFETCH_H_ */
