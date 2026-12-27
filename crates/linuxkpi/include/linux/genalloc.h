/*
 * DragOS LinuxKPI shim header (clean-room).
 *
 * Generic memory-pool (genalloc) declarations written from the public
 * Linux kernel API surface (`include/linux/genalloc.h`). No upstream
 * kernel source text is reproduced.
 *
 * SKELETON: `struct gen_pool` is opaque here (the kernel-side Rust object
 * owns its layout); drivers only hold pointers. The core allocator
 * (create/add_virt/alloc/dma_alloc/free/virt_to_phys/destroy) is real --
 * see crates/kernel/src/linuxkpi/genalloc.rs for the exact contracts.
 * devm_gen_pool_create() is NOT declared: it needs the device model.
 */
#ifndef _DRAGOS_LINUXKPI_LINUX_GENALLOC_H_
#define _DRAGOS_LINUXKPI_LINUX_GENALLOC_H_

#include <linux/types.h>
#include <stddef.h>

struct gen_pool;

/* Create a pool whose allocations are aligned to 2^min_alloc_order bytes.
 * Returns NULL for an invalid order or allocation failure. */
struct gen_pool *gen_pool_create(int min_alloc_order, int nid);

/* Add `size` bytes starting at virtual address `virt` (physical `phys`)
 * to the pool. Returns 0 or a negative errno. */
int gen_pool_add_virt(struct gen_pool *pool, unsigned long virt,
		     phys_addr_t phys, size_t size, int nid);

/* Allocate `size` bytes. Returns the virtual address, or 0 when the pool
 * has no fitting free chunk (Linux convention: 0 = failure). */
unsigned long gen_pool_alloc(struct gen_pool *pool, size_t size);

/* Allocate `size` bytes and store the physical address in *dma (when
 * non-NULL). Returns NULL on failure. */
void *gen_pool_dma_alloc(struct gen_pool *pool, size_t size, dma_addr_t *dma);

/* Free an allocation from gen_pool_alloc/gen_pool_dma_alloc. */
void gen_pool_free(struct gen_pool *pool, unsigned long addr, size_t size);

/* Physical address corresponding to an address inside the pool. */
phys_addr_t gen_pool_virt_to_phys(struct gen_pool *pool, unsigned long addr);

/* Free the pool object (outstanding allocations are the caller's
 * problem, as in Linux). */
void gen_pool_destroy(struct gen_pool *pool);

/* Total size of the pool and currently free bytes. */
size_t gen_pool_size(struct gen_pool *pool);
size_t gen_pool_avail(struct gen_pool *pool);

struct device;
static inline struct gen_pool *devm_gen_pool_create(struct device *dev, int min_alloc_order, int nid, const char *name) {
    (void)dev; (void)name;
    return gen_pool_create(min_alloc_order, nid);
}
#endif /* _DRAGOS_LINUXKPI_LINUX_GENALLOC_H_ */
