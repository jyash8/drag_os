/* Clean-room vmwgfx shim: linux/highmem.h */
#ifndef _VMWGFX_SHIM_LINUX_HIGHMEM_H
#define _VMWGFX_SHIM_LINUX_HIGHMEM_H

#include <linux/mm.h>

static inline void *kmap(struct page *page) { return page_address(page); }
static inline void kunmap(struct page *page) { (void)page; }
static inline void *kmap_atomic(struct page *page) { return page_address(page); }
static inline void kunmap_atomic(void *addr) { (void)addr; }
static inline void *kmap_local_page(struct page *page) { return page_address(page); }
static inline void kunmap_local(const void *addr) { (void)addr; }

#endif
