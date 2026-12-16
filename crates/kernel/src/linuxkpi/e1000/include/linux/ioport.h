/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * I/O-port resource declarations. The canonical KPI <linux/pci.h> owns the
 * IORESOURCE_* flags and BAR queries; this header adds the legacy
 * request/release region names the driver's probe uses.
 */
#ifndef _DRAGOS_KPI_LINUX_IOPORT_H_
#define _DRAGOS_KPI_LINUX_IOPORT_H_

#include <linux/types.h>
#include <linux/pci.h>

struct resource {
	resource_size_t start;
	resource_size_t end;
	const char *name;
	unsigned long flags;
};

#define IORESOURCE_BITS		0x000000ff

struct resource *request_mem_region(unsigned long start, unsigned long len,
				   const char *name);
void release_mem_region(unsigned long start, unsigned long len);
struct resource *request_region(unsigned long start, unsigned long len,
				const char *name);
void release_region(unsigned long start, unsigned long len);

#endif /* _DRAGOS_KPI_LINUX_IOPORT_H_ */
