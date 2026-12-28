/* Force-included adapter header for vendored Linux v6.12 vmwgfx. */
#ifndef _VMWGFX_KPI_EXT_H
#define _VMWGFX_KPI_EXT_H

#include <stdarg.h>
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
typedef unsigned long uintptr_t;
typedef struct { unsigned long pgprot; } pgprot_t;
#ifndef __counted_by
#define __counted_by(x)
#endif
#ifndef drm_printf
#define drm_printf(p, fmt, ...) do { (void)(p); (void)(fmt); } while (0)
#endif
static inline void *kmap_atomic_prot(void *page, pgprot_t prot) { (void)prot; return page; }
static inline void drm_master_put(void *master) { (void)master; }
#include <linux/slab.h>
#include <linux/string.h>
static inline void *memdup_array_user(const void *src, size_t n, size_t size) {
    size_t total = n * size;
    void *p = kzalloc(total, GFP_KERNEL);
    if (p && src) memcpy(p, src, total);
    return p;
}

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
#include <linux/hrtimer_types.h>

struct drm_connector_state {
    void *connector;
    void *crtc;
    void *best_encoder;
    void *state;
};
#ifndef struct_size
#define struct_size(p, member, count) (sizeof(*(p)) + (size_t)(count) * sizeof(*(p)->member))
#endif
static inline u64 drm_vma_node_offset_addr(const void *node) { (void)node; return 0; }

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
static inline struct rb_node *rb_first(const struct rb_root *root) { return root ? root->rb_node : NULL; }
#ifndef rb_entry
#define rb_entry(ptr, type, member) container_of(ptr, type, member)
#endif
static inline void bitmap_set(unsigned long *map, unsigned int start, int len) {
    for (int i = 0; i < len; i++) {
        unsigned int nr = start + (unsigned int)i;
        map[nr / (sizeof(long) * 8)] |= (1UL << (nr % (sizeof(long) * 8)));
    }
}
static inline bool drm_is_primary_client(const void *file_priv) { (void)file_priv; return true; }
static inline bool drm_is_render_client(const void *file_priv) { (void)file_priv; return false; }
static inline void *drm_file_get_master(void *file_priv) { (void)file_priv; return NULL; }
#ifndef drm_dbg_driver
#define drm_dbg_driver(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
static inline unsigned long drm_vma_node_start(const void *node) { (void)node; return 0; }
static inline unsigned long clean_record_shared_mapping_range(void *mapping, unsigned long start, unsigned long nr, unsigned long pgoff, unsigned long *bitmap, unsigned long *dirty_start, unsigned long *dirty_end) {
    (void)mapping; (void)start; (void)nr; (void)pgoff; (void)bitmap; (void)dirty_start; (void)dirty_end;
    return 0;
}
#include <linux/iosys-map.h>
struct vm_area_struct;
struct drm_gem_object;
struct drm_file;
struct drm_printer;
struct vm_operations_struct;
struct sg_table;
static inline int dma_buf_vmap(void *dmabuf, struct iosys_map *map) {
    (void)dmabuf; if (map) { map->vaddr = NULL; map->is_iomem = false; } return -95;
}
static inline void ttm_bo_vm_open(struct vm_area_struct *vma) { (void)vma; }
static inline void ttm_bo_vm_close(struct vm_area_struct *vma) { (void)vma; }
struct drm_gem_object_funcs {
    void (*free)(struct drm_gem_object *obj);
    int (*open)(struct drm_gem_object *obj, struct drm_file *file);
    void (*close)(struct drm_gem_object *obj, struct drm_file *file);
    void (*print_info)(struct drm_printer *p, unsigned int indent, const struct drm_gem_object *obj);
    int (*export)(struct drm_gem_object *obj, int flags);
    int (*pin)(struct drm_gem_object *obj);
    void (*unpin)(struct drm_gem_object *obj);
    struct sg_table *(*get_sg_table)(struct drm_gem_object *obj);
    int (*vmap)(struct drm_gem_object *obj, struct iosys_map *map);
    void (*vunmap)(struct drm_gem_object *obj, struct iosys_map *map);
    int (*mmap)(struct drm_gem_object *obj, struct vm_area_struct *vma);
    const struct vm_operations_struct *vm_ops;
};
static inline void dma_buf_vunmap(void *dmabuf, struct iosys_map *map) { (void)dmabuf; (void)map; }
static inline bool ttm_tt_is_populated(const void *ttm) { (void)ttm; return false; }
static inline void wake_up_process(void *task) { (void)task; }
static inline bool __sg_page_iter_dma_next(void *it) { (void)it; return false; }
static inline dma_addr_t sg_page_iter_dma_address(const void *it) { (void)it; return 0; }
static inline void __sg_page_iter_start(void *it, void *sgl, unsigned int nents, unsigned long pgoff) {
    (void)it; (void)sgl; (void)nents; (void)pgoff;
}
static inline int dma_map_sgtable(void *dev, void *sgt, int dir, unsigned long attrs) {
    (void)dev; (void)sgt; (void)dir; (void)attrs; return 0;
}
static inline void dma_unmap_sgtable(void *dev, void *sgt, int dir, unsigned long attrs) {
    (void)dev; (void)sgt; (void)dir; (void)attrs;
}
static inline int sg_alloc_table_from_pages_segment(void *sgt, void *pages, unsigned int n_pages, unsigned int offset, unsigned long size, unsigned int max_segment, gfp_t gfp) {
    (void)sgt; (void)pages; (void)n_pages; (void)offset; (void)size; (void)max_segment; (void)gfp; return 0;
}
static inline unsigned int dma_get_max_seg_size(void *dev) { (void)dev; return 65536U; }
typedef long long loff_t;
typedef struct { unsigned long pte; } pte_t;
#ifndef PAGE_KERNEL
#define PAGE_KERNEL ((pgprot_t){ 0 })
#endif
#ifndef FAULT_FLAG_ALLOW_RETRY
#define FAULT_FLAG_ALLOW_RETRY 0x04U
#endif
#ifndef VM_RAND_READ
#define VM_RAND_READ 0x00010000UL
#endif
#ifndef VM_SHARED
#define VM_SHARED 0x00000008UL
#endif
#ifndef VM_FAULT_RETRY
#define VM_FAULT_RETRY 0x0400U
#endif
#ifndef FAULT_FLAG_RETRY_NOWAIT
#define FAULT_FLAG_RETRY_NOWAIT 0x08U
#endif
#ifndef ttm_cached
#define ttm_cached 0U
#endif
static inline int ttm_bo_vm_fault_reserved(void *vmf, pgprot_t prot, unsigned long num_prefault) {
    (void)vmf; (void)prot; (void)num_prefault; return 0x0100;
}
static inline void sg_free_table(void *sgt) { (void)sgt; }
static inline int drm_prime_sg_to_dma_addr_array(void *sgt, dma_addr_t *addrs, int max_pages) {
    (void)sgt; (void)addrs; (void)max_pages; return 0;
}
static inline int ttm_pool_alloc(void *pool, void *tt, void *ctx) {
    (void)pool; (void)tt; (void)ctx; return 0;
}
static inline void ttm_pool_free(void *pool, void *tt) { (void)pool; (void)tt; }
static inline int ttm_sg_tt_init(void *ttm, void *bo, u32 page_flags, u32 caching) {
    (void)ttm; (void)bo; (void)page_flags; (void)caching; return 0;
}
static inline void *drm_prime_pages_to_sg(void *dev, void *pages, unsigned int nr_pages) {
    (void)dev; (void)pages; (void)nr_pages; return NULL;
}
static inline int ttm_bo_vmap(void *bo, void *map) { (void)bo; (void)map; return -95; }
static inline void ttm_bo_vunmap(void *bo, void *map) { (void)bo; (void)map; }
static inline void ttm_bo_assign_mem(void *bo, void *new_mem) { (void)bo; (void)new_mem; }
struct ttm_buffer_object;
struct ttm_place;
static inline bool ttm_bo_eviction_valuable(struct ttm_buffer_object *bo, const struct ttm_place *place) {
    (void)bo; (void)place; return true;
}
static inline int ttm_bo_move_memcpy(void *bo, void *ctx, void *new_mem) {
    (void)bo; (void)ctx; (void)new_mem; return 0;
}
static inline void drm_crtc_vblank_off(void *crtc) { (void)crtc; }
static inline void drm_gem_ttm_vunmap(void *gem, void *map) { (void)gem; (void)map; }
static inline int drm_gem_ttm_mmap(void *gem, void *vma) { (void)gem; (void)vma; return 0; }
static inline int dma_buf_mmap(void *dmabuf, void *vma, unsigned long pgoff) {
    (void)dmabuf; (void)vma; (void)pgoff; return -95;
}
#ifndef drm_WARN_ON
#define drm_WARN_ON(drm, x) ({ (void)(drm); !!(x); })
#endif
#ifndef drm_WARN_ONCE
#define drm_WARN_ONCE(drm, x, fmt, ...) ({ (void)(drm); (void)(fmt); !!(x); })
#endif
#ifndef DRM_DEV_INFO
#define DRM_DEV_INFO(dev, fmt, ...) do { (void)(dev); (void)(fmt); } while (0)
#endif
#ifndef FOLL_LONGTERM
#define FOLL_LONGTERM 0x100U
#endif
#ifndef u64_to_user_ptr
#define u64_to_user_ptr(x) ((void *)(unsigned long)(x))
#endif
static inline char *kasprintf(gfp_t gfp, const char *fmt, ...) { (void)gfp; (void)fmt; return NULL; }
static inline char *kvasprintf(gfp_t gfp, const char *fmt, va_list ap) { (void)gfp; (void)fmt; (void)ap; return NULL; }
static inline long strncpy_from_user(char *dst, const char *src, long count) {
    (void)dst; (void)src; (void)count; return 0;
}
static inline void unpin_user_page(void *page) { (void)page; }
static inline void unpin_user_pages(void *pages, unsigned long npages) { (void)pages; (void)npages; }
static inline int pin_user_pages_fast(unsigned long start, int nr_pages, unsigned int gup_flags, void *pages) {
    (void)start; (void)nr_pages; (void)gup_flags; (void)pages; return 0;
}
static inline int atomic_cmpxchg(atomic_t *v, int old, int new) {
    __atomic_compare_exchange_n(&v->counter, &old, new, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
    return old;
}
static inline int task_pgrp_vnr(void *task) { (void)task; return 0; }
static inline void drm_plane_enable_fb_damage_clips(void *plane) { (void)plane; }
static inline void *drm_atomic_get_new_crtc_state(const void *state, const void *crtc) {
    (void)state; (void)crtc; return NULL;
}
static inline void *drm_atomic_get_connector_state(void *state, void *connector) {
    (void)state; (void)connector; return NULL;
}
static inline int drm_mode_validate_size(const void *mode, int max_x, int max_y) {
    (void)mode; (void)max_x; (void)max_y; return 0;
}
static inline int drm_crtc_add_crc_entry(void *crtc, bool has_frame, u32 frame, u32 *crcs) {
    (void)crtc; (void)has_frame; (void)frame; (void)crcs; return 0;
}
static inline u64 hrtimer_forward_now(void *timer, s64 interval) {
    (void)timer; (void)interval; return 0;
}
static inline bool drm_crtc_handle_vblank(void *crtc) { (void)crtc; return false; }
static inline u64 drm_crtc_accurate_vblank_count(void *crtc) { (void)crtc; return 0; }
static inline int kstrtobool(const char *s, bool *res) {
    (void)s; if (res) *res = false; return 0;
}
static inline void *alloc_ordered_workqueue(const char *fmt, unsigned int flags, ...) {
    (void)fmt; (void)flags; return NULL;
}
static inline void destroy_workqueue(void *wq) { (void)wq; }
static inline bool drm_atomic_helper_damage_merged(const void *old_state, const void *state, void *rect) {
    (void)old_state; (void)state; (void)rect; return false;
}
static inline s64 ktime_get(void) { return 0; }
static inline void drm_calc_timestamping_constants(void *crtc, const void *mode) { (void)crtc; (void)mode; }
static inline void hrtimer_init(void *timer, int clock_id, int mode) {
    (void)timer; (void)clock_id; (void)mode;
}
static inline s64 ktime_set(s64 secs, unsigned long nsecs) { return secs * 1000000000LL + (s64)nsecs; }
static inline s64 ktime_to_ns(s64 kt) { return kt; }
static inline void hrtimer_start(void *timer, s64 tim, int mode) { (void)timer; (void)tim; (void)mode; }
static inline int hrtimer_cancel(void *timer) { (void)timer; return 0; }
static inline bool work_pending(const void *work) { (void)work; return false; }
static inline int drm_crtc_vblank_get(void *crtc) { (void)crtc; return 0; }
static inline void drm_crtc_vblank_put(void *crtc) { (void)crtc; }
static inline void drm_crtc_vblank_on(void *crtc) { (void)crtc; }
static inline void drm_crtc_send_vblank_event(void *crtc, void *e) { (void)crtc; (void)e; }
static inline void drm_crtc_arm_vblank_event(void *crtc, void *e) { (void)crtc; (void)e; }
static inline void ndelay(unsigned long nsecs) { (void)nsecs; }
#ifndef DRM_RENDER_ALLOW
#define DRM_RENDER_ALLOW (1U << 7)
#define DRM_MASTER       (1U << 2)
#define DRM_AUTH         (1U << 0)
#endif
#ifndef CAP_SYS_ADMIN
#define CAP_SYS_ADMIN 21
#endif
#ifndef DRM_IOCTL_NR
#define DRM_IOCTL_NR(n) (((n) >> 0) & 0xFFU)
#endif
struct file { void *private_data; struct { void *i_mapping; } *f_inode; };
struct drm_minor { struct drm_device *dev; void *debugfs_root; };
struct drm_mode_create_dumb;
struct dma_buf_attachment;
static inline int vmw_drm_framebuffer_init(struct drm_device *dev, struct drm_framebuffer *fb, const struct drm_framebuffer_funcs *funcs) {
    (void)dev; (void)fb; (void)funcs; return 0;
}
#define drm_framebuffer_init(dev, fb, funcs) vmw_drm_framebuffer_init((dev), (fb), (funcs))
static inline struct drm_framebuffer *vmw_drm_framebuffer_lookup(struct drm_device *dev, struct drm_file *fp, u32 id) {
    (void)dev; (void)fp; (void)id; return NULL;
}
#define drm_framebuffer_lookup(dev, fp, id) vmw_drm_framebuffer_lookup((dev), (fp), (id))
struct drm_modeset_acquire_ctx { int state; };
struct drm_atomic_state;
struct drm_mode_fb_cmd2;
struct drm_atomic_helper_damage_iter { int dummy; };
#ifndef FOP_UNSIGNED_OFFSET
#define FOP_UNSIGNED_OFFSET 0
#endif
#ifndef DRM_MODE_FMT
#define DRM_MODE_FMT "%d:\"%s\" %d %d %d %d %d %d %d %d %d %d 0x%x 0x%x"
#define DRM_MODE_ARG(m) 0, "", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
#endif
#ifndef DRM_MODE
#define DRM_MODE(nm, t, c, hd, hss, hse, ht, hsk, vd, vss, vse, vt, vs, f) \
    .name = nm, .type = (t), .clock = (c), .hdisplay = (hd), .vdisplay = (vd)
#endif
#ifndef drm_dbg_kms
#define drm_dbg_kms(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
#define drm_for_each_crtc(crtc, dev) for ((crtc) = NULL; 0; )
#define drm_atomic_for_each_plane_damage(iter, rect) for (; 0; )
static inline u32 drm_connector_mask(const void *c) { (void)c; return 0; }
static inline u32 drm_plane_mask(const void *p) { (void)p; return 0; }
static inline void drm_atomic_helper_damage_iter_init(struct drm_atomic_helper_damage_iter *iter, const void *old_s, const void *new_s) {
    (void)iter; (void)old_s; (void)new_s;
}
static inline void *drm_atomic_helper_suspend(void *dev) { (void)dev; return NULL; }
static inline int drm_atomic_helper_resume(void *dev, void *state) { (void)dev; (void)state; return 0; }
static inline void *drm_mode_duplicate(void *dev, const void *mode) { (void)dev; (void)mode; return NULL; }
static inline int drm_gem_mmap(struct file *filp, struct vm_area_struct *vma) { (void)filp; (void)vma; return 0; }
static inline unsigned int drm_poll(struct file *filp, void *wait) { (void)filp; (void)wait; return 0; }
static inline ssize_t drm_read(struct file *filp, char *buf, size_t count, loff_t *ppos) { (void)filp; (void)buf; (void)count; (void)ppos; return 0; }
static inline int drm_gem_ttm_dumb_map_offset(struct drm_file *file_priv, struct drm_device *dev, u32 handle, u64 *offset) {
    (void)file_priv; (void)dev; (void)handle; if (offset) *offset = 0; return 0;
}
static inline int pci_request_regions(void *pdev, const char *res_name) { (void)pdev; (void)res_name; return 0; }
static inline void pci_release_regions(void *pdev) { (void)pdev; }
static inline void *devm_ioremap(void *dev, u64 offset, size_t size) { (void)dev; (void)offset; (void)size; return NULL; }
static inline void *devm_memremap(void *dev, u64 offset, size_t size, unsigned long flags) { (void)dev; (void)offset; (void)size; (void)flags; return NULL; }
#ifndef drm_err_once
#define drm_err_once(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
#ifndef drm_warn_once
#define drm_warn_once(drm, fmt, ...) do { (void)(drm); (void)(fmt); } while (0)
#endif
static inline int dma_set_max_seg_size(void *dev, unsigned int size) { (void)dev; (void)size; return 0; }
static inline bool capable(int cap) { (void)cap; return true; }
static inline bool drm_ioctl_flags(unsigned int nr, unsigned int *flags) {
    (void)nr; if (flags) *flags = 0; return true;
}
static inline long drm_ioctl(struct file *filp, unsigned int cmd, unsigned long arg) { (void)filp; (void)cmd; (void)arg; return 0; }
static inline int drm_open(void *inode, struct file *filp) { (void)inode; (void)filp; return 0; }
static inline int drm_release(void *inode, struct file *filp) { (void)inode; (void)filp; return 0; }
static inline bool ttm_resource_manager_used(const void *man) { (void)man; return true; }
static inline void ttm_resource_manager_create_debugfs(void *man, void *root, const char *name) { (void)man; (void)root; (void)name; }
static inline long ttm_device_swapout(void *bdev, void *ctx, gfp_t gfp_flags) { (void)bdev; (void)ctx; (void)gfp_flags; return 0; }
static inline void __drm_atomic_helper_crtc_duplicate_state(void *crtc, void *state) { (void)crtc; (void)state; }
static inline void __drm_atomic_helper_crtc_destroy_state(void *state) { (void)state; }
static inline void __drm_atomic_helper_crtc_reset(void *crtc, void *state) { (void)crtc; (void)state; }
static inline void __drm_atomic_helper_plane_duplicate_state(void *plane, void *state) { (void)plane; (void)state; }
static inline void __drm_atomic_helper_plane_reset(void *plane, void *state) { (void)plane; (void)state; }
static inline void __drm_atomic_helper_connector_duplicate_state(void *conn, void *state) { (void)conn; (void)state; }
static inline void __drm_atomic_helper_connector_destroy_state(void *state) { (void)state; }
static inline void __drm_atomic_helper_connector_reset(void *conn, void *state) { (void)conn; (void)state; }
static inline void drm_framebuffer_cleanup(void *fb) { (void)fb; }
static inline int drm_atomic_helper_dirtyfb(struct drm_framebuffer *fb, struct drm_file *file_priv, unsigned flags, unsigned color, void *clips, unsigned num_clips) {
    (void)fb; (void)file_priv; (void)flags; (void)color; (void)clips; (void)num_clips; return 0;
}
static inline bool drm_any_plane_has_format(void *dev, u32 format, u64 modifier) { (void)dev; (void)format; (void)modifier; return true; }
static inline void drm_helper_mode_fill_fb_struct(void *dev, void *fb, const void *mode_cmd) { (void)dev; (void)fb; (void)mode_cmd; }
static inline void drm_atomic_helper_commit_tail(struct drm_atomic_state *state) { (void)state; }
static inline void *drm_crtc_find(void *dev, void *file_priv, u32 id) { (void)dev; (void)file_priv; (void)id; return NULL; }
static inline void drm_modeset_acquire_init(struct drm_modeset_acquire_ctx *ctx, u32 flags) { (void)ctx; (void)flags; }
static inline void drm_modeset_acquire_fini(struct drm_modeset_acquire_ctx *ctx) { (void)ctx; }
static inline void drm_modeset_drop_locks(struct drm_modeset_acquire_ctx *ctx) { (void)ctx; }
#ifndef PCI_VENDOR_ID_VMWARE
#define PCI_VENDOR_ID_VMWARE 0x15ad
#endif
#ifndef PM_HIBERNATION_PREPARE
#define PM_HIBERNATION_PREPARE 0x0001
#define PM_POST_HIBERNATION    0x0002
#define PM_POST_RESTORE        0x0005
#endif
typedef struct pm_message { int event; } pm_message_t;
#ifndef MEMREMAP_WB
#define MEMREMAP_WB (1UL << 0)
#endif
#ifndef __stringify_1
#define __stringify_1(x...) #x
#define __stringify(x...)   __stringify_1(x)
#endif
#ifndef drm_module_pci_driver
#define drm_module_pci_driver(drv) \
    int __kpi_module_init_##drv(void) { return pci_register_driver(&(drv)); } \
    void __kpi_module_exit_##drv(void) { pci_unregister_driver(&(drv)); }
#endif
struct file_operations {
    void *owner;
    long (*unlocked_ioctl)(struct file *filp, unsigned int cmd, unsigned long arg);
    long (*compat_ioctl)(struct file *filp, unsigned int cmd, unsigned long arg);
    int (*open)(void *inode, struct file *filp);
    int (*release)(void *inode, struct file *filp);
    int (*mmap)(struct file *filp, struct vm_area_struct *vma);
    ssize_t (*read)(struct file *filp, char *buf, size_t count, loff_t *ppos);
    unsigned int (*poll)(struct file *filp, void *wait);
    loff_t (*llseek)(struct file *filp, loff_t offset, int whence);
    void (*fop_flags);
};
static inline loff_t noop_llseek(struct file *filp, loff_t offset, int whence) {
    (void)filp; (void)offset; (void)whence; return 0;
}
#define for_each_oldnew_crtc_in_state(__state, crtc, old_s, new_s, __i) \
    for ((__i) = 0; 0; (__i)++)
static inline void drm_modeset_backoff(struct drm_modeset_acquire_ctx *ctx) { (void)ctx; }
struct drm_mode_config_helper_funcs {
    int (*atomic_commit_setup)(struct drm_atomic_state *state);
    void (*atomic_commit_tail)(struct drm_atomic_state *state);
};
#define for_each_old_crtc_in_state(__state, crtc, old_crtc_state, __i) \
    for ((__i) = 0; 0; (__i)++)
#define for_each_new_crtc_in_state(__state, crtc, new_crtc_state, __i) \
    for ((__i) = 0; 0; (__i)++)
static inline void drm_sysfs_hotplug_event(void *dev) { (void)dev; }
static inline void *drm_property_create_range(void *dev, u32 flags, const char *name, u64 min, u64 max) {
    (void)dev; (void)flags; (void)name; (void)min; (void)max; return NULL;
}
#ifndef DRM_IOCTL_DEF_DRV
#define DRM_IOCTL_DEF_DRV(ioctl, _func, _flags) \
    [DRM_COMMAND_BASE + (DRM_##ioctl)] = { \
        .cmd = DRM_IOCTL_##ioctl, \
        .func = (int (*)(struct drm_device *, void *, struct drm_file *))(_func), \
        .flags = (_flags), \
        .name = #ioctl \
    }
#endif
struct drm_framebuffer;
struct drm_file;
struct drm_device;
struct drm_framebuffer_funcs {
    void (*destroy)(struct drm_framebuffer *fb);
    int (*create_handle)(struct drm_framebuffer *fb, struct drm_file *file_priv, unsigned int *handle);
    int (*dirty)(struct drm_framebuffer *fb, struct drm_file *file_priv, unsigned flags, unsigned color, void *clips, unsigned num_clips);
};
struct drm_ioctl_desc {
    unsigned int cmd;
    unsigned int flags;
    int (*func)(struct drm_device *dev, void *data, struct drm_file *file_priv);
    const char *name;
};
#ifndef TTM_BO_VM_NUM_PREFAULT
#define TTM_BO_VM_NUM_PREFAULT 16U
#endif
static inline void *kvmalloc_array(size_t n, size_t size, gfp_t flags) { return kcalloc(n, size, flags); }
static inline int drm_prime_sg_to_page_array(void *sgt, void *pages, int max_pages) {
    (void)sgt; (void)pages; (void)max_pages; return 0;
}
static inline pgprot_t ttm_io_prot(void *bo, void *res, pgprot_t tmp) { (void)bo; (void)res; return tmp; }
static inline void unmap_shared_mapping_range(void *mapping, loff_t holebegin, loff_t holelen) {
    (void)mapping; (void)holebegin; (void)holelen;
}
static inline unsigned long find_next_zero_bit(const unsigned long *addr, unsigned long size, unsigned long offset) {
    for (unsigned long i = offset; i < size; i++)
        if (!(addr[i / (sizeof(long) * 8)] & (1UL << (i % (sizeof(long) * 8)))))
            return i;
    return size;
}
static inline int ttm_bo_vm_reserve(void *bo, void *vmf) { (void)bo; (void)vmf; return 0; }
static inline void dma_resv_unlock(void *resv) { (void)resv; }
static inline int dma_resv_lock(void *resv, void *ctx) { (void)resv; (void)ctx; return 0; }
#ifndef pr_err
#define pr_err(fmt, ...) do { (void)(fmt); } while (0)
#endif
static inline void spin_lock_irq(void *lock) { spin_lock((spinlock_t *)lock); }
static inline void spin_unlock_irq(void *lock) { spin_unlock((spinlock_t *)lock); }
struct timespec64 { s64 tv_sec; long tv_nsec; };
static inline void ktime_get_ts64(struct timespec64 *ts) { if (ts) { ts->tv_sec = 0; ts->tv_nsec = 0; } }
#ifndef NSEC_PER_USEC
#define NSEC_PER_USEC 1000L
#endif
struct drm_pending_event {
    void *event;
    void *file_priv;
    struct list_head link;
    void (*destroy)(struct drm_pending_event *);
};
static inline void drm_send_event_locked(void *dev, void *e) { (void)dev; (void)e; }
static inline int drm_event_reserve_init(void *dev, void *file_priv, void *p, void *e) {
    (void)dev; (void)file_priv; (void)p; (void)e; return 0;
}
static inline void drm_event_cancel_free(void *dev, void *p) { (void)dev; (void)p; }
static inline pgprot_t vm_get_page_prot(unsigned long vm_flags) { (void)vm_flags; return PAGE_KERNEL; }
static inline unsigned long wp_shared_mapping_range(void *mapping, unsigned long start, unsigned long nr) {
    (void)mapping; (void)start; (void)nr;
    return 0;
}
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
#ifndef MODULE_VERSION
#define MODULE_VERSION(x)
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
static inline void ida_init(struct ida *ida) { (void)ida; }
static inline void ida_destroy(struct ida *ida) { (void)ida; }
static inline void ida_free(struct ida *ida, unsigned int id) { (void)ida; (void)id; }
#include <drm/ttm/ttm_resource.h>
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
static inline int test_bit(unsigned int nr, const volatile void *addr) {
    const volatile unsigned long *p = (const volatile unsigned long *)addr;
    return (p[nr / (sizeof(long) * 8)] & (1UL << (nr % (sizeof(long) * 8)))) != 0;
}
static inline bool dma_fence_is_signaled_locked(void *fence) { (void)fence; return false; }
static inline int dma_fence_signal_locked(void *fence) { (void)fence; return 0; }
static inline void dma_fence_free(void *fence) { (void)fence; }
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
    struct { void *sg; unsigned int sg_pgoffset; unsigned int max_ents; } base;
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
