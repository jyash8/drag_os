/* Clean-room DragOS LinuxKPI header: drm/drm_device.h & drm_drv.h core. */
#ifndef _DRAGOS_DRM_DEVICE_H
#define _DRAGOS_DRM_DEVICE_H

#include <linux/types.h>
#include <linux/err.h>
#include <linux/errno.h>
#include <linux/kernel.h>
#include <linux/kref.h>
#include <linux/list.h>
#include <linux/mutex.h>
#include <linux/workqueue.h>

#define DRIVER_GEM      (1U << 0)
#define DRIVER_MODESET  (1U << 1)
#define DRIVER_RENDER   (1U << 3)
#define DRIVER_ATOMIC   (1U << 4)
#define DRIVER_CURSOR_HOTSPOT (1U << 6)

struct drm_device;
struct drm_file;
struct drm_gem_object;
struct drm_atomic_state;
struct drm_mode_config_state;

struct drm_atomic_state;
struct drm_mode_create_dumb;
struct drm_gem_object;
struct dma_buf_attachment;
struct sg_table;
struct drm_driver {
    u32 driver_features;
    const char *name;
    const char *desc;
    const char *date;
    const void *fops;
    int major;
    int minor;
    int patchlevel;
    int (*load)(struct drm_device *dev, unsigned long flags);
    void (*unload)(struct drm_device *dev);
    void (*release)(struct drm_device *dev);
    int (*open)(struct drm_device *dev, struct drm_file *file_priv);
    void (*postclose)(struct drm_device *dev, struct drm_file *file_priv);
    void (*gem_free_object)(struct drm_gem_object *obj);
    int (*atomic_check)(struct drm_device *dev, struct drm_atomic_state *state);
    int (*atomic_commit)(struct drm_device *dev, struct drm_atomic_state *state, bool nonblock);
    const void *ioctls;
    int num_ioctls;
    void (*master_set)(struct drm_device *dev, struct drm_file *file_priv, bool from_open);
    void (*master_drop)(struct drm_device *dev, struct drm_file *file_priv);
    int (*dumb_create)(struct drm_file *file_priv, struct drm_device *dev, struct drm_mode_create_dumb *args);
    int (*dumb_map_offset)(struct drm_file *file_priv, struct drm_device *dev, u32 handle, u64 *offset);
    int (*prime_fd_to_handle)(struct drm_device *dev, struct drm_file *file_priv, int prime_fd, u32 *handle);
    int (*prime_handle_to_fd)(struct drm_device *dev, struct drm_file *file_priv, u32 handle, u32 flags, int *prime_fd);
    struct drm_gem_object *(*gem_prime_import_sg_table)(struct drm_device *dev, struct dma_buf_attachment *attach, struct sg_table *sgt);
};

struct drm_file {
    int minor_id;
    bool master;
    bool atomic;
    bool authenticated;
    u8 _pad[1];
    void *driver_priv;
    void *handles;
    struct drm_minor *minor;
};

struct drm_device {
    struct kref refcount;
    struct device *dev;
    struct { struct drm_framebuffer *fb; } *fb_helper;
    const struct drm_driver *driver;
    void *dev_private;
    int primary_minor;
    int render_minor;
    u8 registered;
    u8 unplugged;
    u32 driver_features;
    struct drm_mode_config {
        struct mutex mutex;
        struct mutex connection_mutex;
        struct list_head crtc_list;
        struct list_head connector_list;
        void *state;
        int min_width, min_height, max_width, max_height;
        int preferred_depth;
        bool async_page_flip;
        int cursor_width, cursor_height;
        const struct drm_mode_config_funcs *funcs;
        void *suggested_x_property;
        void *suggested_y_property;
        int num_crtc;
        const void *helper_private;
    } mode_config;
    spinlock_t event_lock;
    struct drm_vblank_crtc *vblank;
    void *vma_offset_manager;
    void *primary;
    struct { void *i_mapping; } *anon_inode;
};

int drm_dev_init(struct drm_device *dev, const struct drm_driver *driver, void *parent);
struct drm_device *drm_dev_alloc(const struct drm_driver *driver, void *parent);
void drm_dev_get(struct drm_device *dev);
void drm_dev_put(struct drm_device *dev);
int drm_dev_register(struct drm_device *dev, unsigned long flags);
void drm_dev_unregister(struct drm_device *dev);
bool drm_dev_is_unplugged(const struct drm_device *dev);
bool drm_dev_enter(struct drm_device *dev, int *idx);
void drm_dev_exit(int idx);
bool drm_drv_uses_atomic_modeset(const struct drm_device *dev);
bool drm_core_check_feature(const struct drm_device *dev, unsigned int feature);

#define DRM_ERROR(fmt, ...) printk(KERN_ERR fmt, ##__VA_ARGS__)
#define DRM_WARN(fmt, ...)  printk(KERN_WARNING fmt, ##__VA_ARGS__)
#define DRM_INFO(fmt, ...)  printk(KERN_INFO fmt, ##__VA_ARGS__)
#define DRM_DEBUG(fmt, ...) do { } while (0)
#include <linux/interrupt.h>
static inline void drm_kms_helper_hotplug_event(struct drm_device *dev) { (void)dev; }
#ifndef list_for_each_entry
#define list_for_each_entry(pos, head, member) \
    for ((pos) = container_of((head)->next, typeof(*(pos)), member); \
         &(pos)->member != (head); \
         (pos) = container_of((pos)->member.next, typeof(*(pos)), member))
#endif
#include <linux/slab.h>
#ifndef __DRAGOS_STDINT_ALIAS
#define __DRAGOS_STDINT_ALIAS
typedef u32 uint32_t;
typedef u64 uint64_t;
typedef s32 int32_t;
typedef s64 int64_t;
typedef u16 uint16_t;
typedef u8  uint8_t;
#endif
#ifndef list_for_each_entry_safe
#define list_for_each_entry_safe(pos, n, head, member) \
    for ((pos) = container_of((head)->next, typeof(*(pos)), member), \
         (n) = container_of((pos)->member.next, typeof(*(pos)), member); \
         &(pos)->member != (head); \
         (pos) = (n), (n) = container_of((n)->member.next, typeof(*(n)), member))
#endif
#endif /* _DRAGOS_DRM_DEVICE_H */
