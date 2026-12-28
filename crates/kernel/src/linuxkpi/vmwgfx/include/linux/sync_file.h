/* Clean-room vmwgfx shim: linux/sync_file.h */
#ifndef _VMWGFX_SHIM_LINUX_SYNC_FILE_H
#define _VMWGFX_SHIM_LINUX_SYNC_FILE_H

#include <linux/dma-fence.h>
#include <linux/types.h>

struct sync_file {
    struct dma_fence *fence;
    void *file;
};

static inline struct sync_file *sync_file_create(struct dma_fence *fence) { (void)fence; return NULL; }
static inline struct dma_fence *sync_file_get_fence(int fd) { (void)fd; return NULL; }

#endif
