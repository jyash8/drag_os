/* Clean-room vmwgfx shim: linux/dma-fence-array.h */
#ifndef _VMWGFX_SHIM_LINUX_DMA_FENCE_ARRAY_H
#define _VMWGFX_SHIM_LINUX_DMA_FENCE_ARRAY_H

#include <linux/dma-fence.h>

struct dma_fence_array {
    struct dma_fence base;
    unsigned int num_fences;
    struct dma_fence **fences;
};

#endif
