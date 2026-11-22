#define GL_GLEXT_PROTOTYPES 1
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdarg.h>
#include <sys/uio.h>
#include <GL/gl.h>
#include <virgl/virglrenderer.h>

static void *tout;
static FILE *fdump;
static unsigned long g_iov[2][4096][2];
static int g_niov[2];
static int g_n_submit = 0;
static int g_dump_n = 0;
typedef int EGLBoolean;
static void dump_submit_stream(void *buffer, int ctx_id, int ndw);
static void tlog(const char *fmt, ...) __attribute__((format (printf, 1, 2)));
static void patch_gl_slots(void);
static void check_and_dump_res(int res_id, const char *prefix);
static void dump_guest_backing(int slot, int res_id);
static void readback_res(int res_id, unsigned width, unsigned height, unsigned stride, int ctx);

/* hooked GL forward decls */
void hooked_DRAW_ARRAYS(GLenum mode, GLint first, GLsizei count);
void hooked_DRAW_ELEMENTS(GLenum mode, GLsizei count, GLenum type, const void *indices);
void hooked_BLIT(GLint sx0, GLint sy0, GLint sx1, GLint sy1, GLint dx0, GLint dy0, GLint dx1, GLint dy1, GLbitfield mask, GLenum filter);
void hooked_TEXIMAGE2D(GLenum target, GLint level, GLint internalformat, GLsizei width, GLsizei height, GLint border, GLenum format, GLenum type, const void *pixels);
void hooked_TEXSUBIMAGE2D(GLenum target, GLint level, GLint xoff, GLint yoff, GLsizei width, GLsizei height, GLenum format, GLenum type, const void *pixels);
void hooked_TEXSTORAGE2D(GLenum target, GLsizei levels, GLenum internalformat, GLsizei width, GLsizei height);
void hooked_TEXSTORAGEMEM2D(GLenum target, GLsizei levels, GLenum internalformat, GLsizei width, GLsizei height, GLuint memory, GLuint offset);
void hooked_FBO_TEX(GLenum target, GLenum attachment, GLenum textarget, GLuint texture, GLint level);
void hooked_CLEAR(GLbitfield mask);
void hooked_READPIX(GLint x, GLint y, GLsizei w, GLsizei h, GLenum fmt, GLenum type, void *data);
void hooked_BINDTEX(GLenum target, GLuint texture);
void hooked_BINDFBO(GLenum target, GLuint framebuffer);
void hooked_VIEWPORT(GLint x, GLint y, GLsizei width, GLsizei height);
void hooked_COPYTEXSUBIMAGE2D(GLenum target, GLint level, GLint xoffset, GLint yoffset, GLint x, GLint y, GLsizei width, GLsizei height);
void hooked_COPYIMAGESUBDATA(GLuint srcName, GLenum srcTarget, GLint srcLevel, GLint srcX, GLint srcY, GLint srcZ, GLuint dstName, GLenum dstTarget, GLint dstLevel, GLint dstX, GLint dstY, GLint dstZ, GLsizei srcWidth, GLsizei srcHeight, GLsizei srcDepth);
void hooked_DRAWRANGEELEMENTS(GLenum mode, GLuint start, GLuint end, GLsizei count, GLenum type, const void *indices);
void hooked_DRAWARRAYSINSTANCED(GLenum mode, GLint first, GLsizei count, GLsizei instancecount);
void hooked_DRAWELEMENTSINSTANCED(GLenum mode, GLsizei count, GLenum type, const void *indices, GLsizei instancecount);
void hooked_DRAWELEMENTSBASEVERTEX(GLenum mode, GLsizei count, GLenum type, const void *indices, GLint basevertex);
void hooked_MULTIDRAWARRAYS(GLenum mode, const GLint *first, const GLsizei *count, GLsizei drawcount);
void hooked_MULTIDRAWELEMENTS(GLenum mode, const GLsizei *count, GLenum type, const void *const *indices, GLsizei drawcount);
void hooked_MULTIDRAWELEMENTSINDIRECT(GLenum mode, GLenum type, const void *indirect, GLsizei drawcount, GLsizei stride);
void hooked_DRAWARRAYSINDIRECT(GLenum mode, const void *indirect);
void hooked_DRAWELEMENTSINDIRECT(GLenum mode, GLenum type, const void *indirect);
void hooked_TEXSUBIMAGE3D(GLenum target, GLint level, GLint xoffset, GLint yoffset, GLint zoffset, GLsizei width, GLsizei height, GLsizei depth, GLenum format, GLenum type, const void *pixels);
void hooked_TEXIMAGE3D(GLenum target, GLint level, GLint internalformat, GLsizei width, GLsizei height, GLsizei depth, GLint border, GLenum format, GLenum type, const void *pixels);
void hooked_GENTEXTURES(GLsizei n, GLuint *textures);
EGLBoolean hooked_eglMakeCurrent(void *dpy, void *draw, void *read, void *ctx);

/* ---------- dynamic symbol resolution ---------- */
static void *resolve_gl(const char *name) {
    void *p = dlsym(RTLD_DEFAULT, name);
    if (!p) p = dlsym(RTLD_NEXT, name);
    return p;
}
static void *get_real(const char *name) {
    /* QEMU dlopens libvirglrenderer with RTLD_LOCAL, so neither RTLD_NEXT nor
       RTLD_DEFAULT can see it. Worse: RTLD_DEFAULT resolves these names to
       *this* interposer, which recursed into ourselves (stack overflow, QEMU
       SIGSEGV on the first resource create). Resolve through an explicit
       handle instead. */
    static void *virgl_h = NULL;
    void *p = dlsym(RTLD_NEXT, name);
    if (!p) {
        if (!virgl_h) virgl_h = dlopen("libvirglrenderer.so.1", RTLD_LAZY | RTLD_GLOBAL);
        if (!virgl_h) virgl_h = dlopen("libvirglrenderer.so", RTLD_LAZY | RTLD_GLOBAL);
        if (virgl_h) p = dlsym(virgl_h, name);
    }
    return p;
}

