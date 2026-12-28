/* Clean-room DragOS LinuxKPI header: drm/drm_modeset.h */
#ifndef _DRAGOS_DRM_MODESET_H
#define _DRAGOS_DRM_MODESET_H

#include <drm/drm_device.h>
#include <linux/iosys-map.h>

#define DRM_MODE_OBJECT_CRTC      0xccccccccU
#define DRM_MODE_OBJECT_CONNECTOR 0xc0c0c0c0U
#define DRM_MODE_OBJECT_ENCODER   0xe0e0e0e0U
#define DRM_MODE_OBJECT_MODE      0xdedededeU
#define DRM_MODE_OBJECT_PROPERTY  0xb0b0b0b0U
#define DRM_MODE_OBJECT_FB        0xfbfbfbfbU
#define DRM_MODE_OBJECT_PLANE     0xeeeeeeeeU

struct drm_plane_funcs;
struct drm_atomic_state;
struct drm_mode_config_funcs;
struct drm_mode_fb_cmd2;
struct drm_mode_config_funcs_dummy;
struct drm_crtc_funcs;
struct drm_encoder_funcs;
struct drm_connector_funcs;

struct drm_mode_object {
    u32 id;
    u32 obj_type;
    struct kref refcount;
};

struct drm_format_info {
    u32 format;
    u8 num_planes;
    u8 cpp[4];
    u8 depth;
};

#ifndef _DRAGOS_DRM_MODE_RECT_DEFINED
#define _DRAGOS_DRM_MODE_RECT_DEFINED
struct drm_mode_rect {
    s32 x1, y1, x2, y2;
};
#endif

struct drm_plane_state {
    struct drm_framebuffer *fb;
    struct drm_crtc *crtc;
    s32 crtc_x, crtc_y;
    u32 crtc_w, crtc_h;
    u32 src_x, src_y, src_w, src_h;
    s32 hotspot_x, hotspot_y;
    struct drm_atomic_state *state;
    bool ignore_damage_clips;
};

struct drm_connector_list_iter {
    struct drm_device *dev;
    struct drm_connector *conn;
};

static inline int drm_modeset_lock(struct mutex *m, void *ctx) { (void)ctx; mutex_lock(m); return 0; }
static inline void drm_modeset_unlock(struct mutex *m) { mutex_unlock(m); }

struct drm_plane {
    struct drm_mode_object base;
    struct drm_device *dev;
    u32 possible_crtcs;
    unsigned int plane_type;
    struct drm_plane_state *state;
};

struct drm_display_mode {
    struct list_head head;
    int hdisplay, vdisplay;
    int htotal, vtotal;
    int hsync_start, hsync_end;
    int vsync_start, vsync_end;
    int clock;
    int crtc_clock;
    unsigned int type;
    unsigned int flags;
    int width_mm, height_mm;
    char name[32];
};

struct drm_crtc_state {
    bool enable;
    bool active;
    bool mode_changed;
    u32 connector_mask;
    u32 plane_mask;
    struct drm_crtc *crtc;
    void *event;
    struct drm_display_mode mode;
    struct drm_display_mode adjusted_mode;
};

struct drm_modeset_lock {
    struct { struct { int base; } mutex; };
};

struct drm_crtc {
    struct drm_mode_object base;
    struct drm_device *dev;
    struct drm_plane *primary;
    struct drm_plane *cursor;
    bool enabled;
    int x;
    int y;
    struct drm_crtc_state *state;
    struct list_head head;
    struct list_head modes;
    bool interlace_allowed;
    bool doublescan_allowed;
    struct drm_display_mode mode;
    unsigned int index;
    struct drm_modeset_lock mutex;
};

struct drm_encoder {
    struct drm_mode_object base;
    struct drm_device *dev;
    int encoder_type;
    u32 possible_crtcs;
    u32 possible_clones;
};

struct drm_connector {
    struct drm_mode_object base;
    struct drm_device *dev;
    int connector_type;
    u32 encoder_id;
    bool registered;
    struct list_head head;
    struct list_head modes;
    bool interlace_allowed;
    bool doublescan_allowed;
    struct drm_connector_state *state;
    int status;
};

struct drm_framebuffer {
    struct drm_mode_object base;
    struct drm_device *dev;
    u32 width;
    u32 height;
    u32 pitches[4];
    const struct drm_format_info *format;
    struct drm_gem_object *obj[4];
    void *driver_priv;
};

