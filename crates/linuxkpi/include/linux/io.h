/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * I/O declarations written from the public Linux kernel API surface
 * (`include/linux/io.h`, `asm/io.h`). No upstream kernel source text is
 * reproduced.
 *
 * Model: ioremap is the HHDM mapping (AGENTS.md 16.5) -- permanent,
 * cacheable, never freed (iounmap is a no-op). MMIO accessors are
 * volatile natural-width loads/stores; the caller guarantees the
 * address is a mapped, naturally aligned register. Port I/O forwards to
 * the kernel's x86 primitives.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_IO_H_
#define _DRAGOS_LINUXKPI_LINUX_IO_H_

#include <linux/types.h>
#include <stddef.h>

/* Map `size` bytes of physical address space for CPU access. Returns
 * HHDM_BASE + phys_addr, or NULL on address overflow. The mapping is
 * permanent: iounmap frees nothing. */
void *ioremap(unsigned long phys_addr, unsigned long size);

/* Write-combining variant; identical to ioremap in this KPI (the HHDM
 * mapping's cache attributes cannot be changed per range yet). */
void *ioremap_wc(unsigned long phys_addr, unsigned long size);

/* Release a mapping from ioremap/pci_iomap. Documented no-op under the
 * HHDM model; accepts any pointer, including NULL. */
void iounmap(void *addr);

/* MMIO accessors: volatile loads/stores of the natural width. `addr`
 * must be a mapped, naturally aligned register or I/O buffer. */
u8 readb(const void *addr);
u16 readw(const void *addr);
u32 readl(const void *addr);
u64 readq(const void *addr);

void writeb(u8 value, void *addr);
void writew(u16 value, void *addr);
void writel(u32 value, void *addr);
void writeq(u64 value, void *addr);

/* Relaxed variants: the same accesses on x86 (no weaker instruction to
 * emit); provided for source compatibility. */
u8 readb_relaxed(const void *addr);
u16 readw_relaxed(const void *addr);
u32 readl_relaxed(const void *addr);
u64 readq_relaxed(const void *addr);
void writeb_relaxed(u8 value, void *addr);
void writew_relaxed(u16 value, void *addr);
void writel_relaxed(u32 value, void *addr);
void writeq_relaxed(u64 value, void *addr);

/* Copy to/from an MMIO region with volatile accesses. Source and
 * destination must not overlap and must both cover `count` bytes. */
void memcpy_fromio(void *dst, const void *src, size_t count);
void memcpy_toio(void *dst, const void *src, size_t count);
void memset_io(void *dst, int value, size_t count);

/* Port I/O (x86). Value-first for the output helpers, as in Linux. */
u8 inb(unsigned short port);
u16 inw(unsigned short port);
u32 inl(unsigned short port);
void outb(u8 value, unsigned short port);
void outw(u16 value, unsigned short port);
void outl(u32 value, unsigned short port);

#ifndef mb
#define mb()  __asm__ __volatile__("mfence" ::: "memory")
#define rmb() __asm__ __volatile__("lfence" ::: "memory")
#define wmb() __asm__ __volatile__("sfence" ::: "memory")
#endif
#endif /* _DRAGOS_LINUXKPI_LINUX_IO_H_ */