/* ---------- virgl wrappers (content pass-through, logged) ---------- */
static void flushlog(void) { fflush(stdout); fflush(stderr); }

int virgl_renderer_resource_create(struct virgl_renderer_resource_create_args *args,
                                   struct iovec *iov, uint32_t num_iovs) {
    static int (*real_fn)(struct virgl_renderer_resource_create_args*, struct iovec*, uint32_t) = NULL;
    if (!real_fn) real_fn = (int (*)(struct virgl_renderer_resource_create_args*, struct iovec*, uint32_t))get_real("virgl_renderer_resource_create");
    int ret = real_fn ? real_fn(args, iov, num_iovs) : -1;
    if (args) {
        tlog("[CREATE] res=%u target=%u fmt=%u bind=0x%x %ux%u d=%u as=%u ll=%u ns=%u flags=0x%x iov=%u ret=%d",
             args->handle, args->target, args->format, args->bind,
             args->width, args->height, args->depth, args->array_size,
             args->last_level, args->nr_samples, args->flags, num_iovs, ret);
    }
    flushlog();
    return ret;
}

int virgl_renderer_resource_attach_iov(int res_handle, struct iovec *iov, int num_iovs) {
    static int (*real_fn)(int, struct iovec*, int) = NULL;
    if (!real_fn) real_fn = (int (*)(int, struct iovec*, int))get_real("virgl_renderer_resource_attach_iov");
    int ret = real_fn ? real_fn(res_handle, iov, num_iovs) : -1;
    int l0 = (num_iovs > 0 && iov) ? (int)iov[0].iov_len : 0;
    tlog("[ATTACH_IOV] res=%u n=%d iov0_len=%d ret=%d", res_handle, num_iovs, l0, ret);
    if (res_handle == 102 || res_handle == 111) {
        int n = num_iovs > 4096 ? 4096 : num_iovs;
        for (int k = 0; k < n && iov; k++) {
            g_iov[res_handle == 102 ? 0 : 1][k][0] = (unsigned long)iov[k].iov_base;
            g_iov[res_handle == 102 ? 0 : 1][k][1] = iov[k].iov_len;
        }
        g_niov[res_handle == 102 ? 0 : 1] = n;
        tlog("[IOVCAP] res=%u captured %d iovs base0=%#lx len0=%lu", res_handle, n,
             n ? g_iov[res_handle == 102 ? 0 : 1][0][0] : 0, n ? g_iov[res_handle == 102 ? 0 : 1][0][1] : 0);
    }
    return ret;
}

void virgl_renderer_resource_detach_iov(int res_handle, struct iovec **iov, int *num_iovs) {
    static void (*real_fn)(int, struct iovec**, int*) = NULL;
    if (!real_fn) real_fn = (void (*)(int, struct iovec**, int*))get_real("virgl_renderer_resource_detach_iov");
    real_fn(res_handle, iov, num_iovs);
    tlog("[DETACH_IOV] res=%u n=%d", res_handle, num_iovs ? *num_iovs : -1);
}

int virgl_renderer_submit_cmd(void *buffer, int ctx_id, int ndw) {
    static int (*real_fn)(void*, int, int) = NULL;
    if (!real_fn) real_fn = (int (*)(void*, int, int))get_real("virgl_renderer_submit_cmd");
    g_n_submit++;
    /* GL slot patching is DISABLED: epoxy's lazy resolver calls back through
       the slot we overwrote, recursing into our own hook (SIGSEGV). The
       decisive data here is the host-texture dump, which resolves GL functions
       directly and does not need the slots. See scratch/EXPERIMENTS.md. */
    (void)patch_gl_slots;
    if (g_n_submit <= 200)
        dump_submit_stream(buffer, ctx_id, ndw);
    int ret = real_fn ? real_fn(buffer, ctx_id, ndw) : -1;
    if (g_n_submit == 13 || g_n_submit == 14 || g_n_submit == 25 ||
        g_n_submit == 30 || g_n_submit == 35 || g_n_submit == 40 || g_n_submit == 50) {
        void *(*p_eglcc)(void) = (void *(*)(void))resolve_gl("eglGetCurrentContext");
        tlog("[DUMPCTX] eglGetCurrentContext=%p", p_eglcc ? p_eglcc() : (void*)0);
        tlog("[TEXDUMP] dumping res 102/105/111 at submit #%d", g_n_submit);
        check_and_dump_res(102, "host_tex");
        check_and_dump_res(105, "host_tex");
        check_and_dump_res(111, "host_tex");
        readback_res(102, 1280, 800, 5120, 1);
        readback_res(106, 1280, 800, 5120, 1);
        readback_res(112, 1280, 800, 5120, 1);
        dump_guest_backing(0, 102);
        dump_guest_backing(1, 111);
        tlog("[SUBMIT] ctx=%d ndw=%d TOTAL_SUBMITS_SEEN=%d", ctx_id, ndw, g_n_submit);
    }
    return ret;
}

/* ---------- fulldump of submit stream ---------- */
static void dump_submit_stream(void *buffer, int ctx_id, int ndw) {
    uint32_t *d = (uint32_t*)buffer;
    FILE *f = fdump;
    if (!f) {
        const char *p = getenv("TRACE_FULLDUMP_OUT");
        f = fopen(p ? p : "/tmp/trace_fulldump_dragos.log", "w");
        fdump = f;
    }
    if (!f) return;
    fprintf(f, "=== SUBMIT ctx=%d ndw=%d ===\n", ctx_id, ndw);
    int i = 0;
    while (i + 1 < ndw) {
        uint32_t hdr = d[i];
        uint32_t type = hdr & 0xffff;
        uint32_t len = (hdr >> 16) & 0xffff;
        /* Frame layout: hdr dword, then `len` payload dwords; total = 1 + len.
           (The previous version advanced by `len`, desyncing the walk.) */
        if (len == 0 || len > ndw - i) break;
        int detailed = (type == 8 || type == 6 || type == 7 || type == 16 ||
                        type == 17 || type == 43 || type == 45 || len <= 16);
        if (detailed) {
            fprintf(f, "  cmd type=%u len=%u hdr=%08x off=%d payload:", type, len, hdr, i);
            for (int k = i + 1; k < i + 1 + (int)len && k < ndw; k++)
                fprintf(f, " %08x", d[k]);
            fprintf(f, "\n");
        } else {
            fprintf(f, "  cmd type=%u len=%u hdr=%08x off=%d (payload omitted)\n", type, len, hdr, i);
        }
        i += 1 + (int)len;
    }
    fflush(f);
}