int drm_mode_config_init(struct drm_device *dev);
void drm_mode_config_cleanup(struct drm_device *dev);
void drm_mode_config_reset(struct drm_device *dev);
struct drm_mode_object *drm_mode_object_find(struct drm_device *dev, u32 id, u32 obj_type);
int drm_universal_plane_init(struct drm_device *dev, struct drm_plane *plane, u32 possible_crtcs, const struct drm_plane_funcs *funcs, const u32 *formats, unsigned int format_count, const u64 *format_modifiers, unsigned int plane_type, const char *name, ...);
int drm_crtc_init_with_planes(struct drm_device *dev, struct drm_crtc *crtc, struct drm_plane *primary, struct drm_plane *cursor, const struct drm_crtc_funcs *funcs, const char *name, ...);
int drm_encoder_init(struct drm_device *dev, struct drm_encoder *encoder, const struct drm_encoder_funcs *funcs, int encoder_type, const char *name, ...);
int drm_connector_init(struct drm_device *dev, struct drm_connector *connector, const struct drm_connector_funcs *funcs, int connector_type);
int drm_connector_attach_encoder(struct drm_connector *connector, struct drm_encoder *encoder);
int drm_connector_register(struct drm_connector *connector);
void drm_connector_unregister(struct drm_connector *connector);
#ifndef drm_framebuffer_init
int drm_framebuffer_init(struct drm_device *dev, struct drm_framebuffer *fb);
#endif
void drm_framebuffer_get(struct drm_framebuffer *fb);
void drm_framebuffer_put(struct drm_framebuffer *fb);
#ifndef drm_framebuffer_lookup
struct drm_framebuffer *drm_framebuffer_lookup(struct drm_device *dev, u32 id);
#endif

static inline void drm_connector_list_iter_begin(struct drm_device *dev, struct drm_connector_list_iter *iter) {
    iter->dev = dev; iter->conn = NULL;
}
static inline void drm_connector_list_iter_end(struct drm_connector_list_iter *iter) {
    iter->conn = NULL;
}
static inline struct drm_connector *drm_connector_list_iter_next(struct drm_connector_list_iter *iter) {
    (void)iter; return NULL;
}
#define drm_for_each_connector_iter(connector, iter) \
    while (((connector) = drm_connector_list_iter_next(iter)) != NULL)
struct drm_modeset_acquire_ctx;
struct drm_connector_state;

struct drm_crtc_funcs {
    void (*reset)(struct drm_crtc *crtc);
    void (*destroy)(struct drm_crtc *crtc);
    int (*set_config)(void *set, void *ctx);
    int (*page_flip)(struct drm_crtc *crtc, struct drm_framebuffer *fb, void *event, u32 flags, void *ctx);
    struct drm_crtc_state *(*atomic_duplicate_state)(struct drm_crtc *crtc);
    void (*atomic_destroy_state)(struct drm_crtc *crtc, struct drm_crtc_state *state);
    int (*gamma_set)(struct drm_crtc *crtc, u16 *r, u16 *g, u16 *b, u32 size, struct drm_modeset_acquire_ctx *ctx);
    int (*enable_vblank)(struct drm_crtc *crtc);
    void (*disable_vblank)(struct drm_crtc *crtc);
    bool (*get_vblank_timestamp)(struct drm_crtc *crtc, int *max_error, s64 *vblank_time, bool in_vblank_irq);
    const char *const *(*get_crc_sources)(struct drm_crtc *crtc, size_t *count);
    int (*set_crc_source)(struct drm_crtc *crtc, const char *source);
    int (*verify_crc_source)(struct drm_crtc *crtc, const char *source, size_t *values_cnt);
};

struct drm_crtc_helper_funcs {
    void (*atomic_enable)(struct drm_crtc *crtc, struct drm_atomic_state *state);
    void (*atomic_disable)(struct drm_crtc *crtc, struct drm_atomic_state *state);
    void (*atomic_flush)(struct drm_crtc *crtc, struct drm_atomic_state *state);
    void (*prepare)(struct drm_crtc *crtc);
    void (*mode_set_nofb)(struct drm_crtc *crtc);
    int (*atomic_check)(struct drm_crtc *crtc, struct drm_atomic_state *state);
    void (*atomic_begin)(struct drm_crtc *crtc, struct drm_atomic_state *state);
};

struct drm_plane_funcs {
    int (*update_plane)(void);
    int (*disable_plane)(void);
    void (*destroy)(struct drm_plane *plane);
    void (*reset)(struct drm_plane *plane);
    struct drm_plane_state *(*atomic_duplicate_state)(struct drm_plane *plane);
    void (*atomic_destroy_state)(struct drm_plane *plane, struct drm_plane_state *state);
};

struct drm_plane_helper_funcs {
    int (*prepare_fb)(struct drm_plane *plane, struct drm_plane_state *state);
    void (*cleanup_fb)(struct drm_plane *plane, struct drm_plane_state *state);
    int (*atomic_check)(struct drm_plane *plane, struct drm_atomic_state *state);
    void (*atomic_update)(struct drm_plane *plane, struct drm_atomic_state *state);
    void (*atomic_disable)(struct drm_plane *plane, struct drm_atomic_state *state);
};

