/*
 * DragOS LinuxKPI shim header for the vendored Linux e1000 driver.
 *
 * Clean-room: written from the public Linux kernel API surface named by
 * the unmodified driver. No upstream kernel source text is reproduced.
 *
 * Page-cache-ish helpers the driver names (page_address, virt_to_page).
 * `struct page` is opaque in the DragOS KPI (no page model exposed yet);
 * declarations only, implementations are reported blockers.
 */
#ifndef _DRAGOS_KPI_LINUX_PAGEMAP_H_
#define _DRAGOS_KPI_LINUX_PAGEMAP_H_

#include <linux/types.h>
#include <linux/mm_types.h>

#ifndef PAGE_SIZE
#define PAGE_SIZE 4096
#endif
#ifndef PAGE_SHIFT
#define PAGE_SHIFT 12
#endif

void *page_address(const struct page *page);
struct page *virt_to_page(const void *addr);
struct page *pfn_to_page(unsigned long pfn);
unsigned long page_to_pfn(const struct page *page);

/* Page allocator subset (mm.h upstream): declared only. */
struct page *alloc_page(gfp_t gfp_mask);
void __free_page(struct page *page);
void put_page(struct page *page);
#define free_page(addr) __free_page(addr)

#define PAGE_ALIGN(addr) ALIGN(addr, 4096)

#endif /* _DRAGOS_KPI_LINUX_PAGEMAP_H_ */