/* ---------- logging ---------- */
static void tlog(const char *fmt, ...) {
    va_list ap;
    if (!tout) {
        const char *p = getenv("TRACE_VIRGL2_OUT");
        tout = fopen(p ? p : "/tmp/trace_virgl2.log", "a");
        if (!tout) tout = stderr;
        setvbuf(tout, NULL, _IOLBF, 8192);
    }
    va_start(ap, fmt);
    vfprintf(tout, fmt, ap);
    fprintf(tout, "\n");
    fflush(tout);
    va_end(ap);
}

/* ---------- host texture dumping ---------- */
static void dump_texture(GLuint tex_id, int width, int height, const char *raw_path, const char *ppm_path) {
    void (*p_genFbo)(GLsizei, GLuint*) = (void (*)(GLsizei, GLuint*))resolve_gl("glGenFramebuffers");
    void (*p_bindFbo)(GLenum, GLuint) = (void (*)(GLenum, GLuint))resolve_gl("glBindFramebuffer");
    void (*p_delFbo)(GLsizei, const GLuint*) = (void (*)(GLsizei, const GLuint*))resolve_gl("glDeleteFramebuffers");
    void (*p_fbTex)(GLenum, GLenum, GLenum, GLuint, GLint) = (void (*)(GLenum, GLenum, GLenum, GLuint, GLint))resolve_gl("glFramebufferTexture2D");
    void (*p_readPix)(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void*) = (void (*)(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void*))resolve_gl("glReadPixels");
    typedef void (*Gli)(GLenum, GLint, GLenum, GLint*);
    Gli gli = (Gli)resolve_gl("glGetTexLevelParameteriv");
    GLint tw=0, th=0, tfmt=0;
    if (gli) { gli(tex_id, 0, 0x2800, &tw); gli(tex_id, 0, 0x2801, &th); gli(tex_id, 0, 0x1908, &tfmt); }
    tlog("[TEXDUMP-pre] tex=%u req=%ux%u actual=%ux%u fmt=%#x", tex_id, width, height, tw, th, tfmt);
    if (!p_genFbo || !p_bindFbo || !p_fbTex || !p_readPix || !p_delFbo) {
        tlog("[TEXDUMP] missing FBO symbols");
        return;
    }
    void (*p_finish)(void) = (void (*)(void))resolve_gl("glFinish");
    if (p_finish) p_finish();
    GLint prev_fbo = 0;
    void (*p_getIntv)(GLenum, GLint*) = (void (*)(GLenum, GLint*))resolve_gl("glGetIntegerv");
    if (p_getIntv) p_getIntv(GL_FRAMEBUFFER_BINDING, &prev_fbo);
    GLuint fbo = 0;
    p_genFbo(1, &fbo);
    p_bindFbo(GL_FRAMEBUFFER, fbo);
    p_fbTex(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_id, 0);
    GLenum (*p_status)(GLenum fbo) = (GLenum (*)(GLenum))resolve_gl("glCheckFramebufferStatus");
    GLenum st = p_status ? p_status(GL_FRAMEBUFFER) : 0;
    size_t size = (size_t)width * height * 4;
    unsigned char *buf = (unsigned char*)calloc(1, size);
    if (buf) {
        p_readPix(0, 0, width, height, GL_RGBA, GL_UNSIGNED_BYTE, buf);
        FILE *f = fopen(raw_path, "wb");
        if (f) { fwrite(buf, 1, size, f); fclose(f); }
        /* snapshot numbered copy for shear analysis */
        char snap[256];
        snprintf(snap, sizeof(snap), "/tmp/host_tex_snap_%04d.raw", g_dump_n++);
        FILE *fs = fopen(snap, "wb");
        if (fs) { fwrite(buf, 1, size, fs); fclose(fs); }
        free(buf);
    }
    p_bindFbo(GL_FRAMEBUFFER, prev_fbo);
    p_delFbo(1, &fbo);
    tlog("[TEXDUMP] tex %u %dx%d status=0x%x -> %s", tex_id, width, height, st, raw_path);
}

static void check_and_dump_res(int res_id, const char *prefix) {
    int (*fn)(int, struct virgl_renderer_resource_info*) =
        (int (*)(int, struct virgl_renderer_resource_info*))get_real("virgl_renderer_resource_get_info");
    if (!fn) { tlog("[TEXDUMP] no resource_get_info"); return; }
    struct virgl_renderer_resource_info info;
    int ret = fn(res_id, &info);
    char raw[128];
    snprintf(raw, sizeof(raw), "/tmp/%s_%d.raw", prefix, res_id);
    if (ret == 0) {
        tlog("[TEXDUMP] res %d -> tex_id=%u %ux%u stride=%u fmt=%u", res_id, info.tex_id, info.width, info.height, info.stride, info.virgl_format);
        dump_texture(info.tex_id, info.width, info.height, raw, NULL);
        tlog("[TEXDUMP] resource_get_info(%d) ret=%d tex=%u", res_id, ret, info.tex_id);
    } else {
        tlog("[TEXDUMP] resource_get_info(%d) ret=%d", res_id, ret);
    }
}

static void dump_guest_backing(int slot, int res_id) {
    (void)slot; (void)res_id;
    char path[128];
    snprintf(path, sizeof(path), "/tmp/guest_backing_%d.raw", res_id);
    FILE *f = fopen(path, "wb");
    if (!f) return;
    size_t total = 0;
    for (int k = 0; k < g_niov[slot]; k++) {
        unsigned long base = g_iov[slot][k][0];
        size_t len = g_iov[slot][k][1];
        if (base && len) {
            fwrite((const void*)base, 1, len, f);
            total += len;
        }
    }
    fclose(f);
    tlog("[GUESTBACKING] res=%d wrote %zu bytes to %s", res_id, total, path);
}

