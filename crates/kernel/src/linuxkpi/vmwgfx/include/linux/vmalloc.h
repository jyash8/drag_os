/* Clean-room vmwgfx shim: linux/vmalloc.h */
#ifndef _VMWGFX_SHIM_LINUX_VMALLOC_H
#define _VMWGFX_SHIM_LINUX_VMALLOC_H

#include <linux/slab.h>
#include <linux/types.h>

void *vzalloc(size_t size);
void vfree(const void *addr);
static inline void *vmalloc(size_t size) { return vzalloc(size); }

#endif
