/* Force-included adapter header for vendored Linux v6.12 vmwgfx. */
#ifndef _VMWGFX_KPI_EXT_H
#define _VMWGFX_KPI_EXT_H

#include <linux/types.h>

#ifndef _VMWGFX_ATOMIC_T_DEFINED
#define _VMWGFX_ATOMIC_T_DEFINED
typedef struct { volatile int counter; } atomic_t;
typedef struct { volatile s64 counter; } atomic64_t;
#define ATOMIC_INIT(i) { (i) }
#define ATOMIC64_INIT(i) { (i) }
static inline int atomic_read(const atomic_t *v) { return v->counter; }
static inline void atomic_set(atomic_t *v, int i) { v->counter = i; }
static inline void atomic_inc(atomic_t *v) { __atomic_add_fetch(&v->counter, 1, __ATOMIC_SEQ_CST); }
static inline void atomic_dec(atomic_t *v) { __atomic_sub_fetch(&v->counter, 1, __ATOMIC_SEQ_CST); }
static inline int atomic_dec_and_test(atomic_t *v) { return __atomic_sub_fetch(&v->counter, 1, __ATOMIC_SEQ_CST) == 0; }
static inline int atomic_dec_return(atomic_t *v) { return __atomic_sub_fetch(&v->counter, 1, __ATOMIC_SEQ_CST); }
static inline int atomic_add_return(int i, atomic_t *v) { return __atomic_add_fetch(&v->counter, i, __ATOMIC_SEQ_CST); }
static inline int atomic_long_inc_not_zero(long *v) {
    long cur = *v;
    if (cur == 0) return 0;
    *v = cur + 1;
    return 1;
}
static inline s64 atomic64_read(const atomic64_t *v) { return v->counter; }
static inline void atomic64_set(atomic64_t *v, s64 i) { v->counter = i; }
static inline s64 atomic64_inc_return(atomic64_t *v) { return __atomic_add_fetch(&v->counter, 1, __ATOMIC_SEQ_CST); }
#endif

typedef s64 ktime_t;
typedef unsigned long __kernel_size_t;
typedef long __kernel_ssize_t;
typedef long ssize_t;

#ifndef lockdep_assert_held
#define lockdep_assert_held(l) do { (void)(l); } while (0)
#endif
#ifndef lockdep_assert_held_once
#define lockdep_assert_held_once(l) do { (void)(l); } while (0)
#endif
#ifndef PFN_ALIGN
#define PFN_ALIGN(x) (((unsigned long)(x) + (PAGE_SIZE - 1)) & PAGE_MASK)
#endif

static inline int ttm_bo_reserve(void *bo, bool intr, bool no_wait, void *ticket) {
    (void)bo; (void)intr; (void)no_wait; (void)ticket;
    return 0;
}
static inline void ttm_bo_unreserve(void *bo) { (void)bo; }
static inline void *ttm_kmap_obj_virtual(void *map, bool *is_iomem) {
    struct __vmw_kmap_head { void *bo; void *virt; bool iomem; };
    struct __vmw_kmap_head *m = (struct __vmw_kmap_head *)map;
    if (is_iomem) *is_iomem = m ? m->iomem : false;
    return m ? m->virt : NULL;
}

#ifndef TTM_MAX_BO_PRIORITY
#define TTM_MAX_BO_PRIORITY 4U
#endif
#define TTM_NO_DECL_BO_WAIT 1

typedef unsigned long pgoff_t;
typedef int pid_t;

#include <linux/wait.h>
#include <linux/list.h>
#include <linux/io.h>
#include <linux/idr.h>
#include <linux/string.h>
#include <linux/rbtree_types.h>
#include <linux/timer.h>

#ifndef __KERNEL_DIV_ROUND_UP
#define __KERNEL_DIV_ROUND_UP(n, d) (((n) + (d) - 1) / (d))
#endif
#ifndef current
#define current ((void *)0)
#endif