/* Read back a resource's *host* storage via virglrenderer's official transfer
 * API. Unlike the GL-slot dump this needs no current EGL context, so it works
 * from the submit_cmd interposer (where eglGetCurrentContext() == NULL). */
struct vbox { uint32_t x, y, z, w, h, d; };
static void readback_res(int res_id, unsigned width, unsigned height, unsigned stride, int ctx) {
    static int (*fn)(uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
                     struct vbox *, uint64_t, struct iovec *, int) = NULL;
    if (!fn)
        fn = (int (*)(uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
                      struct vbox *, uint64_t, struct iovec *, int))
             get_real("virgl_renderer_transfer_read_iov");
    if (!fn) { tlog("[READBACK] no transfer_read_iov"); return; }
    size_t size = (size_t)stride * height;
    unsigned char *buf = (unsigned char*)calloc(1, size);
    if (!buf) return;
    struct iovec iov[1];
    iov[0].iov_base = buf;
    iov[0].iov_len = size;
    struct vbox box = {0, 0, 0, width, height, 1};
    int ret = fn((uint32_t)res_id, (uint32_t)ctx, 0, stride, stride * height,
                 &box, 0, iov, 1);
    char path[128];
    snprintf(path, sizeof(path), "/tmp/readback_%d.raw", res_id);
    FILE *f = fopen(path, "wb");
    if (f) { fwrite(buf, 1, size, f); fclose(f); }
    tlog("[READBACK] res=%d %ux%u stride=%u ctx=%d ret=%d -> %s",
         res_id, width, height, stride, ctx, ret, path);
    free(buf);
}

/* ------------------------- host GL-call hooks (epoxy slot patch) -------------------------
 * epoxy exports epoxy_gl* as function-pointer variables in writable .data. Swap slots after
 * epoxy is loaded (first virgl submit) and call through the previous value. Covers every draw
 * entry point vrend_draw_vbo may choose, copy paths, texture targets, blit endpoints, viewport,
 * egl context switches, and texture generation. Binds/log on change only where noted. */
enum {
  D_DRAW_ARRAYS,
  D_DRAW_ELEMENTS,
  D_BLIT,
  D_TEXIMAGE2D,
  D_TEXSUBIMAGE2D,
  D_TEXSTORAGE2D,
  D_TEXSTORAGEMEM2D,
  D_FBO_TEX,
  D_CLEAR,
  D_READPIX,
  D_BINDTEX,
  D_BINDFBO,
  D_VIEWPORT,
  D_COPYTEXSUBIMAGE2D,
  D_COPYIMAGESUBDATA,
  D_DRAWRANGEELEMENTS,
  D_DRAWARRAYSINSTANCED,
  D_DRAWELEMENTSINSTANCED,
  D_DRAWELEMENTSBASEVERTEX,
  D_MULTIDRAWARRAYS,
  D_MULTIDRAWELEMENTS,
  D_MULTIDRAWELEMENTSINDIRECT,
  D_DRAWARRAYSINDIRECT,
  D_DRAWELEMENTSINDIRECT,
  D_TEXSUBIMAGE3D,
  D_TEXIMAGE3D,
  D_EGLMAKE,
  D_GENTEXTURES,
  D_COUNT
};
static unsigned long g_oldgl[D_COUNT];
static long g_lastbind[D_COUNT];
static void *epoxy_h = NULL;

static void epoxy_ensure(void) {
    if (epoxy_h) return;
    epoxy_h = dlopen("libepoxy.so.0", RTLD_LAZY | RTLD_GLOBAL);
    if (!epoxy_h) epoxy_h = dlopen("libepoxy.so", RTLD_LAZY | RTLD_GLOBAL);
}

static void tlog_v(const char *fmt, va_list ap) {
    if (!tout) tlog("");
    vfprintf(tout, fmt, ap);
    fprintf(tout, "\n");
    fflush(tout);
}

static void tlog_if(int idx, int isbind, long val, const char *fmt, ...) {
    va_list ap;
    if (isbind) {
        if (g_lastbind[idx] == val) return;
        g_lastbind[idx] = val;
    }
    va_start(ap, fmt);
    tlog_v(fmt, ap);
    va_end(ap);
}

static const char *gl_mode_name(unsigned m) {
    switch (m) {
    case 0x0004: return "TRIANGLES";
    case 0x0005: return "TRI_STRIP";
    case 0x0006: return "TRI_FAN";
    case 0x0007: return "QUADS";
    case 0x0000: return "POINTS";
    case 0x0001: return "LINES";
    default: return "?";
    }
}

static int g_gentex_seen = 0;
void hooked_GENTEXTURES(GLsizei n, GLuint *textures);
EGLBoolean hooked_eglMakeCurrent(void *dpy, void *draw, void *read, void *ctx);

static void patch_gl_slot(int idx, const char *name, void *hook) {
    void **s;
    if (g_oldgl[idx]) return;
    epoxy_ensure();
    s = epoxy_h ? (void **)dlsym(epoxy_h, name) : NULL;
    if (!s) { tlog("[GLPATCH] miss %s", name); return; }
    g_oldgl[idx] = (unsigned long)*s;
    *s = hook;
    tlog("[GLPATCH] %s old=%#lx", name, g_oldgl[idx]);
}

