/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * x86 port I/O and MMIO aliases. The canonical DragOS <linux/io.h> owns the
 * real accessors; this header adds the asm/io.h spellings the driver uses
 * (ioread16_rep/iowrite16_rep for the flash path, and phys_to_virt for the
 * GBE config window macro).
 */
#ifndef _DRAGOS_KPI_ASM_IO_H_
#define _DRAGOS_KPI_ASM_IO_H_

#include <linux/io.h>
#include <linux/types.h>

/* Translate a physical address to a CPU address (HHDM on DragOS). The
 * kernel-side definition lives in linuxkpi/io.rs. */
void *phys_to_virt(unsigned long address);
unsigned long virt_to_phys(volatile void *address);

/* Port-I/O block helpers (public <asm/io.h> surface). */
static __inline__ u8 ioread8(const void *addr)
{
	return readb(addr);
}

static __inline__ u16 ioread16(const void *addr)
{
	return readw(addr);
}

static __inline__ u32 ioread32(const void *addr)
{
	return readl(addr);
}

static __inline__ void iowrite8(u8 value, void *addr)
{
	writeb(value, addr);
}

static __inline__ void iowrite16(u16 value, void *addr)
{
	writew(value, addr);
}

static __inline__ void iowrite32(u32 value, void *addr)
{
	writel(value, addr);
}

/* Repeated port/memory I/O. Declared here; the kernel-side definitions are
 * a future linuxkpi/io.rs addition (reported as a blocker). */
void ioread16_rep(void *addr, void *buf, unsigned long count);
void iowrite16_rep(void *addr, const void *buf, unsigned long count);

/* MMIO write barrier: no-op on x86 (posted writes are ordered by the
 * subsequent MMIO read the driver performs anyway). */
#define mmiowb()	do { } while (0)

#endif /* _DRAGOS_KPI_ASM_IO_H_ */