#ifndef S32_MIN
#define S32_MIN ((s32)(-2147483647 - 1))
#endif
#ifndef INT_MIN
#define INT_MIN (-2147483647 - 1)
#endif
#ifndef __GFP_ZERO
#define __GFP_ZERO 0x100U
#endif
#ifndef GFP_NOWAIT
#define GFP_NOWAIT 0x0U
#endif
static inline unsigned long copy_to_user(void *to, const void *from, unsigned long n) {
    memcpy(to, from, n);
    return 0;
}
static inline unsigned long copy_from_user(void *to, const void *from, unsigned long n) {
    memcpy(to, from, n);
    return 0;
}
static inline void drm_modeset_lock_all(void *dev) { (void)dev; }
static inline void drm_modeset_unlock_all(void *dev) { (void)dev; }
static inline void rb_link_node(struct rb_node *node, struct rb_node *parent, struct rb_node **rb_link) {
    node->__rb_parent_color = (unsigned long)parent;
    node->rb_left = node->rb_right = NULL;
    *rb_link = node;
}
static inline void rb_insert_color(struct rb_node *node, struct rb_root *root) { (void)node; (void)root; }
static inline void rb_erase(struct rb_node *node, struct rb_root *root) { (void)node; (void)root; }
static inline struct rb_node *rb_next(const struct rb_node *node) { (void)node; return NULL; }
static inline int drm_gem_prime_fd_to_handle(void *dev, void *file_priv, int prime_fd, u32 *handle) {
    (void)dev; (void)file_priv; (void)prime_fd;
    if (handle) *handle = 0;
    return -95;
}
static inline int drm_gem_prime_handle_to_fd(void *dev, void *file_priv, u32 handle, u32 flags, int *prime_fd) {
    (void)dev; (void)file_priv; (void)handle; (void)flags;
    if (prime_fd) *prime_fd = -1;
    return -95;
}
#define RB_CLEAR_NODE(node) ((node)->__rb_parent_color = (unsigned long)(node))
#define RB_EMPTY_ROOT(root) ((root)->rb_node == NULL)
static inline void idr_preload(gfp_t gfp) { (void)gfp; }
static inline void idr_preload_end(void) {}
#ifndef hlist_entry
#define hlist_entry(ptr, type, member) container_of(ptr, type, member)
#endif
static inline void *ttm_bo_get_unless_zero(void *bo) { return bo; }
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    (void)list; (void)head;
}
#include <linux/mutex.h>
static inline int mutex_lock_interruptible(struct mutex *lock) { mutex_lock(lock); return 0; }
#ifndef fourcc_code
#define fourcc_code(a, b, c, d) \
    ((u32)(a) | ((u32)(b) << 8) | ((u32)(c) << 16) | ((u32)(d) << 24))
#endif
#ifndef DRM_FORMAT_XRGB8888
#define DRM_FORMAT_XRGB8888 fourcc_code('X', 'R', '2', '4')
#endif
#ifndef DRM_FORMAT_ARGB8888
#define DRM_FORMAT_ARGB8888 fourcc_code('A', 'R', '2', '4')
#endif
#ifndef DRM_FORMAT_XRGB1555
#define DRM_FORMAT_XRGB1555 fourcc_code('X', 'R', '1', '5')
#endif
#ifndef DRM_FORMAT_RGB565
#define DRM_FORMAT_RGB565   fourcc_code('R', 'G', '1', '6')
#endif

#define drm_rect_translate(r, dx, dy) do { \
    (r)->x1 += (dx); (r)->x2 += (dx); \
    (r)->y1 += (dy); (r)->y2 += (dy); \
} while (0)

#ifndef HZ
#define HZ 100
#endif