void patch_gl_slots(void) {
    patch_gl_slot(D_DRAW_ARRAYS, "epoxy_glDrawArrays", (void*)hooked_DRAW_ARRAYS);
    patch_gl_slot(D_DRAW_ELEMENTS, "epoxy_glDrawElements", (void*)hooked_DRAW_ELEMENTS);
    patch_gl_slot(D_BLIT, "epoxy_glBlitFramebuffer", (void*)hooked_BLIT);
    patch_gl_slot(D_TEXIMAGE2D, "epoxy_glTexImage2D", (void*)hooked_TEXIMAGE2D);
    patch_gl_slot(D_TEXSUBIMAGE2D, "epoxy_glTexSubImage2D", (void*)hooked_TEXSUBIMAGE2D);
    patch_gl_slot(D_TEXSTORAGE2D, "epoxy_glTexStorage2D", (void*)hooked_TEXSTORAGE2D);
    patch_gl_slot(D_TEXSTORAGEMEM2D, "epoxy_glTexStorageMem2DEXT", (void*)hooked_TEXSTORAGEMEM2D);
    patch_gl_slot(D_FBO_TEX, "epoxy_glFramebufferTexture2D", (void*)hooked_FBO_TEX);
    patch_gl_slot(D_CLEAR, "epoxy_glClear", (void*)hooked_CLEAR);
    patch_gl_slot(D_READPIX, "epoxy_glReadPixels", (void*)hooked_READPIX);
    patch_gl_slot(D_BINDTEX, "epoxy_glBindTexture", (void*)hooked_BINDTEX);
    patch_gl_slot(D_BINDFBO, "epoxy_glBindFramebuffer", (void*)hooked_BINDFBO);
    patch_gl_slot(D_VIEWPORT, "epoxy_glViewport", (void*)hooked_VIEWPORT);
    patch_gl_slot(D_COPYTEXSUBIMAGE2D, "epoxy_glCopyTexSubImage2D", (void*)hooked_COPYTEXSUBIMAGE2D);
    patch_gl_slot(D_COPYIMAGESUBDATA, "epoxy_glCopyImageSubData", (void*)hooked_COPYIMAGESUBDATA);
    patch_gl_slot(D_DRAWRANGEELEMENTS, "epoxy_glDrawRangeElements", (void*)hooked_DRAWRANGEELEMENTS);
    patch_gl_slot(D_DRAWARRAYSINSTANCED, "epoxy_glDrawArraysInstanced", (void*)hooked_DRAWARRAYSINSTANCED);
    patch_gl_slot(D_DRAWELEMENTSINSTANCED, "epoxy_glDrawElementsInstanced", (void*)hooked_DRAWELEMENTSINSTANCED);
    patch_gl_slot(D_DRAWELEMENTSBASEVERTEX, "epoxy_glDrawElementsBaseVertex", (void*)hooked_DRAWELEMENTSBASEVERTEX);
    patch_gl_slot(D_MULTIDRAWARRAYS, "epoxy_glMultiDrawArrays", (void*)hooked_MULTIDRAWARRAYS);
    patch_gl_slot(D_MULTIDRAWELEMENTS, "epoxy_glMultiDrawElements", (void*)hooked_MULTIDRAWELEMENTS);
    patch_gl_slot(D_MULTIDRAWELEMENTSINDIRECT, "epoxy_glMultiDrawElementsIndirect", (void*)hooked_MULTIDRAWELEMENTSINDIRECT);
    patch_gl_slot(D_DRAWARRAYSINDIRECT, "epoxy_glDrawArraysIndirect", (void*)hooked_DRAWARRAYSINDIRECT);
    patch_gl_slot(D_DRAWELEMENTSINDIRECT, "epoxy_glDrawElementsIndirect", (void*)hooked_DRAWELEMENTSINDIRECT);
    patch_gl_slot(D_TEXSUBIMAGE3D, "epoxy_glTexSubImage3D", (void*)hooked_TEXSUBIMAGE3D);
    patch_gl_slot(D_TEXIMAGE3D, "epoxy_glTexImage3D", (void*)hooked_TEXIMAGE3D);
    patch_gl_slot(D_EGLMAKE, "epoxy_eglMakeCurrent", (void*)hooked_eglMakeCurrent);
    patch_gl_slot(D_GENTEXTURES, "epoxy_glGenTextures", (void*)hooked_GENTEXTURES);
}

/* EGL context tracking */
typedef int EGLBoolean;
EGLBoolean hooked_eglMakeCurrent(void *dpy, void *draw, void *read, void *ctx) {
    EGLBoolean (*real_fn)(void*, void*, void*, void*) = (EGLBoolean (*)(void*, void*, void*, void*))g_oldgl[D_EGLMAKE];
    EGLBoolean ret = 0;
    if (real_fn) ret = real_fn(dpy, draw, read, ctx);
    long id = (long)ctx ^ ((long)dpy << 3);
    tlog_if(D_EGLMAKE, 1, id, "[GL] MAKECUR ctx=%p dpy=%p draw=%p ret=%d", ctx, dpy, draw, (int)ret);
    return ret;
}


/* FBO attachment probe at each blit */


static void fb_probe(GLenum which, const char *tag) {
    typedef void (*AtF)(GLenum, GLenum, GLenum, GLint*);
    typedef void (*TiF)(GLenum, GLint, GLenum, GLint*);
    typedef void (*BtF2)(GLenum, GLuint);
    typedef void (*GiF2)(GLenum, GLint*);
    typedef void (*BrbF)(GLenum, unsigned);
    typedef void (*RbF)(GLenum, GLenum, GLint*);
    AtF atfn; TiF tifn; BtF2 btf; GiF2 gif; BrbF brb; RbF rbf;
    GLint fbo = -1, w = 0, h = 0, save = 0;
    unsigned name = 0;
    GLenum ot = 0;
    atfn = (AtF)resolve_gl("glGetFramebufferAttachmentParameteriv");
    tifn = (TiF)resolve_gl("glGetTexLevelParameteriv");
    btf  = (BtF2)resolve_gl("glBindTexture");
    gif  = (GiF2)resolve_gl("glGetIntegerv");
    brb  = (BrbF)resolve_gl("glBindRenderbuffer");
    rbf  = (RbF)resolve_gl("glGetRenderbufferParameteriv");
    if (!atfn || !tifn || !btf || !gif || !brb || !rbf) { tlog("[FB] missing-query-fns"); return; }
    GLenum p = (which == GL_READ_FRAMEBUFFER) ? GL_READ_FRAMEBUFFER_BINDING : GL_DRAW_FRAMEBUFFER_BINDING;
    gif(p, &fbo);
    atfn(which, GL_COLOR_ATTACHMENT0, GL_FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE, (GLint*)&ot);
    if (ot == GL_TEXTURE) {
        atfn(which, GL_COLOR_ATTACHMENT0, GL_FRAMEBUFFER_ATTACHMENT_OBJECT_NAME, (GLint*)&name);
        gif(GL_TEXTURE_BINDING_2D, &save);
        btf(GL_TEXTURE_2D, name);
        tifn(GL_TEXTURE_2D, 0, GL_TEXTURE_WIDTH, &w);
        tifn(GL_TEXTURE_2D, 0, GL_TEXTURE_HEIGHT, &h);
        btf(GL_TEXTURE_2D, (GLuint)save);
        tlog("[FB] %s fbo=%d tex=%u %dx%d", tag, fbo, name, w, h);
    } else if (ot == GL_RENDERBUFFER) {
        atfn(which, GL_COLOR_ATTACHMENT0, GL_FRAMEBUFFER_ATTACHMENT_OBJECT_NAME, (GLint*)&name);
        brb(GL_RENDERBUFFER, name);
        rbf(GL_RENDERBUFFER, GL_RENDERBUFFER_WIDTH, &w);
        rbf(GL_RENDERBUFFER, GL_RENDERBUFFER_HEIGHT, &h);
        brb(GL_RENDERBUFFER, 0);
        tlog("[FB] %s fbo=%d rb=%u %dx%d", tag, fbo, name, w, h);
    } else {
        tlog("[FB] %s fbo=%d att-type=%#x", tag, fbo, ot);
    }
}