struct drm_encoder_funcs {
    void (*destroy)(struct drm_encoder *encoder);
};

enum drm_connector_status {
    connector_status_connected = 1,
    connector_status_disconnected = 2,
    connector_status_unknown = 3,
};

enum drm_mode_status {
    MODE_OK = 0,
    MODE_MEM = 22,
};

struct drm_connector_funcs {
    enum drm_connector_status (*detect)(struct drm_connector *conn, bool force);
    int (*fill_modes)(struct drm_connector *conn, u32 max_width, u32 max_height);
    void (*destroy)(struct drm_connector *conn);
    void (*reset)(struct drm_connector *conn);
    struct drm_connector_state *(*atomic_duplicate_state)(struct drm_connector *conn);
    void (*atomic_destroy_state)(struct drm_connector *conn, struct drm_connector_state *state);
    int (*dpms)(struct drm_connector *conn, int mode);
};

struct drm_connector_helper_funcs {
    int (*get_modes)(struct drm_connector *conn);
    enum drm_mode_status (*mode_valid)(struct drm_connector *conn, struct drm_display_mode *mode);
    int (*atomic_check)(struct drm_connector *conn, struct drm_atomic_state *state);
};

struct drm_mode_config_funcs {
    struct drm_framebuffer *(*fb_create)(struct drm_device *dev, struct drm_file *file_priv, const struct drm_mode_fb_cmd2 *mode_cmd);
    int (*atomic_check)(struct drm_device *dev, struct drm_atomic_state *state);
    int (*mode_valid)(struct drm_device *dev, const struct drm_display_mode *mode);
    int (*atomic_commit)(struct drm_device *dev, struct drm_atomic_state *state, bool nonblock);
};

