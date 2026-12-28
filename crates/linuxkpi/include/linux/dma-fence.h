/* Clean-room DragOS LinuxKPI header: linux/dma-fence.h */
#ifndef _DRAGOS_LINUX_DMA_FENCE_H
#define _DRAGOS_LINUX_DMA_FENCE_H

#include <linux/kref.h>
#include <linux/list.h>
#include <linux/types.h>

#define DMA_FENCE_FLAG_SIGNALED_BIT      (1ULL << 0)
#define DMA_FENCE_FLAG_TIMESTAMP_BIT     (1ULL << 1)
#define DMA_FENCE_FLAG_ENABLE_SIGNAL_BIT (1ULL << 2)

struct dma_fence;
struct dma_fence_cb;
struct dma_fence_cb_list;

typedef void (*dma_fence_func_t)(struct dma_fence *fence, struct dma_fence_cb *cb);

struct dma_fence_cb {
    dma_fence_func_t func;
    struct dma_fence_cb *next;
    struct list_head node;
};

struct dma_fence_ops {
    const char *(*get_driver_name)(struct dma_fence *fence);
    const char *(*get_timeline_name)(struct dma_fence *fence);
    bool (*enable_signaling)(struct dma_fence *fence);
    bool (*signaled)(struct dma_fence *fence);
    long (*wait)(struct dma_fence *fence, bool intr, long timeout);
    void (*release)(struct dma_fence *fence);
};

struct dma_fence {
    struct kref refcount;
    u32 _pad0;
    const struct dma_fence_ops *ops;
    u64 context;
    u64 seqno;
    u64 flags;
    u64 timestamp_ns;
    int error;
    u32 _pad1;
    struct dma_fence_cb_list *cb_list;
    void *lock;
};

_Static_assert(sizeof(struct dma_fence_cb) == 32, "dma_fence_cb size mismatch");
_Static_assert(sizeof(struct dma_fence_ops) == 48, "dma_fence_ops size mismatch");
_Static_assert(sizeof(struct dma_fence) == 72, "dma_fence size mismatch");

u64 dma_fence_context_alloc(u32 num);
void dma_fence_init(struct dma_fence *fence,
                    const struct dma_fence_ops *ops,
                    void *lock,
                    u64 context,
                    u64 seqno);
struct dma_fence *dma_fence_get(struct dma_fence *fence);
void dma_fence_put(struct dma_fence *fence);
void dma_fence_set_error(struct dma_fence *fence, int error);
bool dma_fence_is_signaled(struct dma_fence *fence);
int dma_fence_signal(struct dma_fence *fence);
int dma_fence_add_callback(struct dma_fence *fence,
                           struct dma_fence_cb *cb,
                           dma_fence_func_t func);
bool dma_fence_remove_callback(struct dma_fence *fence, struct dma_fence_cb *cb);
long dma_fence_wait_timeout(struct dma_fence *fence, bool intr, long timeout);
int dma_fence_wait(struct dma_fence *fence, bool intr);

#endif /* _DRAGOS_LINUX_DMA_FENCE_H */