/* ---------- hooked GL functions ---------- */
void hooked_DRAW_ARRAYS(GLenum mode, GLint first, GLsizei count) {
    void (*real_fn)(GLenum, GLint, GLsizei) = (void (*)(GLenum, GLint, GLsizei))g_oldgl[D_DRAW_ARRAYS];
    if (real_fn) real_fn(mode, first, count);
    tlog("[GL] DRAW_ARRAYS submit=%d mode=%s first=%d count=%d", g_n_submit, gl_mode_name(mode), first, count);
}

void hooked_DRAW_ELEMENTS(GLenum mode, GLsizei count, GLenum type, const void *indices) {
    void (*real_fn)(GLenum, GLsizei, GLenum, const void*) = (void (*)(GLenum, GLsizei, GLenum, const void*))g_oldgl[D_DRAW_ELEMENTS];
    if (real_fn) real_fn(mode, count, type, indices);
    tlog("[GL] DRAW_ELEMENTS submit=%d mode=%s count=%d type=%x", g_n_submit, gl_mode_name(mode), count, type);
}

void hooked_BLIT(GLint sx0, GLint sy0, GLint sx1, GLint sy1, GLint dx0, GLint dy0, GLint dx1, GLint dy1, GLbitfield mask, GLenum filter) {
    void (*real_fn)(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum) = (void (*)(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum))g_oldgl[D_BLIT];
    if (real_fn) real_fn(sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1, mask, filter);
    tlog("[GL] BLIT submit=%d src=(%d,%d)-(%d,%d) dst=(%d,%d)-(%d,%d) mask=%#lx", g_n_submit, sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1, (unsigned long)mask);
}

void hooked_TEXIMAGE2D(GLenum target, GLint level, GLint internalformat, GLsizei width, GLsizei height, GLint border, GLenum format, GLenum type, const void *pixels) {
    void (*real_fn)(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*) = (void (*)(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*))g_oldgl[D_TEXIMAGE2D];
    if (real_fn) real_fn(target, level, internalformat, width, height, border, format, type, pixels);
    tlog("[GL] TEXIMAGE2D submit=%d target=%x level=%d ifmt=%#x %dx%d fmt=%#x", g_n_submit, target, level, internalformat, width, height, format);
}

void hooked_TEXSUBIMAGE2D(GLenum target, GLint level, GLint xoff, GLint yoff, GLsizei width, GLsizei height, GLenum format, GLenum type, const void *pixels) {
    void (*real_fn)(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, const void*) = (void (*)(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, const void*))g_oldgl[D_TEXSUBIMAGE2D];
    if (real_fn) real_fn(target, level, xoff, yoff, width, height, format, type, pixels);
    tlog("[GL] TEXSUBIMAGE2D submit=%d target=%x level=%d at=(%d,%d) %dx%d fmt=%#x", g_n_submit, target, level, xoff, yoff, width, height, format);
}

void hooked_TEXSTORAGE2D(GLenum target, GLsizei levels, GLenum internalformat, GLsizei width, GLsizei height) {
    void (*real_fn)(GLenum, GLsizei, GLenum, GLsizei, GLsizei) = (void (*)(GLenum, GLsizei, GLenum, GLsizei, GLsizei))g_oldgl[D_TEXSTORAGE2D];
    if (real_fn) real_fn(target, levels, internalformat, width, height);
    tlog("[GL] TEXSTORAGE2D submit=%d target=%x levels=%d ifmt=%#x %dx%d", g_n_submit, target, levels, internalformat, width, height);
}


void hooked_TEXSTORAGEMEM2D(GLenum target, GLsizei levels, GLenum internalformat, GLsizei width, GLsizei height, GLuint memory, GLuint offset) {
    void (*real_fn)(GLenum, GLsizei, GLenum, GLsizei, GLsizei, GLuint, GLuint) = (void (*)(GLenum, GLsizei, GLenum, GLsizei, GLsizei, GLuint, GLuint))g_oldgl[D_TEXSTORAGEMEM2D];
    if (real_fn) real_fn(target, levels, internalformat, width, height, memory, offset);
    tlog("[GL] TEXSTORAGEMEM2D submit=%d target=%x levels=%d ifmt=%#x %dx%d mem=%u", g_n_submit, target, levels, internalformat, width, height, memory);
}

void hooked_FBO_TEX(GLenum target, GLenum attachment, GLenum textarget, GLuint texture, GLint level) {
    void (*real_fn)(GLenum, GLenum, GLenum, GLuint, GLint) = (void (*)(GLenum, GLenum, GLenum, GLuint, GLint))g_oldgl[D_FBO_TEX];
    if (real_fn) real_fn(target, attachment, textarget, texture, level);
    tlog("[GL] FBO_TEXTURE submit=%d attach=%x textarget=%x tex=%u lvl=%d", g_n_submit, attachment, textarget, texture, level);
}

