/* Clean-room DragOS LinuxKPI header: linux/dma-resv.h */
#ifndef _DRAGOS_LINUX_DMA_RESV_H
#define _DRAGOS_LINUX_DMA_RESV_H

#include <linux/dma-fence.h>
#include <linux/types.h>

enum dma_resv_usage {
    DMA_RESV_USAGE_KERNEL   = 0,
    DMA_RESV_USAGE_WRITE    = 1,
    DMA_RESV_USAGE_READ     = 2,
    DMA_RESV_USAGE_BOOKKEEP = 3,
};

struct dma_resv_state;

struct dma_resv {
    u64 seq;
    struct dma_resv_state *state;
};

_Static_assert(sizeof(struct dma_resv) == 16, "dma_resv size mismatch");

void dma_resv_init(struct dma_resv *resv);
void dma_resv_fini(struct dma_resv *resv);
int dma_resv_add_fence(struct dma_resv *resv, struct dma_fence *fence, u32 usage);
bool dma_resv_test_signaled(struct dma_resv *resv, u32 usage);
long dma_resv_wait_timeout(struct dma_resv *resv, u32 usage, bool intr, long timeout);
bool dma_resv_trylock(struct dma_resv *resv);
int dma_resv_lock(struct dma_resv *resv, void *ctx);
void dma_resv_unlock(struct dma_resv *resv);

static inline void dma_resv_assert_held(struct dma_resv *resv) { (void)resv; }
static inline int dma_resv_reserve_fences(struct dma_resv *resv, unsigned int num_fences) {
    (void)resv; (void)num_fences;
    return 0;
}

#endif /* _DRAGOS_LINUX_DMA_RESV_H */
