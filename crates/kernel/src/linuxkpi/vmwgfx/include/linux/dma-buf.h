/* Clean-room vmwgfx shim: linux/dma-buf.h */
#ifndef _VMWGFX_SHIM_LINUX_DMA_BUF_H
#define _VMWGFX_SHIM_LINUX_DMA_BUF_H

#include <linux/dma-resv.h>
#include <linux/types.h>
#include <linux/dma-mapping.h>

struct dma_buf;
struct dma_buf_attachment {
    struct dma_buf *dmabuf;
    void *dev;
    void *priv;
};

struct dma_buf_ops {
    int (*attach)(struct dma_buf *, struct dma_buf_attachment *);
    void (*detach)(struct dma_buf *, struct dma_buf_attachment *);
    struct sg_table *(*map_dma_buf)(struct dma_buf_attachment *, enum dma_data_direction);
    void (*unmap_dma_buf)(struct dma_buf_attachment *, struct sg_table *, enum dma_data_direction);
    void (*release)(struct dma_buf *);
    int (*begin_cpu_access)(struct dma_buf *, enum dma_data_direction);
    int (*end_cpu_access)(struct dma_buf *, enum dma_data_direction);
    int (*mmap)(struct dma_buf *, void *);
    int (*vmap)(struct dma_buf *, void *);
    void (*vunmap)(struct dma_buf *, void *);
};

struct dma_buf {
    size_t size;
    struct dma_resv *resv;
    void *priv;
    const struct dma_buf_ops *ops;
    struct { long f_count; } *file;
};

struct dma_buf_export_info {
    const char *exp_name;
    void *owner;
    const struct dma_buf_ops *ops;
    size_t size;
    int flags;
    struct dma_resv *resv;
    void *priv;
};
#define DEFINE_DMA_BUF_EXPORT_INFO(name) \
    struct dma_buf_export_info name = { .exp_name = "vmwgfx" }
static inline struct dma_buf *dma_buf_get(int fd) { (void)fd; return NULL; }
static inline void dma_buf_put(struct dma_buf *dmabuf) { (void)dmabuf; }
static inline int dma_buf_fd(struct dma_buf *dmabuf, int flags) { (void)dmabuf; (void)flags; return -1; }
static inline struct dma_buf *dma_buf_export(const struct dma_buf_export_info *exp_info) {
    (void)exp_info;
    return NULL;
}

#endif