void hooked_CLEAR(GLbitfield mask) {
    void (*real_fn)(GLbitfield) = (void (*)(GLbitfield))g_oldgl[D_CLEAR];
    if (real_fn) real_fn(mask);
    tlog("[GL] CLEAR submit=%d mask=%#lx", g_n_submit, (unsigned long)mask);
}

void hooked_READPIX(GLint x, GLint y, GLsizei w, GLsizei h, GLenum fmt, GLenum type, void *data) {
    void (*real_fn)(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void*) = (void (*)(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void*))g_oldgl[D_READPIX];
    if (real_fn) real_fn(x, y, w, h, fmt, type, data);
    tlog("[GL] READPIX submit=%d at=(%d,%d) %dx%d fmt=%#x type=%#x", g_n_submit, x, y, w, h, fmt, type);
}

void hooked_BINDTEX(GLenum target, GLuint texture) {
    void (*real_fn)(GLenum, GLuint) = (void (*)(GLenum, GLuint))g_oldgl[D_BINDTEX];
    if (real_fn) real_fn(target, texture);
    tlog_if(D_BINDTEX, 1, (long)texture, "[GL] BIND_TEX target=%x tex=%u", target, texture);
}

void hooked_BINDFBO(GLenum target, GLuint framebuffer) {
    void (*real_fn)(GLenum, GLuint) = (void (*)(GLenum, GLuint))g_oldgl[D_BINDFBO];
    if (real_fn) real_fn(target, framebuffer);
    tlog_if(D_BINDFBO, 1, (long)framebuffer, "[GL] BIND_FBO target=%x fbo=%u", target, framebuffer);
}

void hooked_VIEWPORT(GLint x, GLint y, GLsizei width, GLsizei height) {
    void (*real_fn)(GLint, GLint, GLsizei, GLsizei) = (void (*)(GLint, GLint, GLsizei, GLsizei))g_oldgl[D_VIEWPORT];
    if (real_fn) real_fn(x, y, width, height);
    tlog_if(D_VIEWPORT, 0, 0, "[GL] VIEWPORT at=(%d,%d) %dx%d", x, y, width, height);
}

void hooked_COPYTEXSUBIMAGE2D(GLenum target, GLint level, GLint xoffset, GLint yoffset, GLint x, GLint y, GLsizei width, GLsizei height) {
    void (*real_fn)(GLenum, GLint, GLint, GLint, GLint, GLint, GLsizei, GLsizei) = (void (*)(GLenum, GLint, GLint, GLint, GLint, GLint, GLsizei, GLsizei))g_oldgl[D_COPYTEXSUBIMAGE2D];
    if (real_fn) real_fn(target, level, xoffset, yoffset, x, y, width, height);
    tlog("[GL] COPYTEX2D submit=%d target=%x lvl=%d dst=(%d,%d) src=(%d,%d) %dx%d", g_n_submit, target, level, xoffset, yoffset, x, y, width, height);
}

void hooked_COPYIMAGESUBDATA(GLuint srcName, GLenum srcTarget, GLint srcLevel, GLint srcX, GLint srcY, GLint srcZ, GLuint dstName, GLenum dstTarget, GLint dstLevel, GLint dstX, GLint dstY, GLint dstZ, GLsizei srcWidth, GLsizei srcHeight, GLsizei srcDepth) {
    void (*real_fn)(GLuint, GLenum, GLint, GLint, GLint, GLint, GLuint, GLenum, GLint, GLint, GLint, GLint, GLsizei, GLsizei, GLsizei) = (void (*)(GLuint, GLenum, GLint, GLint, GLint, GLint, GLuint, GLenum, GLint, GLint, GLint, GLint, GLsizei, GLsizei, GLsizei))g_oldgl[D_COPYIMAGESUBDATA];
    if (real_fn) real_fn(srcName, srcTarget, srcLevel, srcX, srcY, srcZ, dstName, dstTarget, dstLevel, dstX, dstY, dstZ, srcWidth, srcHeight, srcDepth);
    tlog("[GL] COPYIMG submit=%d src=%u/%x lvl%d (%d,%d,%d) dst=%u/%x lvl%d (%d,%d,%d) %dx%dx%d", g_n_submit, srcName, srcTarget, srcLevel, srcX, srcY, srcZ, dstName, dstTarget, dstLevel, dstX, dstY, dstZ, srcWidth, srcHeight, srcDepth);
}

void hooked_DRAWRANGEELEMENTS(GLenum mode, GLuint start, GLuint end, GLsizei count, GLenum type, const void *indices) {
    void (*real_fn)(GLenum, GLuint, GLuint, GLsizei, GLenum, const void*) = (void (*)(GLenum, GLuint, GLuint, GLsizei, GLenum, const void*))g_oldgl[D_DRAWRANGEELEMENTS];
    if (real_fn) real_fn(mode, start, end, count, type, indices);
    tlog("[GL] DRAWRANGE submit=%d mode=%s start=%u end=%u count=%d type=%x", g_n_submit, gl_mode_name(mode), start, end, count, type);
}

void hooked_DRAWARRAYSINSTANCED(GLenum mode, GLint first, GLsizei count, GLsizei instancecount) {
    void (*real_fn)(GLenum, GLint, GLsizei, GLsizei) = (void (*)(GLenum, GLint, GLsizei, GLsizei))g_oldgl[D_DRAWARRAYSINSTANCED];
    if (real_fn) real_fn(mode, first, count, instancecount);
    tlog("[GL] DRAWARR_INST submit=%d mode=%s first=%d count=%d inst=%d", g_n_submit, gl_mode_name(mode), first, count, instancecount);
}

void hooked_DRAWELEMENTSINSTANCED(GLenum mode, GLsizei count, GLenum type, const void *indices, GLsizei instancecount) {
    void (*real_fn)(GLenum, GLsizei, GLenum, const void*, GLsizei) = (void (*)(GLenum, GLsizei, GLenum, const void*, GLsizei))g_oldgl[D_DRAWELEMENTSINSTANCED];
    if (real_fn) real_fn(mode, count, type, indices, instancecount);
    tlog("[GL] DRAWELEM_INST submit=%d mode=%s count=%d type=%x inst=%d", g_n_submit, gl_mode_name(mode), count, type, instancecount);
}