#ifndef DRM_DEBUG_DRIVER
#define DRM_DEBUG_DRIVER(fmt, ...) do { (void)(fmt); } while (0)
#endif
#ifndef DRM_DEBUG_KMS
#define DRM_DEBUG_KMS(fmt, ...) do { (void)(fmt); } while (0)
#endif
#ifndef DRM_ERROR
#define DRM_ERROR(fmt, ...) do { (void)(fmt); } while (0)
#endif
#ifndef DRM_INFO
#define DRM_INFO(fmt, ...) do { (void)(fmt); } while (0)
#endif
#ifndef DRM_WARN
#define DRM_WARN(fmt, ...) do { (void)(fmt); } while (0)
#endif
#ifndef drm_dbg
#define drm_dbg(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
#ifndef drm_warn
#define drm_warn(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
#ifndef drm_err
#define drm_err(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
#ifndef TASK_RUNNING
#define TASK_RUNNING         0x0000
#define TASK_INTERRUPTIBLE   0x0001
#define TASK_UNINTERRUPTIBLE 0x0002
#endif
#ifndef time_after_eq
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
#endif
static inline long schedule_timeout(long timeout) { (void)timeout; return 0; }
static inline void schedule(void) {}
static inline void __set_current_state(int state) { (void)state; }
static inline void might_sleep(void) {}
#define wait_event_interruptible(wq, condition) ((condition) ? 0 : 0)
#define wait_event(wq, condition) do { (void)(wq); (void)(condition); } while (0)
#include <linux/spinlock.h>
static inline void spin_lock_bh(spinlock_t *lock) { spin_lock(lock); }
static inline void spin_unlock_bh(spinlock_t *lock) { spin_unlock(lock); }
static inline void pci_free_irq_vectors(void *dev) { (void)dev; }
static inline int request_threaded_irq(unsigned int irq, void *handler, void *thread_fn, unsigned long flags, const char *name, void *dev) {
    (void)irq; (void)handler; (void)thread_fn; (void)flags; (void)name; (void)dev;
    return 0;
}
static inline int get_count_order(unsigned int count) {
    return count <= 1 ? 0 : (32 - __builtin_clz(count - 1));
}
#include <linux/dma-mapping.h>
#ifndef DRM_UT_DRIVER
#define DRM_UT_DRIVER 0x02U
#endif
static inline bool drm_debug_enabled(unsigned int category) { (void)category; return false; }
#ifndef PAGE_ALIGN
#define PAGE_ALIGN(addr) (((unsigned long)(addr) + (PAGE_SIZE - 1)) & PAGE_MASK)
#endif
#ifndef O_CLOEXEC
#define O_CLOEXEC 02000000
#endif
#ifndef MAX_SCHEDULE_TIMEOUT
#define MAX_SCHEDULE_TIMEOUT LONG_MAX
#endif
#ifndef LONG_MAX
#define LONG_MAX ((long)(~0UL >> 1))
#endif
#ifndef MODULE_IMPORT_NS
#define MODULE_IMPORT_NS(ns)
#endif
static inline int get_unused_fd_flags(unsigned flags) { (void)flags; return -1; }
static inline void put_unused_fd(unsigned int fd) { (void)fd; }
static inline void fput(void *file) { (void)file; }
static inline void fd_install(unsigned int fd, void *file) { (void)fd; (void)file; }
static inline void idr_init_base(struct idr *idr, int base) { (void)base; idr_init(idr); }
static inline void mutex_destroy(struct mutex *lock) { (void)lock; }
static inline long dma_fence_wait(void *fence, bool intr) { (void)fence; (void)intr; return 0; }
static inline int ttm_bo_init_reserved(void *bdev, void *bo, int type, void *placement, u32 align, void *ctx, void *sg, void *resv, void *destroy) {
    (void)bdev; (void)bo; (void)type; (void)placement; (void)align; (void)ctx; (void)sg; (void)resv; (void)destroy;
    return 0;
}
struct drm_mm_node {
    u64 start;
    u64 size;
};
struct drm_mm {
    u64 start;
    u64 size;
};
struct ida {
    struct idr idr;
};
static inline void drm_mm_init(struct drm_mm *mm, u64 start, u64 size) {
    if (mm) { mm->start = start; mm->size = size; }
}
static inline void drm_mm_takedown(struct drm_mm *mm) { (void)mm; }
static inline int drm_mm_insert_node(struct drm_mm *mm, struct drm_mm_node *node, u64 size) {
    (void)mm; if (node) { node->start = 0; node->size = size; } return 0;
}
static inline void drm_mm_remove_node(struct drm_mm_node *node) { (void)node; }
static inline int ida_alloc_max(struct ida *ida, unsigned int max, gfp_t gfp) {
    (void)ida; (void)max; (void)gfp; return 0;
}
static inline void ida_free(struct ida *ida, unsigned int id) { (void)ida; (void)id; }
static inline unsigned long totalram_pages(void) { return 512UL * 256UL; }
struct rw_semaphore {
    int count;
};
static inline void init_rwsem(struct rw_semaphore *sem) { if (sem) sem->count = 0; }
static inline void down_read(struct rw_semaphore *sem) { (void)sem; }
static inline void up_read(struct rw_semaphore *sem) { (void)sem; }
static inline void down_write(struct rw_semaphore *sem) { (void)sem; }
static inline void up_write(struct rw_semaphore *sem) { (void)sem; }
#ifndef drm_info
#define drm_info(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
#ifndef cmpxchg
#define cmpxchg(ptr, old, new) ({ \
    __typeof__(*(ptr)) __old = (old); \
    __atomic_compare_exchange_n((ptr), &__old, (new), 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST); \
    __old; \
})
#endif
static inline void wake_up_all(void *wq) { (void)wq; }
#define wait_event_timeout(wq, condition, timeout) ((condition) ? (timeout) : 0)
#define wait_event_interruptible_timeout(wq, condition, timeout) ((condition) ? (timeout) : 0)
struct wait_queue_entry { int flags; void *private; };
#define DEFINE_WAIT(name) struct wait_queue_entry name = { 0, NULL }
static inline void prepare_to_wait(void *wq, struct wait_queue_entry *w, int state) {
    (void)wq; (void)w; (void)state;
}
static inline void finish_wait(void *wq, struct wait_queue_entry *w) {
    (void)wq; (void)w;
}
static inline int test_and_set_bit(unsigned int nr, unsigned long *addr) {
    unsigned long mask = 1UL << (nr % (sizeof(long) * 8));
    unsigned long *p = &addr[nr / (sizeof(long) * 8)];
    return (__atomic_fetch_or(p, mask, __ATOMIC_SEQ_CST) & mask) != 0;
}
static inline int test_and_clear_bit(unsigned int nr, unsigned long *addr) {
    unsigned long mask = 1UL << (nr % (sizeof(long) * 8));
    unsigned long *p = &addr[nr / (sizeof(long) * 8)];
    return (__atomic_fetch_and(p, ~mask, __ATOMIC_SEQ_CST) & mask) != 0;
}

