/* Clean-room vmwgfx shim: linux/dmapool.h */
#ifndef _VMWGFX_SHIM_LINUX_DMAPOOL_H
#define _VMWGFX_SHIM_LINUX_DMAPOOL_H

#include <linux/types.h>
#include <linux/slab.h>

struct dma_pool;
static inline struct dma_pool *dma_pool_create(const char *name, void *dev,
                                               size_t size, size_t align, size_t boundary) {
    (void)name; (void)dev; (void)size; (void)align; (void)boundary;
    return NULL;
}
static inline void dma_pool_destroy(struct dma_pool *pool) { (void)pool; }
static inline void *dma_pool_alloc(struct dma_pool *pool, gfp_t flags, dma_addr_t *handle) {
    (void)pool; (void)flags;
    if (handle) *handle = 0;
    return NULL;
}
static inline void *dma_pool_zalloc(struct dma_pool *pool, gfp_t flags, dma_addr_t *handle) {
    return dma_pool_alloc(pool, flags, handle);
}
static inline void dma_pool_free(struct dma_pool *pool, void *vaddr, dma_addr_t addr) {
    (void)pool; (void)vaddr; (void)addr;
}

#endif