void hooked_DRAWELEMENTSBASEVERTEX(GLenum mode, GLsizei count, GLenum type, const void *indices, GLint basevertex) {
    void (*real_fn)(GLenum, GLsizei, GLenum, const void*, GLint) = (void (*)(GLenum, GLsizei, GLenum, const void*, GLint))g_oldgl[D_DRAWELEMENTSBASEVERTEX];
    if (real_fn) real_fn(mode, count, type, indices, basevertex);
    tlog("[GL] DRAWELEM_BV submit=%d mode=%s count=%d type=%x bv=%d", g_n_submit, gl_mode_name(mode), count, type, basevertex);
}

void hooked_MULTIDRAWARRAYS(GLenum mode, const GLint *first, const GLsizei *count, GLsizei drawcount) {
    void (*real_fn)(GLenum, const GLint*, const GLsizei*, GLsizei) = (void (*)(GLenum, const GLint*, const GLsizei*, GLsizei))g_oldgl[D_MULTIDRAWARRAYS];
    if (real_fn) real_fn(mode, first, count, drawcount);
    tlog("[GL] MULTIDRAW_ARR submit=%d mode=%s drawcount=%d", g_n_submit, gl_mode_name(mode), drawcount);
}

void hooked_MULTIDRAWELEMENTS(GLenum mode, const GLsizei *count, GLenum type, const void *const *indices, GLsizei drawcount) {
    void (*real_fn)(GLenum, const GLsizei*, GLenum, const void *const *, GLsizei) = (void (*)(GLenum, const GLsizei*, GLenum, const void *const *, GLsizei))g_oldgl[D_MULTIDRAWELEMENTS];
    if (real_fn) real_fn(mode, count, type, indices, drawcount);
    tlog("[GL] MULTIDRAW_ELEM submit=%d mode=%s drawcount=%d", g_n_submit, gl_mode_name(mode), drawcount);
}

void hooked_MULTIDRAWELEMENTSINDIRECT(GLenum mode, GLenum type, const void *indirect, GLsizei drawcount, GLsizei stride) {
    void (*real_fn)(GLenum, GLenum, const void*, GLsizei, GLsizei) = (void (*)(GLenum, GLenum, const void*, GLsizei, GLsizei))g_oldgl[D_MULTIDRAWELEMENTSINDIRECT];
    if (real_fn) real_fn(mode, type, indirect, drawcount, stride);
    tlog("[GL] MULTIDRAW_IND submit=%d mode=%s type=%x drawcount=%d stride=%d", g_n_submit, gl_mode_name(mode), type, drawcount, stride);
}

void hooked_DRAWARRAYSINDIRECT(GLenum mode, const void *indirect) {
    void (*real_fn)(GLenum, const void*) = (void (*)(GLenum, const void*))g_oldgl[D_DRAWARRAYSINDIRECT];
    if (real_fn) real_fn(mode, indirect);
    tlog("[GL] DRAWARR_IND submit=%d mode=%s", g_n_submit, gl_mode_name(mode));
}

void hooked_DRAWELEMENTSINDIRECT(GLenum mode, GLenum type, const void *indirect) {
    void (*real_fn)(GLenum, GLenum, const void*) = (void (*)(GLenum, GLenum, const void*))g_oldgl[D_DRAWELEMENTSINDIRECT];
    if (real_fn) real_fn(mode, type, indirect);
    tlog("[GL] DRAWELEM_IND submit=%d mode=%s type=%x", g_n_submit, gl_mode_name(mode), type);
}

void hooked_TEXSUBIMAGE3D(GLenum target, GLint level, GLint xoffset, GLint yoffset, GLint zoffset, GLsizei width, GLsizei height, GLsizei depth, GLenum format, GLenum type, const void *pixels) {
    void (*real_fn)(GLenum, GLint, GLint, GLint, GLint, GLsizei, GLsizei, GLsizei, GLenum, GLenum, const void*) = (void (*)(GLenum, GLint, GLint, GLint, GLint, GLsizei, GLsizei, GLsizei, GLenum, GLenum, const void*))g_oldgl[D_TEXSUBIMAGE3D];
    if (real_fn) real_fn(target, level, xoffset, yoffset, zoffset, width, height, depth, format, type, pixels);
    tlog("[GL] TEXSUBIMAGE3D submit=%d target=%x lvl=%d (%d,%d,%d) %dx%dx%d fmt=%#x", g_n_submit, target, level, xoffset, yoffset, zoffset, width, height, depth, format);
}

void hooked_TEXIMAGE3D(GLenum target, GLint level, GLint internalformat, GLsizei width, GLsizei height, GLsizei depth, GLint border, GLenum format, GLenum type, const void *pixels) {
    void (*real_fn)(GLenum, GLint, GLint, GLsizei, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*) = (void (*)(GLenum, GLint, GLint, GLsizei, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*))g_oldgl[D_TEXIMAGE3D];
    if (real_fn) real_fn(target, level, internalformat, width, height, depth, border, format, type, pixels);
    tlog("[GL] TEXIMAGE3D submit=%d target=%x lvl=%d ifmt=%#x %dx%dx%d fmt=%#x", g_n_submit, target, level, internalformat, width, height, depth, format);
}

void hooked_GENTEXTURES(GLsizei n, GLuint *textures) {
    void (*real_fn)(GLsizei, GLuint*) = (void (*)(GLsizei, GLuint*))g_oldgl[D_GENTEXTURES];
    if (real_fn) real_fn(n, textures);
    if (g_gentex_seen++ < 40) {
        char ids[512];
        ids[0]=0;
        for (GLsizei i=0;i<n && i<8;i++) {
            char t[16]; snprintf(t,16,"%u ", textures[i]);
            strcat(ids,t);
        }
        tlog("[GL] GENTEXTURES submit=%d n=%d ids=(%s)", g_n_submit, n, ids);
    }
}



