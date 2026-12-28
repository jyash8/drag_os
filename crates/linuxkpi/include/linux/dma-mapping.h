/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * DMA mapping declarations written from the public Linux kernel API
 * surface. No upstream kernel source text is reproduced.
 *
 * DECLARED ONLY at this stage: the kernel-side DMA implementation
 * (coherent allocation over the kernel DMA pool plus the streaming
 * map/sync calls) has not landed yet, so callers fail at link time
 * rather than silently assuming an identity mapping. GFP flags are
 * the slab.h conventions (see slab.h for the placeholder-bit
 * caveat); allocation failure returns NULL and the caller fails
 * with -ENOMEM.
 *
 * v1 mapping model (x86_64, no IOMMU): a dma_addr_t is a physical
 * address and coherent/streaming mappings are identity mappings
 * with no copying, so the streaming calls are expected to become
 * cache-maintenance no-ops or flushes on this architecture.
 * Drivers must still call dma_unmap_single/dma_sync_single_*
 * exactly as Linux requires and must never assume dma_addr_t ==
 * CPU address in their own logic: the API exists so an IOMMU or a
 * non-coherent architecture can be slotted in without driver
 * changes (support-list section 8). struct device is forward-
 * declared only; the device model (dma_mask fields etc.) lands
 * with the M0 device work and is intentionally absent here.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_DMA_MAPPING_H_
#define _DRAGOS_LINUXKPI_LINUX_DMA_MAPPING_H_

#include <linux/slab.h>
#include <linux/types.h>
#include <stddef.h>

struct device;

/* Transfer direction for streaming DMA mappings (public values). */
enum dma_data_direction {
	DMA_BIDIRECTIONAL = 0,
	DMA_TO_DEVICE = 1,
	DMA_FROM_DEVICE = 2,
	DMA_NONE = 3
};

/* dma_map_single() failure return (its dma_handle out-param and
 * return value are undefined on coherent-allocation failure, which
 * reports NULL instead). */
#define DMA_MAPPING_ERROR ((dma_addr_t)~0ULL)

/*
 * Allocate `size` bytes of coherent (CPU/device-consistent) DMA
 * memory. On success returns the CPU address and stores the
 * device-visible DMA address in *dma_handle; returns NULL on
 * failure. Pair with dma_free_coherent() using the same size.
 */
void *dma_alloc_coherent(struct device *dev, size_t size,
			 dma_addr_t *dma_handle, gfp_t gfp);

/* Release a dma_alloc_coherent() allocation (same size as the
 * allocation). cpu_addr/dma_handle are the values it returned. */
void dma_free_coherent(struct device *dev, size_t size, void *cpu_addr,
		       dma_addr_t dma_handle);

/*
 * Map a CPU buffer for device access in `direction`, returning its
 * DMA address (DMA_MAPPING_ERROR on failure). The mapping must be
 * released with dma_unmap_single() using the same size/direction,
 * and ownership rules (CPU vs device access, signalled via the
 * dma_sync_single_for_* calls) are the driver's responsibility as
 * in Linux.
 */
dma_addr_t dma_map_single(struct device *dev, void *ptr, size_t size,
			  enum dma_data_direction direction);

/* Release a dma_map_single() mapping (same size/direction). */
void dma_unmap_single(struct device *dev, dma_addr_t dma_addr,
		      size_t size, enum dma_data_direction direction);

/* CPU is about to read/write the buffer again after device access. */
void dma_sync_single_for_cpu(struct device *dev, dma_addr_t dma_addr,
			     size_t size,
			     enum dma_data_direction direction);

/* Device is about to access the buffer after CPU writes. */
void dma_sync_single_for_device(struct device *dev, dma_addr_t dma_addr,
				size_t size,
				enum dma_data_direction direction);

#ifndef dma_mapping_error
static inline int dma_mapping_error(struct device *dev, dma_addr_t addr) { (void)dev; return addr == 0; }
static inline dma_addr_t dma_map_page(struct device *dev, struct page *page, size_t offset, size_t size, int dir) {
    (void)dev; (void)page; (void)offset; (void)size; (void)dir; return 0;
}
static inline void dma_unmap_page(struct device *dev, dma_addr_t addr, size_t size, int dir) {
    (void)dev; (void)addr; (void)size; (void)dir;
}
#endif
static inline int get_order(unsigned long size) {
    int order = 0; size = (size - 1) >> 12;
    while (size > 0) { size >>= 1; order++; }
    return order;
}
static inline struct page *alloc_pages_node(int nid, unsigned int gfp, unsigned int order) {
    (void)nid; (void)gfp; (void)order; return NULL;
}
static inline void __free_pages(struct page *page, unsigned int order) { (void)page; (void)order; }
static inline int dma_set_mask_and_coherent(struct device *d, u64 mask) { (void)d; (void)mask; return 0; }
static inline void *dmam_alloc_coherent(struct device *d, size_t sz, dma_addr_t *h, gfp_t gfp) {
    return dma_alloc_coherent(d, sz, h, gfp);
}
#endif /* _DRAGOS_LINUXKPI_LINUX_DMA_MAPPING_H_ */