static inline bool drm_atomic_crtc_needs_modeset(const struct drm_crtc_state *state) {
    return state && state->enable;
}
#ifndef DRM_PLANE_NO_SCALING
#define DRM_PLANE_NO_SCALING (1 << 16)
#endif
#ifndef DRM_MODE_TYPE_DRIVER
#define DRM_MODE_TYPE_DRIVER    (1 << 6)
#define DRM_MODE_TYPE_PREFERRED (1 << 3)
#define DRM_MODE_CONNECTOR_VGA  1
#define DRM_MODE_ENCODER_DAC    1
#define DRM_PLANE_TYPE_PRIMARY  1
#define DRM_PLANE_TYPE_CURSOR   2
#define DRM_MODE_PROP_RANGE     (1 << 1)
#endif
#ifndef drm_crtc_helper_add
#define drm_crtc_helper_add(crtc, funcs) do { (void)(crtc); (void)(funcs); } while (0)
#define drm_plane_helper_add(plane, funcs) do { (void)(plane); (void)(funcs); } while (0)
#define drm_connector_helper_add(conn, funcs) do { (void)(conn); (void)(funcs); } while (0)
#define drm_crtc_index(crtc) (0U)
#endif
static inline void drm_crtc_cleanup(struct drm_crtc *crtc) { (void)crtc; }
static inline void drm_plane_cleanup(struct drm_plane *plane) { (void)plane; }
static inline void drm_encoder_cleanup(struct drm_encoder *enc) { (void)enc; }
static inline void drm_connector_cleanup(struct drm_connector *conn) { (void)conn; }
static inline struct drm_plane_state *drm_atomic_get_new_plane_state(struct drm_atomic_state *s, struct drm_plane *p) { (void)s; return p ? p->state : NULL; }
static inline struct drm_plane_state *drm_atomic_get_old_plane_state(struct drm_atomic_state *s, struct drm_plane *p) { (void)s; return p ? p->state : NULL; }
static inline struct drm_crtc_state *drm_atomic_get_existing_crtc_state(struct drm_atomic_state *s, struct drm_crtc *c) { (void)s; return c ? c->state : NULL; }
static inline int drm_atomic_helper_check_plane_state(struct drm_plane_state *ps, const struct drm_crtc_state *cs, int min_scale, int max_scale, bool can_pos, bool can_upd) {
    (void)ps; (void)cs; (void)min_scale; (void)max_scale; (void)can_pos; (void)can_upd; return 0;
}
static inline struct drm_mode_rect *drm_plane_get_damage_clips(const struct drm_plane_state *ps) { (void)ps; return NULL; }
static inline u32 drm_plane_get_damage_clips_count(const struct drm_plane_state *ps) { (void)ps; return 0; }
int drm_atomic_helper_set_config(void *set, void *ctx);
int drm_atomic_helper_page_flip(struct drm_crtc *crtc, struct drm_framebuffer *fb, void *event, u32 flags, void *ctx);
void drm_atomic_helper_crtc_reset(struct drm_crtc *crtc);
struct drm_crtc_state *drm_atomic_helper_crtc_duplicate_state(struct drm_crtc *crtc);
void drm_atomic_helper_crtc_destroy_state(struct drm_crtc *crtc, struct drm_crtc_state *state);
void drm_atomic_helper_plane_reset(struct drm_plane *plane);
struct drm_plane_state *drm_atomic_helper_plane_duplicate_state(struct drm_plane *plane);
void drm_atomic_helper_plane_destroy_state(struct drm_plane *plane, struct drm_plane_state *state);
int drm_atomic_helper_update_plane(void);
int drm_atomic_helper_disable_plane(void);
void drm_atomic_helper_connector_reset(struct drm_connector *conn);
struct drm_connector_state *drm_atomic_helper_connector_duplicate_state(struct drm_connector *conn);
void drm_atomic_helper_connector_destroy_state(struct drm_connector *conn, struct drm_connector_state *state);
int drm_helper_probe_single_connector_modes(struct drm_connector *conn, u32 max_x, u32 max_y);
int drm_gem_vram_plane_helper_prepare_fb(struct drm_plane *plane, struct drm_plane_state *state);
void drm_gem_vram_plane_helper_cleanup_fb(struct drm_plane *plane, struct drm_plane_state *state);
struct drm_framebuffer *drm_gem_fb_create(struct drm_device *dev, struct drm_file *file_priv, const void *mode_cmd);
enum drm_plane_type {
    DRM_PLANE_TYPE_OVERLAY = 0,
    DRM_PLANE_TYPE_PRIMARY_E = 1,
    DRM_PLANE_TYPE_CURSOR_E = 2,
};
struct drm_shadow_plane_state {
    struct drm_plane_state base;
    struct iosys_map data[4];
};
static inline struct drm_shadow_plane_state *to_drm_shadow_plane_state(struct drm_plane_state *ps) {
    return (struct drm_shadow_plane_state *)ps;
}
#ifndef DRM_GEM_SHADOW_PLANE_HELPER_FUNCS
#define DRM_GEM_SHADOW_PLANE_HELPER_FUNCS .prepare_fb = NULL
#define DRM_GEM_SHADOW_PLANE_FUNCS .reset = NULL
#define DRM_GEM_VRAM_PLANE_HELPER_FUNCS .prepare_fb = NULL
#endif
static inline void drm_plane_helper_destroy(struct drm_plane *p) { (void)p; }
static inline int drm_mode_crtc_set_gamma_size(struct drm_crtc *c, int sz) { (void)c; (void)sz; return 0; }
static inline int drm_connector_update_edid_property(struct drm_connector *c, const void *edid) { (void)c; (void)edid; return 0; }
static inline int drm_add_modes_noedid(struct drm_connector *c, int hx, int vy) { (void)c; (void)hx; (void)vy; return 0; }
static inline struct drm_display_mode *drm_cvt_mode(struct drm_device *d, int hd, int vd, int vr, bool red, bool interl, bool rb) {
    (void)d; (void)hd; (void)vd; (void)vr; (void)red; (void)interl; (void)rb; return NULL;
}
static inline void drm_mode_probed_add(struct drm_connector *c, struct drm_display_mode *m) { (void)c; (void)m; }
static inline int drm_object_property_set_value(struct drm_mode_object *o, void *prop, u64 val) { (void)o; (void)prop; (void)val; return 0; }
static inline int drm_connector_attach_suggested_x_property(struct drm_connector *c) { (void)c; return 0; }
static inline int drm_connector_attach_suggested_y_property(struct drm_connector *c) { (void)c; return 0; }
static inline int drm_mode_create_suggested_offset_properties(struct drm_device *d) { (void)d; return 0; }
static inline void drm_mode_set_name(struct drm_display_mode *m) { (void)m; }
static inline void drm_object_attach_property(struct drm_mode_object *o, void *prop, u64 val) { (void)o; (void)prop; (void)val; }
static inline int drm_connector_set_panel_orientation(struct drm_connector *c, int o) { (void)c; (void)o; return 0; }
static inline void drm_connector_set_link_status_property(struct drm_connector *c, int s) { (void)c; (void)s; }
static inline void drm_mode_destroy(struct drm_device *d, struct drm_display_mode *m) { (void)d; (void)m; }
struct drm_framebuffer *drm_gem_fb_create_with_dirty(struct drm_device *dev, struct drm_file *file_priv, const struct drm_mode_fb_cmd2 *mode_cmd);
int drm_vram_helper_mode_valid(struct drm_device *dev, const struct drm_display_mode *mode);
#endif /* _DRAGOS_DRM_MODESET_H */