static inline void __vmw_list_add(struct list_head *new_e,
                                  struct list_head *prev,
                                  struct list_head *next) {
    next->prev = new_e;
    new_e->next = next;
    new_e->prev = prev;
    prev->next = new_e;
}
static inline void list_add_tail(struct list_head *new_e, struct list_head *head) {
    __vmw_list_add(new_e, head->prev, head);
}
static inline void list_add(struct list_head *new_e, struct list_head *head) {
    __vmw_list_add(new_e, head, head->next);
}
static inline void list_del_init(struct list_head *entry) {
    if (entry->next && entry->prev) {
        entry->next->prev = entry->prev;
        entry->prev->next = entry->next;
    }
    entry->next = entry;
    entry->prev = entry;
}
static inline void list_move_tail(struct list_head *entry, struct list_head *head) {
    list_del_init(entry);
    list_add_tail(entry, head);
}
#ifndef list_first_entry
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#endif
#ifndef hash_for_each_possible_rcu
#define hash_for_each_possible_rcu(name, obj, member, key) for ((obj) = NULL; 0; )
#endif
#ifndef hash_add_rcu
#define hash_add_rcu(hashtable, node, key) hash_add(hashtable, node, key)
#endif
#ifndef hash_del_rcu
#define hash_del_rcu(node) hash_del(node)
#endif
#ifndef BUG
#define BUG() do { __builtin_trap(); } while (0)
#endif
static inline unsigned long find_first_bit(const unsigned long *addr, unsigned long size) {
    for (unsigned long i = 0; i < size; i++)
        if (addr[i / (sizeof(long) * 8)] & (1UL << (i % (sizeof(long) * 8))))
            return i;
    return size;
}
static inline unsigned long find_next_bit(const unsigned long *addr, unsigned long size, unsigned long offset) {
    for (unsigned long i = offset; i < size; i++)
        if (addr[i / (sizeof(long) * 8)] & (1UL << (i % (sizeof(long) * 8))))
            return i;
    return size;
}
static inline int test_bit(unsigned int nr, const unsigned long *addr) {
    return (addr[nr / (sizeof(long) * 8)] & (1UL << (nr % (sizeof(long) * 8)))) != 0;
}
static inline void __set_bit(unsigned int nr, unsigned long *addr) {
    addr[nr / (sizeof(long) * 8)] |= (1UL << (nr % (sizeof(long) * 8)));
}
static inline void __clear_bit(unsigned int nr, unsigned long *addr) {
    addr[nr / (sizeof(long) * 8)] &= ~(1UL << (nr % (sizeof(long) * 8)));
}
static inline void bitmap_clear(unsigned long *map, unsigned int start, int len) {
    for (int i = 0; i < len; i++)
        __clear_bit(start + (unsigned int)i, map);
}

struct sg_table {
    void *sgl;
    unsigned int nents;
    unsigned int orig_nents;
};
struct sg_dma_page_iter {
    void *sg;
    unsigned int sg_pgoffset;
    unsigned int max_ents;
    dma_addr_t dma_address;
};
struct notifier_block {
    int (*notifier_call)(struct notifier_block *nb, unsigned long action, void *data);
    struct notifier_block *next;
    int priority;
};
#define RB_EMPTY_NODE(node) ((node)->__rb_parent_color == (unsigned long)(node))
static inline int list_empty(const struct list_head *head) { return head->next == head; }
static inline u32 ioread32(const void *addr) { return readl(addr); }
static inline void iowrite32(u32 val, void *addr) { writel(val, addr); }

#endif /* _VMWGFX_KPI_EXT_H */
