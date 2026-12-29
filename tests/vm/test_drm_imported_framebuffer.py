"""Exercise PRIME framebuffer registration and plane checks using the driver callbacks."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
else:
    from cc_helper import cc_cmd, run_probe


DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define NV_RS_KMS_MAX_HEADS 4U
#define __force
#define GFP_KERNEL 0
#define U64_MAX UINT64_MAX
#define ALIGN(x, a) (((x) + ((a) - 1ULL)) & ~((a) - 1ULL))
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(addr) ALIGN((addr), PAGE_SIZE)
#define NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO 1
#define DRM_MODE_FB_MODIFIERS 2
#define ALIGN(x, a) (((x) + ((a) - 1ULL)) & ~((a) - 1ULL))
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(addr) ALIGN((addr), PAGE_SIZE)
#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))
#define DRM_FORMAT_MOD_LINEAR 0ULL
#define DRM_FORMAT_MOD_INVALID UINT64_MAX
#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))
#define ERR_PTR(error) ((void *)(intptr_t)(error))
#define check_mul_overflow __builtin_mul_overflow
#define check_add_overflow __builtin_add_overflow
#define kzalloc(size, flags) calloc(1, size)
#define kfree free
#define DRM_PLANE_TYPE_PRIMARY 1
#define DRM_PLANE_TYPE_CURSOR 2
#define DRM_PLANE_NO_SCALING (1 << 16)
#define NV_RS_GEM_NVKMS 0
#define NV_RS_GEM_DMABUF 1
#define NV_RS_GEM_USERMEMORY 2
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) (*(const volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile typeof(x) *)&(x) = (v))
struct mutex { int unused; };
#define mutex_init(m) ((void)(m))
#define mutex_destroy(m) ((void)(m))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
#define INIT_LIST_HEAD(h) ((void)((h)->next = (h), (h)->prev = (h)))
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    struct list_head *prev = h->prev;
    n->next = h;
    n->prev = prev;
    prev->next = n;
    h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next;
    e->next->prev = e->prev;
}
static inline void list_del_init(struct list_head *e) {
    list_del(e);
    INIT_LIST_HEAD(e);
}
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, typeof(*pos), member), \
         n = container_of(pos->member.next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, typeof(*n), member))
#ifndef kfree
#define kmalloc(sz, flags) ((void)(flags), malloc(sz))
#define kfree(p) free(p)
#endif
struct nv_rs_kms_bar1_revoker {
    struct list_head link;
    void (*revoke)(struct nv_rs_kms_bar1_revoker *rev);
};
struct drm_format_info { unsigned int num_planes, hsub, vsub; };
struct drm_mode_fb_cmd2 { u32 width, height, flags, handles[4], pitches[4], offsets[4]; u64 modifier[4]; };
struct dma_buf { size_t size; };
struct dma_buf_attachment { struct dma_buf *dmabuf; };
struct drm_gem_object { u64 size; int refs; struct dma_buf_attachment *import_attach; };
struct drm_device;
struct drm_framebuffer { struct drm_device *dev; u32 width, height, pitches[4]; struct drm_gem_object *obj[4]; };
struct scatterlist { u64 len; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
struct nv_rs_kms_device {
    int fail_alloc;
    int no_vidmem;
    int no_ctxdma;
    int fail_ioremap;
    int active_allocs;
    int total_allocs;
    int total_frees;
};
struct nv_rs_kms_memory {
    u64 size;
    u64 bar1_phys;
    u32 rm_ctxdma_handle;
    void *kmap_addr;
    unsigned char is_vidmem;
    unsigned char no_scanout;
    int prepared;
    struct mutex bar1_lock;
    bool bar1_revoked;
    struct mutex bar1_revoke_lock;
    struct list_head bar1_revokers;
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    int kind;
    struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
};
struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    struct { uint8_t display_present; u32 window_channel_class; } caps;
    struct mutex gem_lock;
    struct list_head staging_fbs;
    u64 modifiers[8];
};
struct drm_device { struct nv_rs_drm_device nv; };
struct drm_file { struct nv_rs_gem_object *objects[2]; };
struct drm_plane { int type; struct drm_device *dev; };
struct drm_crtc_state { int unused; };
struct drm_plane_state { void *crtc; struct drm_framebuffer *fb; unsigned int crtc_w, crtc_h; u32 src_x, src_y, src_w, src_h; };
typedef struct { struct drm_plane_state plane; struct drm_crtc_state crtc; } nv_rs_drm_atomic_state_t;
static int mock_prepare_scanout_rc = 0;
static int mock_prepare_scanout_calls = 0;
static int mock_prepare_scanout(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
    (void)dev;
    mock_prepare_scanout_calls++;
    if (mock_prepare_scanout_rc)
        return mock_prepare_scanout_rc;
    mem->prepared = 1;
    return 0;
}
#define to_nv_drm_dev(dev) (&(dev)->nv)
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx) {
    *idx = 0;
    return nv_dev->kms_dev;
}
static void nv_rs_kms_exit(int idx) { (void)idx; }
#define to_nv_gem(obj) ((struct nv_rs_gem_object *)(obj))
#define to_nv_fb(fb) ((struct nv_rs_drm_fb *)(fb))
#define sg_dma_len(sg) ((sg)->len)
#define for_each_sg(sgl, sg, nents, i) for ((i) = 0, (sg) = (sgl); (i) < (nents); (i)++, (sg)++)
#define drm_format_info_min_pitch(format, plane, width) (4U * (width))
#define drm_helper_mode_fill_fb_struct(dev, fb, fmt, cmd) do { \
    (fb)->width = (cmd)->width; (fb)->height = (cmd)->height; \
    (fb)->pitches[0] = (cmd)->pitches[0]; \
} while (0)
#define drm_framebuffer_init(dev_, fb_, funcs_) (((fb_)->dev = (dev_)), 0)
#define drm_framebuffer_cleanup(fb_) ((void)(fb_))
static int mock_iomap_token = 1;
static void *ioremap_wc(u64 phys, u64 size) {
    (void)size;
    return phys == 0xdeadULL ? NULL : &mock_iomap_token;
}
static struct nv_rs_kms_memory *mock_alloc_memory(struct nv_rs_kms_device *dev, u64 size,
                                                  unsigned char bl, unsigned char comp, u32 flags) {
    (void)bl; (void)comp; (void)flags;
    if (!dev || dev->fail_alloc)
        return NULL;
    struct nv_rs_kms_memory *mem = calloc(1, sizeof(*mem));
    assert(mem != NULL);
    mem->size = size;
    mem->is_vidmem = dev->no_vidmem ? 0 : 1;
    mem->no_scanout = 0;
    mem->bar1_phys = dev->fail_ioremap ? 0xdeadULL : 0x100000ULL;
    mem->rm_ctxdma_handle = dev->no_ctxdma ? 0 : 0xcafeU;
    INIT_LIST_HEAD(&mem->bar1_revokers);
    dev->active_allocs++;
    dev->total_allocs++;
    return mem;
}
static void mock_free_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
    assert(dev != NULL);
    assert(mem != NULL);
    assert(dev->active_allocs > 0);
    dev->active_allocs--;
    dev->total_frees++;
    free(mem);
}
static const struct {
    struct nv_rs_kms_memory *(*alloc_memory)(struct nv_rs_kms_device *, u64, unsigned char, unsigned char, u32);
    void (*free_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
    int (*prepare_scanout)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
} nv_kms = {
    .alloc_memory = mock_alloc_memory,
    .free_memory = mock_free_memory,
    .prepare_scanout = mock_prepare_scanout,
};
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *file, u32 id) {
    if (!id || id > ARRAY_SIZE(file->objects) || !file->objects[id - 1]) return NULL;
    struct drm_gem_object *obj = &file->objects[id - 1]->base;
    obj->refs++;
    return obj;
}
static void drm_gem_object_put(struct drm_gem_object *obj) { assert(obj->refs > 0); obj->refs--; }
#define drm_atomic_get_new_plane_state(s, p) (&(s)->plane)
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc)
#define drm_atomic_helper_check_plane_state(...) 0
'''
CASES = r'''
static void check_ex(u32 win_cls, struct nv_rs_kms_device *kms_dev, u32 height,
                     unsigned int planes, unsigned int segments,
                     u64 first_len, u64 second_len, u64 size,
                     bool imported, u64 modifier, u32 pitch,
                     int register_error, int scanout_error, bool expect_staging) {
    struct drm_device dev = {
        .nv = {
            .kms_dev = kms_dev,
            .caps = { .display_present = 1, .window_channel_class = win_cls },
            .modifiers = {0, 0x0300000000000010ULL, DRM_FORMAT_MOD_INVALID},
        },
    };
    INIT_LIST_HEAD(&dev.nv.staging_fbs);
    struct drm_format_info format = { .num_planes = planes, .hsub = 1, .vsub = 1 };
    struct scatterlist sgs[2] = {{.len = first_len}, {.len = second_len}};
    struct sg_table sgt = {.nents = segments, .sgl = sgs};
    struct dma_buf dmabuf = {.size = size};
    struct dma_buf_attachment attach = {.dmabuf = &dmabuf};
    struct nv_rs_gem_object native = {.base.size = 8192};
    struct nv_rs_gem_object buf = {
        .base = {.size = size, .import_attach = imported ? &attach : NULL},
        .kind = imported ? NV_RS_GEM_DMABUF : NV_RS_GEM_NVKMS,
        .import_sgt = &sgt,
    };
    struct drm_file file = { .objects = {&native, &buf} };
    struct drm_mode_fb_cmd2 cmd = {
        .width = 64, .height = height, .flags = DRM_MODE_FB_MODIFIERS,
        .handles = {planes == 1 ? 2 : 1, 2}, .pitches = {pitch, pitch},
        .modifier = {modifier, modifier},
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    if (register_error) {
        assert(fb == ERR_PTR(register_error));
    } else {
        assert((intptr_t)fb > 0);
        assert((to_nv_fb(fb)->prime_staging[0].mem != NULL) == expect_staging);
        nv_rs_drm_atomic_state_t state = { .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = cmd.width, .crtc_h = cmd.height} };
        struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev};
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
        plane.type = DRM_PLANE_TYPE_CURSOR;
        assert(nv_rs_plane_atomic_check(&plane, &state) ==
               (height == 64 && expect_staging && pitch == 256 ? 0 : -EINVAL));
        state.plane.fb = NULL;
        assert(nv_rs_plane_atomic_check(&plane, &state) == 0);
        nv_rs_fb_destroy(fb);
    }
    if (kms_dev)
        assert(kms_dev->active_allocs == 0);
    assert(!native.base.refs && !buf.base.refs);
}
static void check(unsigned int planes, unsigned int segments, u64 first_len, u64 size,
                  bool imported, int register_error, int scanout_error) {
    check_ex(0xc97eU, NULL, 32, planes, segments, first_len, segments > 1 ? size : 0,
             size, imported, DRM_FORMAT_MOD_LINEAR, 256,
             register_error, scanout_error, false);
}
static void check_window(int kind, unsigned int segments, uint8_t display_present, u32 window_class,
                         int primary_error, int cursor_error) {
    struct drm_device dev = { .nv = { .modifiers = {0, DRM_FORMAT_MOD_INVALID},
                                      .caps = {display_present, window_class} } };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct scatterlist sg[2] = {{.len = 8192}, {.len = 8192}};
    struct sg_table sgt = {.nents = segments, .sgl = sg};
    struct nv_rs_gem_object buf = {.base.size = 8192, .kind = kind,
                                   .import_sgt = kind == NV_RS_GEM_DMABUF ? &sgt : NULL};
    struct drm_file file = { .objects = {&buf} };
    struct drm_mode_fb_cmd2 cmd = {.width = 32, .height = 32, .handles = {1}, .pitches = {256}};
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev};

    assert((intptr_t)fb > 0);
    nv_rs_drm_atomic_state_t state = { .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 32, .crtc_h = 32} };
    assert(nv_rs_plane_atomic_check(&plane, &state) == primary_error);
    plane.type = DRM_PLANE_TYPE_CURSOR;
    assert(nv_rs_plane_atomic_check(&plane, &state) == cursor_error);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(!buf.base.refs);
}
static void check_unscannable_bl_dmabuf(u32 width, u32 height, u32 pitch) {
    struct drm_device dev = {
        .nv = {
            .modifiers = { 0, 0x0300000000606014ULL, DRM_FORMAT_MOD_INVALID },
            .caps = { 1, 0xc97eU },
        },
    };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct scatterlist sgl[2] = { { .len = 4096ULL }, { .len = 16384ULL } };
    struct sg_table sgt = { .nents = 2U, .sgl = sgl };
    struct nv_rs_gem_object buf = {
        .base.size = 16384ULL,
        .kind = NV_RS_GEM_DMABUF,
        .import_sgt = &sgt,
    };
    struct drm_file file = { .objects = { &buf } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = width,
        .height = height,
        .flags = DRM_MODE_FB_MODIFIERS,
        .handles = { 1U },
        .pitches = { pitch },
        .modifier = { 0x0300000000606014ULL },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    struct drm_plane plane = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    nv_rs_drm_atomic_state_t state = {
        .plane = {
            .crtc = &state.crtc, .fb = fb,
            .src_w = width << 16, .src_h = height << 16,
            .crtc_w = width, .crtc_h = height,
        },
    };

    assert((intptr_t)fb > 0);
    assert(to_nv_fb(fb)->has_unscannable_import);
    assert(nv_rs_plane_atomic_check(&plane, &state) == -EINVAL);
    plane.type = DRM_PLANE_TYPE_CURSOR;
    assert(nv_rs_plane_atomic_check(&plane, &state) == -EINVAL);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(!buf.base.refs);
}
static int cursor_check(u32 w, u32 h, u64 size, u32 cursor_w, u32 cursor_h, bool window) {
    struct drm_device dev = { .nv.caps = {window, 0xc67e} };
    struct nv_rs_gem_object buf = { .base.size = size, .kind = NV_RS_GEM_NVKMS };
    struct nv_rs_drm_fb fb = { .base = {.width = w, .height = h}, .nv_gem = &buf };
    struct drm_plane plane = { .type = DRM_PLANE_TYPE_CURSOR, .dev = &dev };
    nv_rs_drm_atomic_state_t state = {
        .plane = { .crtc = &state.crtc, .fb = &fb.base, .crtc_w = cursor_w, .crtc_h = cursor_h,
                   .src_w = cursor_w << 16, .src_h = cursor_h << 16 }
    };
    return nv_rs_plane_atomic_check(&plane, &state);
}
int main(void) {
    struct nv_rs_kms_device kms = {0};
    for (u32 w = 32; w <= 256; w *= 2) {
        u64 size = w == 32 ? 8192 : w * w * 4;
        assert(!cursor_check(w, w, size, w, w, true));
        assert(cursor_check(w, w, size - 1, w, w, true) == -EINVAL);
    }
    assert(cursor_check(48, 48, 16384, 48, 48, true) == -EINVAL);
    assert(cursor_check(64, 32, 16384, 64, 32, true) == -EINVAL);
    assert(cursor_check(128, 128, 65536, 64, 64, true) == -EINVAL);
    assert(!cursor_check(48, 48, 16384, 48, 48, false));
    /* A window before C97E reads through a context DMA, which an import does not have. */
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0x917c, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0x927c, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc37e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc57e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc67e, -EINVAL, -EINVAL);
    /* From C97E on the primary plane takes one DMA address; the cursor never does. */
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc97e, 0, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xca7e, 0, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 2, 1, 0xc97e, -EINVAL, -EINVAL);
    /* Explicit BL modifier on unscannable multi-segment dma-buf still registers
     * cleanly even with non-64B-aligned or <64B pitch, and is rejected on atomic check. */
    check_unscannable_bl_dmabuf(64U, 32U, 260U);
    check_unscannable_bl_dmabuf(8U, 8U, 32U);
    check_window(NV_RS_GEM_USERMEMORY, 0, 1, 0xc67e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_USERMEMORY, 0, 1, 0xc97e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_NVKMS, 0, 1, 0xc67e, 0, 0);
    check_window(NV_RS_GEM_NVKMS, 0, 1, 0xc97e, 0, 0);
    /* Without a window nothing is programmed. */
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0, 0, 0);
    check_window(NV_RS_GEM_USERMEMORY, 0, 1, 0, 0, 0);
    check_window(NV_RS_GEM_DMABUF, 1, 0, 0xc67e, 0, 0);
    check(1, 2, 4096, 8192, true, 0, -EINVAL);
    check(2, 2, 4096, 8192, true, 0, -EINVAL);
    check(1, 1, 4096, 8192, true, -EINVAL, 0);
    check(1, 0, 0, 8192, true, -EINVAL, 0);
    check(1, 1, 8192, 8192, true, 0, 0);
    check(1, 0, 0, 8192, false, 0, 0);
    check(2, 1, 4096, 4096, true, -EINVAL, 0);
    {
        struct nv_rs_kms_device kms_dev = { 0 };
        struct drm_device dev = { .nv = { .kms_dev = &kms_dev, .modifiers = {0, DRM_FORMAT_MOD_INVALID} } };
        struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
        struct nv_rs_kms_memory kmem = { .prepared = 0 };
        struct nv_rs_gem_object nvkms = { .base.size = 8192, .kind = NV_RS_GEM_NVKMS, .kms_mem = &kmem };
        struct drm_file file = { .objects = {&nvkms, NULL} };
        struct drm_mode_fb_cmd2 cmd = {.width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
                                       .handles = {1}, .pitches = {256}};
        struct drm_framebuffer *fb;

        mock_prepare_scanout_calls = 0;
        mock_prepare_scanout_rc = -ENOMEM;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert(fb == ERR_PTR(-ENOMEM));
        assert(mock_prepare_scanout_calls == 1 && kmem.prepared == 0 && nvkms.base.refs == 0);

        mock_prepare_scanout_rc = 0;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert((intptr_t)fb > 0);
        assert(mock_prepare_scanout_calls == 2 && kmem.prepared == 1 && nvkms.base.refs == 1);
        drm_gem_object_put(fb->obj[0]);
        free(fb);
        assert(nvkms.base.refs == 0);
    }

    /* A 64x64 ARGB cursor requires 256-byte staging rows, even when the
     * source pitch already satisfies the primary window's alignment. */
    struct nv_rs_drm_fb padded = { .base.width = 64, .base.height = 64,
                                   .prime_staging_row_bytes = 256, .prime_staging_pitch = 320 };
    struct nv_rs_kms_memory staging = {0};
    padded.prime_staging[0].mem = &staging;
    assert(!nv_rs_cursor_staging_pitch_ok(&padded));
    padded.prime_staging_pitch = 256;
    assert(nv_rs_cursor_staging_pitch_ok(&padded));

    /* Multi-SG total DMA size check: 4096 + 2048 < 8192 must fail registration. */
    check_ex(0xc97eU, &kms, 32, 1, 2, 4096, 2048, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, -EINVAL, 0, false);

    /* Ada (0xc77e) without staging rejects nents=1 sysmem DMA-BUF scanout; with staging accepts both nents=1 and nents=2. */
    check_ex(0xc77eU, NULL, 32, 1, 1, 8192, 0, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    check_ex(0xc77eU, &kms, 32, 1, 1, 8192, 0, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);
    check_ex(0xc77eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);

    /* Hardware cursors require a square image with tightly packed staging rows. */
    check_ex(0xc77eU, &kms, 64, 1, 1, 16384, 0, 16384, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);
    check_ex(0xc77eU, &kms, 64, 1, 1, 20480, 0, 20480, true, DRM_FORMAT_MOD_LINEAR, 320, 0, 0, true);

    /* Blackwell (0xc97e) keeps nents=1 zero-copy and stages nents=2 linear (including non-64B source pitch). */
    check_ex(0xc97eU, &kms, 32, 1, 1, 8192, 0, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, false);
    check_ex(0xc97eU, &kms, 32, 1, 2, 4096, 4220, 8316, true, DRM_FORMAT_MOD_LINEAR, 260, 0, 0, true);

    /* Non-linear modifier or multi-plane cannot use linear staging. */
    check_ex(0xc77eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, 0x0300000000000010ULL, 256, 0, -EINVAL, false);
    check_ex(0xc77eU, &kms, 32, 2, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);

    /* Staging failure paths fall back cleanly without leaking kms_mem. */
    kms.fail_alloc = 1;
    check_ex(0xc77eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    kms.fail_alloc = 0;

    kms.no_vidmem = 1;
    check_ex(0xc77eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    kms.no_vidmem = 0;

    kms.no_ctxdma = 1;
    check_ex(0xc77eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    /* Blackwell (0xc97e) does not need rm_ctxdma_handle for staging vidmem. */
    check_ex(0xc97eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);
    kms.no_ctxdma = 0;

    kms.fail_ioremap = 1;
    check_ex(0xc77eU, &kms, 32, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    kms.fail_ioremap = 0;

    assert(kms.total_allocs == kms.total_frees && kms.total_allocs > 0);
}
'''


STAGING_MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define NV_RS_KMS_MAX_HEADS 4U
#define __force
#define NV_RS_HAVE_LINUX_IOSYS_MAP_H 1
#define NV_RS_HAVE_DMA_BUF_VMAP_UNLOCKED 1
#define ALIGN(x, a) (((x) + ((a) - 1ULL)) & ~((a) - 1ULL))
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(addr) ALIGN((addr), PAGE_SIZE)
#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))
#define DRM_FORMAT_MOD_LINEAR 0ULL
#define DRM_FORMAT_MOD_INVALID UINT64_MAX
#define DMA_TO_DEVICE 1
#define DMA_FROM_DEVICE 2
#define ERESTARTSYS 512
#define NV_RS_GEM_NVKMS 0
#define NV_RS_GEM_DMABUF 1
#define DRM_PLANE_TYPE_PRIMARY 1
#define DRM_PLANE_TYPE_CURSOR 2
#define drm_atomic_helper_check_plane_state(...) 0
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define check_mul_overflow __builtin_mul_overflow
#define check_add_overflow __builtin_add_overflow
#define min_t(type, x, y) ((type)(x) < (type)(y) ? (type)(x) : (type)(y))
#define READ_ONCE(x) (*(const volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile typeof(x) *)&(x) = (v))
#define wmb() __sync_synchronize()
#define pr_warn_ratelimited(...) ((void)0)
#define usleep_range(a, b) ((void)(a), (void)(b))
#define memcpy_toio(dst, src, len) memcpy((dst), (src), (len))
#define memcpy_fromio(dst, src, len) memcpy((dst), (src), (len))
#define dma_sync_sgtable_for_device(...) ((void)0)

struct mutex { bool held; };
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
#define lockdep_assert_held(m) assert((m)->held)
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
#define INIT_LIST_HEAD(h) ((void)((h)->next = (h), (h)->prev = (h)))
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    struct list_head *prev = h->prev;
    n->next = h;
    n->prev = prev;
    prev->next = n;
    h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next;
    e->next->prev = e->prev;
}
static inline void list_del_init(struct list_head *e) {
    list_del(e);
    INIT_LIST_HEAD(e);
}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    if (list->next != list) {
        struct list_head *first = list->next;
        struct list_head *last = list->prev;
        struct list_head *at = head->next;
        first->prev = head;
        head->next = first;
        last->next = at;
        at->prev = last;
        INIT_LIST_HEAD(list);
    }
}
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, typeof(*pos), member), \
         n = container_of(pos->member.next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, typeof(*n), member))
#ifndef kfree
#define kmalloc(sz, flags) ((void)(flags), malloc(sz))
#define kfree(p) free(p)
#endif
struct nv_rs_kms_bar1_revoker {
    struct list_head link;
    void (*revoke)(struct nv_rs_kms_bar1_revoker *rev);
};

struct iosys_map {
    union {
        void *vaddr_iomem;
        void *vaddr;
    };
    bool is_iomem;
};
#define IOSYS_MAP_INIT_VADDR(v) ((struct iosys_map){ .vaddr = (v), .is_iomem = false })

struct dma_fence {
    int error;
};
static void dma_fence_set_error(struct dma_fence *f, int err) { f->error = err; }

struct drm_pending_event {
    struct dma_fence *fence;
};
struct drm_pending_vblank_event {
    struct drm_pending_event base;
    int canceled;
    int armed;
    int sent;
};

struct dma_buf {
    size_t size;
    void *backing;
    int fail_vmap;
    int null_vmap;
    int vmap_calls;
    int vunmap_calls;
    int begin_cpu_calls;
    int end_cpu_calls;
    int begin_cpu_fail_count;
    int begin_cpu_err;
};
struct dma_buf_attachment { struct dma_buf *dmabuf; };
struct scatterlist { u64 dma_addr; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
#define sg_dma_address(sg) ((sg)->dma_addr)

struct drm_gem_object {
    u64 size;
    struct dma_buf_attachment *import_attach;
};
struct nv_rs_kms_memory {
    u64 size;
    u64 bar1_phys;
    u32 rm_ctxdma_handle;
    void *kmap_addr;
    unsigned char is_vidmem;
    unsigned char no_scanout;
    unsigned char dyn_alloc;
    struct mutex bar1_lock;
    bool bar1_revoked;
    struct mutex bar1_revoke_lock;
    struct list_head bar1_revokers;
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    int kind;
    struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
    struct sg_table *fbdev_sgt;
};
struct drm_format_info { u32 format; };
struct drm_mode_fb_cmd2 { u32 width, height, pitches[4], offsets[4]; };
struct drm_device;
struct drm_framebuffer {
    struct drm_device *dev;
    struct { u32 id; } base;
    u32 width, height;
    u32 pitches[4], offsets[4];
    u64 modifier;
    const struct drm_format_info *format;
    int refs;
};
static void drm_framebuffer_get(struct drm_framebuffer *fb) { fb->refs++; }
static int kms_depth;
static void drm_framebuffer_put(struct drm_framebuffer *fb) {
    assert(!kms_depth && fb->refs > 0);
    fb->refs--;
}

struct drm_plane_state {
    struct drm_crtc *crtc;
    struct drm_framebuffer *fb;
    struct dma_fence *fence;
    u32 src_x, src_y, src_w, src_h;
    int crtc_x, crtc_y;
    unsigned int crtc_w, crtc_h;
    bool visible;
};
struct drm_plane {
    int type;
    struct drm_device *dev;
    struct drm_plane_state *state;
};
struct drm_display_mode {
    u32 clock, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct drm_crtc_state {
    bool active;
    bool async_flip;
    bool needs_modeset;
    struct drm_display_mode adjusted_mode;
    struct drm_pending_vblank_event *event;
};
struct drm_crtc {
    struct drm_device *dev;
    struct drm_crtc_state *state;
    struct drm_plane *primary;
    struct drm_plane *cursor;
};
struct drm_connector_state { struct drm_crtc *crtc; };
struct drm_connector { struct drm_connector_state *state; };
struct nv_rs_kms_connector_info { u32 dpy_id, type, sor_index; };
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct nv_rs_kms_connector_info info;
};
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_kms_head_commit {
    u32 head, enable, tearing, dpy_id, connector_type, sor_index;
    struct nv_rs_kms_mode_timings mode;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u32 src_x, src_y, src_w, src_h;
    u64 fb_modifier, primary_dma_addr;
    struct nv_rs_kms_memory *primary_mem;
    struct nv_rs_kms_memory *cursor_mem;
    int cursor_x, cursor_y;
    unsigned int cursor_w, cursor_h;
};
struct nv_rs_kms_device {
    int commit_calls;
    int commit_rc;
    int alloc_calls;
    bool fail_alloc, idle;
    int idle_checks;
    struct nv_rs_kms_head_commit last_commit;
};
struct pci_dev { int dev; };
struct work_struct { int queued; };
struct delayed_work { struct work_struct work; };
#define to_delayed_work(w) container_of(w, struct delayed_work, work)
#define msecs_to_jiffies(ms) (ms)
#define queue_delayed_work(wq, d, delay) mock_queue_work(d, delay)
static bool mock_queue_work(struct delayed_work *d, int delay) {
    assert(kms_depth && delay > 0);
    if (d->work.queued)
        return false;
    d->work.queued = delay;
    return true;
}
#define cancel_delayed_work_sync(d) ((d)->work.queued = 0)
#define wait_for_completion(done) assert(*(done))
#define list_empty(h) ((h)->next == (h))


struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    struct { u32 window_channel_class; bool display_present; } caps;
    struct pci_dev *pdev;
    u32 num_connectors, num_heads;
    struct nv_rs_drm_crtc *crtcs;
    bool kms_detached, mode_config_inited;
    bool removing;
    struct nv_rs_drm_connector connectors[1];
};
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx) {
    *idx = kms_depth++;
    return nv_dev->kms_dev;
}
static void nv_rs_kms_exit(int idx) { kms_depth--; assert(kms_depth == idx); }
#define nv_rs_trace_kms_flip(...) ((void)0)
struct drm_device {
    struct nv_rs_drm_device nv;
    int event_lock;
    int vblank_on_calls;
    int vblank_off_calls;
    int vblank_avail;
    int unplugged;
};
typedef struct {
    struct drm_crtc_state *crtc_state;
    struct drm_plane_state *new_primary;
    struct drm_plane_state *new_cursor;
} nv_rs_drm_atomic_state_t;

#define to_nv_drm_dev(dev) (&(dev)->nv)
#define to_nv_crtc(crtc) container_of(crtc, struct nv_rs_drm_crtc, base)
#define to_nv_fb(fb) container_of(fb, struct nv_rs_drm_fb, base)

static void nv_rs_fill_commit_audio_eld(const struct nv_rs_drm_connector *c,
                                        struct nv_rs_kms_head_commit *m) {
    (void)c; (void)m;
}
static struct drm_crtc_state *drm_atomic_get_new_crtc_state(nv_rs_drm_atomic_state_t *s,
                                                            struct drm_crtc *c) {
    (void)c;
    return s->crtc_state;
}
static struct drm_plane_state *drm_atomic_get_new_plane_state(nv_rs_drm_atomic_state_t *s,
                                                              struct drm_plane *p) {
    if (s->new_primary && p && p->state == s->new_primary)
        return s->new_primary;
    if (s->new_cursor && p && p->state == s->new_cursor)
        return s->new_cursor;
    return NULL;
}
static struct drm_connector_state *drm_atomic_get_old_connector_state(
    nv_rs_drm_atomic_state_t *s, struct drm_connector *c) {
    (void)s;
    return c->state;
}
static struct drm_connector_state *drm_atomic_get_new_connector_state(
    nv_rs_drm_atomic_state_t *s, struct drm_connector *c) {
    (void)s;
    return c->state;
}
static bool drm_atomic_crtc_needs_modeset(const struct drm_crtc_state *cs) {
    return cs->needs_modeset;
}
static int drm_gem_plane_helper_prepare_fb(struct drm_plane *p, struct drm_plane_state *st) {
    (void)p; (void)st;
    return 0;
}
static int dma_buf_vmap_unlocked(struct dma_buf *db, struct iosys_map *map) {
    db->vmap_calls++;
    if (db->fail_vmap)
        return db->fail_vmap;
    map->is_iomem = false;
    map->vaddr = db->null_vmap ? NULL : db->backing;
    return 0;
}
static void dma_buf_vunmap_unlocked(struct dma_buf *db, struct iosys_map *map) {
    db->vunmap_calls++;
    map->vaddr = NULL;
}
static int dma_buf_begin_cpu_access(struct dma_buf *db, int dir) {
    (void)dir;
    db->begin_cpu_calls++;
    if (db->begin_cpu_fail_count > 0) {
        db->begin_cpu_fail_count--;
        return db->begin_cpu_err;
    }
    return 0;
}
static int dma_buf_end_cpu_access(struct dma_buf *db, int dir) {
    (void)dir;
    db->end_cpu_calls++;
    return 0;
}
static void drm_crtc_vblank_on(struct drm_crtc *crtc) {
    crtc->dev->vblank_on_calls++;
    crtc->dev->vblank_avail = 1;
}
static void drm_crtc_vblank_off(struct drm_crtc *crtc) {
    crtc->dev->vblank_off_calls++;
    crtc->dev->vblank_avail = 0;
}
static int drm_crtc_vblank_get(struct drm_crtc *crtc) {
    return crtc->dev->vblank_avail ? 0 : -EINVAL;
}
static void drm_crtc_arm_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e) {
    (void)crtc;
    e->armed++;
}
static void drm_crtc_send_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e) {
    (void)crtc;
    e->sent++;
}
static void *ioremap_wc(u64 phys, u64 size) {
    (void)size;
    return (void *)(uintptr_t)phys;
}
static struct nv_rs_kms_memory *mock_alloc_memory(struct nv_rs_kms_device *dev, u64 size,
                                                  unsigned char bl, unsigned char comp, u32 flags) {
    (void)bl; (void)comp; (void)flags;
    if (!dev || dev->fail_alloc)
        return NULL;
    struct nv_rs_kms_memory *mem = calloc(1, sizeof(*mem));
    void *buf = calloc(1, (size_t)size);
    assert(mem != NULL && buf != NULL);
    mem->size = size;
    mem->bar1_phys = (u64)(uintptr_t)buf;
    mem->rm_ctxdma_handle = 0xcafeU;
    mem->kmap_addr = buf;
    mem->is_vidmem = 1;
    mem->dyn_alloc = 1;
    INIT_LIST_HEAD(&mem->bar1_revokers);
    dev->alloc_calls++;
    return mem;
}
static int mock_free_memory_calls = 0;
static void mock_free_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
    (void)dev;
    mock_free_memory_calls++;
    if (mem->dyn_alloc) {
        free(mem->kmap_addr);
        free(mem);
    } else {
        mem->size = 0;
    }
}
static struct list_head *watched_batch;
static struct mutex *watched_lock;
static bool mock_wait_win_idle(struct nv_rs_kms_device *dev, u32 head) {
    assert(kms_depth && head < NV_RS_KMS_MAX_HEADS);
    if (watched_batch) {
        lockdep_assert_held(watched_lock);
        assert(!list_empty(watched_batch));
    }
    dev->idle_checks++;
    return dev->idle;
}
static int mock_commit_head(struct nv_rs_kms_device *dev, const struct nv_rs_kms_head_commit *c) {
    dev->commit_calls++;
    dev->last_commit = *c;
    return dev->commit_rc;
}
static const struct {
    struct nv_rs_kms_memory *(*alloc_memory)(struct nv_rs_kms_device *, u64, unsigned char, unsigned char, u32);
    bool (*wait_win_idle)(struct nv_rs_kms_device *, u32);
    int (*commit_head)(struct nv_rs_kms_device *, const struct nv_rs_kms_head_commit *);
    void (*free_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
} nv_kms = {
    .alloc_memory = mock_alloc_memory,
    .commit_head = mock_commit_head,
    .wait_win_idle = mock_wait_win_idle,
    .free_memory = mock_free_memory,
};
'''

STAGING_CASES = r'''
struct test_fb_bundle {
    u8 src_pixels[256 * 4];
    u8 dst_pixels[256 * 4];
    struct dma_buf dmabuf;
    struct dma_buf_attachment attach;
    struct nv_rs_kms_memory staging_mem;
    struct nv_rs_gem_object gem;
    struct drm_format_info fmt;
    struct nv_rs_drm_fb fb;
};

static void init_bundle(struct test_fb_bundle *b, struct drm_device *dev, u8 fill, u32 id) {
    memset(b, 0, sizeof(*b));
    memset(b->src_pixels, fill, sizeof(b->src_pixels));
    b->dmabuf.size = sizeof(b->src_pixels);
    b->dmabuf.backing = b->src_pixels;
    b->attach.dmabuf = &b->dmabuf;
    b->staging_mem.size = sizeof(b->dst_pixels);
    b->staging_mem.kmap_addr = b->dst_pixels;
    b->gem.base.size = sizeof(b->src_pixels);
    b->gem.base.import_attach = &b->attach;
    b->gem.kind = NV_RS_GEM_DMABUF;
    b->fmt.format = 0x34325258U;
    b->fb.base.dev = dev;
    b->fb.base.base.id = id;
    b->fb.base.width = 64;
    b->fb.base.height = 4;
    b->fb.base.pitches[0] = 256;
    b->fb.base.format = &b->fmt;
    b->fb.base.refs = 1;
    b->fb.nv_gem = &b->gem;
    b->fb.prime_staging[0].fb = &b->fb;
    b->fb.prime_staging[0].mem = &b->staging_mem;
    INIT_LIST_HEAD(&b->fb.prime_staging[0].revoker.link);
    INIT_LIST_HEAD(&b->fb.prime_staging[1].revoker.link);
    b->fb.prime_staging_pitch = 256;
    b->fb.prime_staging_row_bytes = 256;
}

static void check_small_cursor(struct drm_device *dev) {
    struct test_fb_bundle b;
    struct drm_mode_fb_cmd2 cmd = { .width = 32, .height = 32, .pitches = {128} };
    struct drm_crtc_state cs = { .active = true };
    struct drm_crtc crtc = { .dev = dev, .state = &cs };
    struct nv_rs_plane_state ps = { .base = {
        .fb = &b.fb.base, .crtc = &crtc, .visible = true,
        .crtc_w = 32, .crtc_h = 32, .src_w = 32 << 16, .src_h = 32 << 16,
    } };
    struct drm_plane plane = { .dev = dev, .type = DRM_PLANE_TYPE_CURSOR, .state = &ps.base };
    nv_rs_drm_atomic_state_t state = { .crtc_state = &cs, .new_cursor = &ps.base };
    struct nv_rs_prime_sync_ctx copy;
    u8 pixels[4096] = {0};

    init_bundle(&b, dev, 0, 108);
    b.fb.prime_staging[0].mem = NULL;
    b.fb.base.width = b.fb.base.height = 32;
    b.fb.base.pitches[0] = 128;
    b.dmabuf.backing = pixels;
    b.dmabuf.size = b.gem.base.size = sizeof(pixels);
    for (int y = 0; y < 32; y++)
        memset(pixels + y * 128, y + 1, 128);
    assert(nv_rs_fb_setup_prime_staging(&dev->nv, dev->nv.kms_dev, &b.fb, &cmd, 128, 4096));
    assert(b.fb.prime_staging_pitch == 256 && b.fb.prime_staging_row_bytes == 128);
    struct nv_rs_kms_memory *mem = b.fb.prime_staging[0].mem;
    assert(mem->size == 8192 && nv_rs_has_window(&dev->nv));
    assert(!nv_rs_plane_atomic_check(&plane, &state));

    /* The copy must reject either a short source or a short destination. */
    b.dmabuf.size--;
    assert(nv_rs_plane_prepare_fb(&plane, &ps.base) == -EINVAL && !ps.reserved_slot);
    b.dmabuf.size++;
    mem->size--;
    assert(nv_rs_plane_prepare_fb(&plane, &ps.base) == -EINVAL && !ps.reserved_slot);
    mem->size++;
    assert(!b.dmabuf.vmap_calls && !b.dmabuf.begin_cpu_calls);
    assert(!nv_rs_plane_prepare_fb(&plane, &ps.base));
    assert(!nv_rs_fb_begin_prime_sync(&b.fb, &ps, &copy));
    assert(!nv_rs_fb_commit_prime_sync(&copy));
    for (int y = 0; y < 32; y++) {
        u8 *row = (u8 *)copy.slot->mem->kmap_addr + y * 256;
        assert(!memcmp(row, pixels + y * 128, 128) && row[128] == 0);
    }
    nv_rs_fb_slot_unpin(copy.slot);
    nv_rs_plane_cleanup_fb(&plane, &ps.base);
    b.fb.prime_staging_pitch = 128;
    assert(nv_rs_plane_atomic_check(&plane, &state) == -EINVAL);
    nv_rs_fb_release_staging(dev->nv.kms_dev, &b.fb);
}

/* Two heads reading one FB each need a spare on the next transaction.
 * A failed copy on B stays pending through a successful update on A. */
static void check_clone_updates(struct drm_device *dev) {
    struct nv_rs_kms_device *kms = dev->nv.kms_dev;
    struct test_fb_bundle clone;
    struct nv_rs_drm_crtc heads[2] = {0};
    struct drm_plane planes[2] = {0};
    struct nv_rs_plane_state initial[2] = {0}, update[2] = {0};
    struct nv_rs_crtc_state first[2] = {0}, next[2] = {0}, retry = { .base.active = true };
    nv_rs_drm_atomic_state_t states[2] = {0}, retry_state = { .crtc_state = &retry.base };
    int before = kms->alloc_calls;

    init_bundle(&clone, dev, 0xbb, 106);
    for (unsigned i = 0; i < 2; i++) {
        heads[i].head = i;
        heads[i].base.dev = planes[i].dev = dev;
        heads[i].base.primary = &planes[i];
        INIT_LIST_HEAD(&heads[i].deferred_retired_fbs);
        initial[i].base.fb = update[i].base.fb = &clone.fb.base;
        assert(!nv_rs_plane_prepare_fb(&planes[i], &initial[i].base));
        assert(initial[i].reserved_slot == &clone.fb.prime_staging[i]);
        assert(initial[i].reserved_slot->prepare_reserved);
    }
    for (unsigned i = 0; i < 2; i++) {
        first[i].base.active = true;
        states[i].crtc_state = &first[i].base;
        states[i].new_primary = planes[i].state = &initial[i].base;
        nv_rs_crtc_atomic_flush(&heads[i].base, &states[i]);
        assert(!initial[i].reserved_slot && !initial[i].prime_dirty);
        assert(heads[i].hw_primary_staging_slot == &clone.fb.prime_staging[i]);
        assert(heads[i].hw_primary_staging_slot->scanout_pins == 1);
    }
    memset(clone.src_pixels, 0xcc, sizeof(clone.src_pixels));
    for (unsigned i = 0; i < 2; i++) {
        assert(!nv_rs_plane_prepare_fb(&planes[i], &update[i].base));
        assert(update[i].reserved_slot == &clone.fb.prime_staging[i + 2]);
        next[i].base.active = true;
        states[i].crtc_state = &next[i].base;
        states[i].new_primary = planes[i].state = &update[i].base;
    }
    assert(kms->alloc_calls == before + 3);
    clone.dmabuf.begin_cpu_fail_count = 1;
    clone.dmabuf.begin_cpu_err = -EIO;
    nv_rs_crtc_atomic_flush(&heads[1].base, &states[1]);
    assert(next[1].staging_failed && update[1].prime_dirty);
    nv_rs_crtc_atomic_flush(&heads[0].base, &states[0]);
    assert(!update[0].prime_dirty && update[1].prime_dirty);
    int copies = clone.dmabuf.begin_cpu_calls;
    nv_rs_crtc_atomic_flush(&heads[1].base, &retry_state);
    assert(clone.dmabuf.begin_cpu_calls == copies + 1 && !update[1].prime_dirty);
    for (unsigned i = 0; i < 2; i++) {
        struct nv_rs_crtc_state *done = i ? &retry : &next[0];
        assert(done->retired_primary_slot == &clone.fb.prime_staging[i]);
        assert(*(u8 *)done->retired_primary_slot->mem->kmap_addr == 0xbb);
        assert(*(u8 *)heads[i].hw_primary_staging_slot->mem->kmap_addr == 0xcc);
        nv_rs_fb_slot_unpin(done->retired_primary_slot);
        drm_framebuffer_put(done->retired_primary_fb);
        nv_rs_crtc_release_hw_fbs(&heads[i]);
        nv_rs_plane_cleanup_fb(&planes[i], &initial[i].base);
        nv_rs_plane_cleanup_fb(&planes[i], &update[i].base);
    }
    assert(clone.fb.base.refs == 1);
    nv_rs_fb_release_staging(kms, &clone.fb);
}

static void queue_snapshot(struct nv_rs_drm_crtc *head, struct nv_rs_prime_staging_slot *slot) {
    struct nv_rs_deferred_fb *node = calloc(1, sizeof(*node));
    assert(node);
    nv_rs_fb_slot_pin(slot);
    drm_framebuffer_get(&slot->fb->base);
    nv_rs_crtc_queue_retired_fb(head, &slot->fb->base, slot, node);
}

static void run_retry(struct nv_rs_drm_crtc *head) {
    assert(head->retire_work.work.queued);
    head->retire_work.work.queued = 0;
    nv_rs_crtc_retire_work(&head->retire_work.work);
}

static void check_retirement_retry(struct drm_device *dev) {
    struct nv_rs_kms_device *kms = dev->nv.kms_dev;
    struct nv_rs_drm_crtc head = { .base.dev = dev };
    struct drm_plane plane = { .dev = dev };
    struct test_fb_bundle b;
    struct nv_rs_plane_state ps = { .base.fb = &b.fb.base };
    struct nv_rs_prime_staging_slot *slot = &b.fb.prime_staging[0];
    int commits = kms->commit_calls;

    init_bundle(&b, dev, 0xdd, 107);
    INIT_LIST_HEAD(&head.deferred_retired_fbs);
    dev->nv.num_heads = 1;
    dev->nv.crtcs = &head;
    watched_batch = &head.deferred_retired_fbs;
    watched_lock = &head.hw_fb_lock;
    /* Model other consumers occupying every alternate slot. */
    for (unsigned i = 1; i < ARRAY_SIZE(b.fb.prime_staging); i++)
        b.fb.prime_staging[i].prepare_reserved = true;
    for (int worker = 1; worker >= 0; worker--) {
        slot->valid = true;
        queue_snapshot(&head, slot);
        kms->idle = false;
        nv_rs_crtc_retire_fbs(&head, true);
        assert(slot->scanout_pins && head.retire_work.work.queued && b.fb.base.refs == 2);
        int checks = kms->idle_checks;
        run_retry(&head);
        assert(head.retire_work.work.queued && slot->scanout_pins && b.fb.base.refs == 2);
        if (worker) {
            kms->idle = true;
            run_retry(&head);
            assert(!head.retire_work.work.queued && !slot->scanout_pins);
            assert(list_empty(&head.deferred_retired_fbs));
        } else {
            for (unsigned i = 1; i < NV_RS_FB_RETIRE_RETRIES; i++)
                run_retry(&head);
            assert(!head.retire_work.work.queued && slot->scanout_pins);
            assert(kms->idle_checks == checks + NV_RS_FB_RETIRE_RETRIES);
            nv_rs_fb_staging_revoke_bar1(&slot->revoker);
            assert(nv_rs_plane_prepare_fb(&plane, &ps.base) == -EBUSY);
            assert(slot->valid && slot->scanout_pins && slot->mem == &b.staging_mem);
            kms->idle = true;
        }
        assert(!nv_rs_plane_prepare_fb(&plane, &ps.base));
        assert(ps.reserved_slot == slot && !slot->scanout_pins && !slot->revoked);
        assert(list_empty(&head.deferred_retired_fbs) && b.fb.base.refs == 1);
        assert(kms->commit_calls == commits);
        nv_rs_plane_cleanup_fb(&plane, &ps.base);
    }
    assert(slot->mem != &b.staging_mem && !head.retire_work.work.queued);
    /* VRAM can run out before the slot limit. Retire the old copy and
     * reserve it without allocating a second buffer. */
    b.fb.prime_staging[1].prepare_reserved = false;
    queue_snapshot(&head, slot);
    kms->fail_alloc = true;
    assert(!nv_rs_plane_prepare_fb(&plane, &ps.base));
    assert(ps.reserved_slot == slot && !slot->scanout_pins && b.fb.base.refs == 1);
    kms->fail_alloc = false;
    nv_rs_plane_cleanup_fb(&plane, &ps.base);

    /* The last retry must not outlive the CRTC or put a framebuffer twice. */
    queue_snapshot(&head, slot);
    kms->idle = false;
    nv_rs_crtc_retire_fbs(&head, true);
    assert(head.retire_work.work.queued && slot->scanout_pins);
    dev->nv.mode_config_inited = true;
    nv_rs_drm_release_all_hw_fbs(&dev->nv);
    assert(!head.retire_work.work.queued && !slot->scanout_pins && b.fb.base.refs == 1);
    assert(list_empty(&head.deferred_retired_fbs));
    nv_rs_fb_release_staging(kms, &b.fb);
    dev->nv.mode_config_inited = false;
    dev->nv.num_heads = 0;
    dev->nv.crtcs = NULL;
    watched_batch = NULL;
    watched_lock = NULL;
}

int main(void) {
    struct nv_rs_kms_device kms = {0};
    struct drm_device dev = { .nv = {
        .kms_dev = &kms, .caps = { .window_channel_class = 0xc97eU, .display_present = true },
    } };
    struct drm_plane primary = { .dev = &dev }, cursor = { .dev = &dev };
    struct nv_rs_drm_crtc nv_crtc = {
        .base = { .dev = &dev, .primary = &primary, .cursor = &cursor },
        .head = 0,
    };
    INIT_LIST_HEAD(&nv_crtc.deferred_retired_fbs);
    struct test_fb_bundle fb1, fb2, cur1, cur2;
    init_bundle(&fb1, &dev, 0x11, 101);
    init_bundle(&fb2, &dev, 0x22, 102);
    init_bundle(&cur1, &dev, 0x33, 201);
    init_bundle(&cur2, &dev, 0x44, 202);

    /* 1. prepare_fb validates & retains vmap without touching rendering fence. */
    struct dma_fence in_fence = {0};
    struct nv_rs_plane_state ps_fail = { .base = { .fb = &fb1.fb.base, .fence = &in_fence } };
    fb1.dmabuf.fail_vmap = -ENOMEM;
    assert(nv_rs_plane_prepare_fb(&primary, &ps_fail.base) == -ENOMEM);
    assert(!ps_fail.prime_mapped && ps_fail.base.fence == &in_fence);
    fb1.dmabuf.fail_vmap = 0;

    fb1.dmabuf.null_vmap = 1;
    assert(nv_rs_plane_prepare_fb(&primary, &ps_fail.base) == -EINVAL);
    assert(!ps_fail.prime_mapped && fb1.dmabuf.vmap_calls == fb1.dmabuf.vunmap_calls + 1);
    fb1.dmabuf.null_vmap = 0;

    struct nv_rs_plane_state ps1 = { .base = { .fb = &fb1.fb.base, .fence = &in_fence } };
    struct nv_rs_plane_state cs1 = { .base = { .fb = &cur1.fb.base, .visible = true, .crtc_w = 64, .crtc_h = 4 } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps1.base) == 0);
    assert(ps1.prime_mapped && ps1.base.fence == &in_fence);
    assert(nv_rs_plane_prepare_fb(&cursor, &cs1.base) == 0);
    assert(cs1.prime_mapped);
    int fb1_vmaps_after_prepare = fb1.dmabuf.vmap_calls;

    /* 2. Initial flip retries transient -EAGAIN, copies without remapping, pins hw FBs. */
    fb1.dmabuf.begin_cpu_fail_count = 1;
    fb1.dmabuf.begin_cpu_err = -EAGAIN;
    primary.state = &ps1.base;
    cursor.state = &cs1.base;
    struct drm_pending_vblank_event ev1 = {0};
    struct nv_rs_crtc_state crtc_st1 = { .base = { .active = true, .needs_modeset = true, .event = &ev1 } };
    nv_rs_drm_atomic_state_t st1 = { .crtc_state = &crtc_st1.base, .new_primary = &ps1.base, .new_cursor = &cs1.base };
    /* Production commit_tail enables the CRTC (vblank on) before it flushes planes,
     * so the flip event is armed for the next vblank rather than sent immediately. */
    nv_rs_crtc_prestage_modeset(&nv_crtc.base, &crtc_st1.base);
    assert(crtc_st1.pre_staged_pri_slot && crtc_st1.pre_staged_cur_slot);
    nv_rs_crtc_atomic_enable(&nv_crtc.base, &st1);
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st1);
    assert(kms.commit_calls == 1);
    assert(fb1.dmabuf.vmap_calls == fb1_vmaps_after_prepare);
    assert(fb1.dmabuf.begin_cpu_calls == 2 && fb1.dmabuf.end_cpu_calls == 1);
    assert(memcmp(fb1.dst_pixels, fb1.src_pixels, sizeof(fb1.dst_pixels)) == 0);
    assert(memcmp(cur1.dst_pixels, cur1.src_pixels, sizeof(cur1.dst_pixels)) == 0);
    assert(nv_crtc.hw_primary_fb == &fb1.fb.base && fb1.fb.base.refs == 2);
    assert(nv_crtc.hw_primary_staging_slot == &fb1.fb.prime_staging[0]);
    assert(fb1.fb.prime_staging[0].scanout_pins == 1);
    assert(nv_crtc.hw_cursor_fb == &cur1.fb.base && cur1.fb.base.refs == 2);
    assert(nv_crtc.hw_cursor_staging_slot == &cur1.fb.prime_staging[0]);
    assert(cur1.fb.prime_staging[0].scanout_pins == 1);
    assert(nv_crtc.hw_cursor_fb_id == 201);
    assert(ev1.armed == 1 && ev1.sent == 0 && ev1.canceled == 0 && !crtc_st1.staging_failed && nv_crtc.vblank_on);

    /* 3. Primary staging failure preserves active surface, skips commit_head, delivers event + out-fence error. */
    struct nv_rs_plane_state ps2 = { .base = { .fb = &fb2.fb.base } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps2.base) == 0);
    fb2.dmabuf.begin_cpu_fail_count = 10;
    fb2.dmabuf.begin_cpu_err = -EIO;
    primary.state = &ps2.base;
    struct dma_fence out_f2 = {0};
    struct drm_pending_vblank_event ev2 = {
        .base = { .fence = &out_f2 },
    };
    struct nv_rs_crtc_state crtc_st2 = { .base = { .active = true, .event = &ev2 } };
    nv_rs_drm_atomic_state_t st2 = { .crtc_state = &crtc_st2.base, .new_primary = &ps2.base };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st2);
    assert(kms.commit_calls == 1);
    assert(nv_crtc.hw_primary_fb == &fb1.fb.base && fb1.fb.base.refs == 2);
    assert(nv_crtc.hw_cursor_fb == &cur1.fb.base && cur1.fb.base.refs == 2);
    assert(crtc_st2.retired_primary_fb == NULL && crtc_st2.staging_failed);
    assert(ev2.armed == 1 && ev2.sent == 0 && ev2.canceled == 0);
    assert(out_f2.error == -EIO);

    /* 4. Reusing active fb1 allocates spare slot 1; cursor staging failure leaves
     * active slot 0 pixels and validity untouched and does not disable cursor. */
    struct nv_rs_plane_state ps1b = { .base = { .fb = &fb1.fb.base } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps1b.base) == 0);
    assert(kms.alloc_calls == 1 && fb1.fb.prime_staging[1].mem != NULL);
    assert(fb1.fb.prime_staging[1].scanout_pins == 0);
    struct nv_rs_plane_state cs2 = { .base = { .fb = &cur2.fb.base, .visible = true, .crtc_w = 64, .crtc_h = 4 } };
    assert(nv_rs_plane_prepare_fb(&cursor, &cs2.base) == 0);
    memset(fb1.src_pixels, 0x99, sizeof(fb1.src_pixels));
    primary.state = &ps1b.base;
    cur2.dmabuf.begin_cpu_fail_count = 10;
    cur2.dmabuf.begin_cpu_err = -ENOMEM;
    cursor.state = &cs2.base;
    struct dma_fence out_f3 = {0};
    struct drm_pending_vblank_event ev3 = {
        .base = { .fence = &out_f3 },
    };
    struct nv_rs_crtc_state crtc_st3 = { .base = { .active = true, .event = &ev3 } };
    nv_rs_drm_atomic_state_t st3 = {
        .crtc_state = &crtc_st3.base, .new_primary = &ps1b.base, .new_cursor = &cs2.base,
    };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st3);
    assert(kms.commit_calls == 1);
    assert(fb1.dst_pixels[0] == 0x11 && fb1.dst_pixels[sizeof(fb1.dst_pixels) - 1] == 0x11);
    assert(fb1.dmabuf.begin_cpu_calls == 3 && fb1.dmabuf.end_cpu_calls == 2);
    assert(fb1.fb.prime_staging[0].valid && fb1.fb.prime_staging[0].scanout_pins == 1);
    assert(!fb1.fb.prime_staging[1].valid && !fb1.fb.prime_staging[1].copy_busy);
    assert(!fb1.fb.prime_staging[1].prepare_reserved && ps1b.reserved_slot == NULL);
    assert(ps1b.prime_dirty);
    assert(nv_crtc.hw_primary_fb == &fb1.fb.base && nv_crtc.hw_cursor_fb == &cur1.fb.base);
    assert(nv_crtc.hw_primary_staging_slot == &fb1.fb.prime_staging[0]);
    assert(ev3.armed == 1 && ev3.sent == 0 && ev3.canceled == 0);
    assert(out_f3.error == -ENOMEM && crtc_st3.staging_failed);

    /* 5. Duplicated retry after failed same-FB update re-acquires spare slot 1
     * (never permanently -EBUSY), flips fb1 from slot 0 -> slot 1 + flips cursor. */
    struct nv_rs_plane_state ps1b_retry = { .base = { .fb = &fb1.fb.base } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps1b_retry.base) == 0);
    assert(ps1b_retry.reserved_slot == &fb1.fb.prime_staging[1]);
    primary.state = &ps1b_retry.base;
    cur2.dmabuf.begin_cpu_fail_count = 0;
    struct drm_pending_vblank_event ev4a = {0};
    struct nv_rs_crtc_state crtc_st4a = { .base = { .active = true, .event = &ev4a } };
    nv_rs_drm_atomic_state_t st4a = {
        .crtc_state = &crtc_st4a.base, .new_primary = &ps1b_retry.base, .new_cursor = &cs2.base,
    };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st4a);
    assert(kms.commit_calls == 2);
    assert(fb1.dst_pixels[0] == 0x11 && fb1.dst_pixels[sizeof(fb1.dst_pixels) - 1] == 0x11);
    assert(memcmp(fb1.fb.prime_staging[1].mem->kmap_addr, fb1.src_pixels, sizeof(fb1.src_pixels)) == 0);
    assert(memcmp(cur2.dst_pixels, cur2.src_pixels, sizeof(cur2.dst_pixels)) == 0);
    assert(fb1.fb.prime_staging[1].valid && cur2.fb.prime_staging[0].valid);
    assert(!ps1b_retry.prime_dirty);
    assert(nv_crtc.hw_primary_fb == &fb1.fb.base && fb1.fb.base.refs == 3);
    assert(nv_crtc.hw_primary_staging_slot == &fb1.fb.prime_staging[1]);
    assert(fb1.fb.prime_staging[1].scanout_pins == 1 && fb1.fb.prime_staging[0].scanout_pins == 1);
    assert(nv_crtc.hw_cursor_fb == &cur2.fb.base && cur2.fb.base.refs == 2);
    assert(nv_crtc.hw_cursor_fb_id == 202);
    assert(crtc_st4a.retired_primary_fb == &fb1.fb.base);
    assert(crtc_st4a.retired_primary_slot == &fb1.fb.prime_staging[0]);
    assert(crtc_st4a.retired_cursor_fb == &cur1.fb.base);
    assert(crtc_st4a.retired_cursor_slot == &cur1.fb.prime_staging[0]);
    assert(ev4a.armed == 1 && ev4a.canceled == 0 && !crtc_st4a.staging_failed);
    nv_rs_fb_slot_unpin(crtc_st4a.retired_primary_slot);
    drm_framebuffer_put(crtc_st4a.retired_primary_fb);
    nv_rs_fb_slot_unpin(crtc_st4a.retired_cursor_slot);
    drm_framebuffer_put(crtc_st4a.retired_cursor_fb);
    assert(fb1.fb.base.refs == 2 && fb1.fb.prime_staging[0].scanout_pins == 0);
    assert(cur1.fb.base.refs == 1 && cur1.fb.prime_staging[0].scanout_pins == 0);
    nv_rs_plane_cleanup_fb(&primary, &ps1.base);
    assert(!fb1.fb.prime_staging[0].prepare_reserved);

    /* 6. Subsequent primary flip to fb2 retires fb1 slot 1 cleanly; -ETIMEDOUT retains both. */
    fb2.dmabuf.begin_cpu_fail_count = 0;
    primary.state = &ps2.base;
    struct drm_pending_vblank_event ev4 = {0};
    struct nv_rs_crtc_state crtc_st4 = { .base = { .active = true, .event = &ev4 } };
    nv_rs_drm_atomic_state_t st4 = { .crtc_state = &crtc_st4.base, .new_primary = &ps2.base };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st4);
    assert(kms.commit_calls == 3);
    assert(kms.last_commit.primary_mem == &fb2.staging_mem);
    assert(kms.last_commit.cursor_mem == &cur2.staging_mem);
    assert(memcmp(fb2.dst_pixels, fb2.src_pixels, sizeof(fb2.dst_pixels)) == 0);
    assert(nv_crtc.hw_primary_fb == &fb2.fb.base && fb2.fb.base.refs == 2);
    assert(nv_crtc.hw_cursor_fb == &cur2.fb.base && cur2.fb.base.refs == 2);
    assert(crtc_st4.retired_primary_fb == &fb1.fb.base);
    assert(crtc_st4.retired_primary_slot == &fb1.fb.prime_staging[1]);
    assert(crtc_st4.retired_cursor_fb == NULL);
    assert(ev4.armed == 1 && ev4.canceled == 0 && !crtc_st4.staging_failed);
    nv_rs_fb_slot_unpin(crtc_st4.retired_primary_slot);
    drm_framebuffer_put(crtc_st4.retired_primary_fb);
    assert(fb1.fb.base.refs == 1 && fb1.fb.prime_staging[1].scanout_pins == 0);
    nv_rs_plane_cleanup_fb(&primary, &ps1b.base);
    assert(!fb1.fb.prime_staging[1].prepare_reserved);

    struct nv_rs_plane_state ps1c = { .base = { .fb = &fb1.fb.base } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps1c.base) == 0);
    primary.state = &ps1c.base;
    kms.commit_rc = -ETIMEDOUT;
    struct drm_pending_vblank_event ev_to = {0};
    struct nv_rs_crtc_state crtc_st_to = { .base = { .active = true, .event = &ev_to } };
    nv_rs_drm_atomic_state_t st_to = { .crtc_state = &crtc_st_to.base, .new_primary = &ps1c.base };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st_to);
    assert(nv_crtc.hw_primary_fb == &fb1.fb.base && fb1.fb.base.refs == 2);
    assert(crtc_st_to.retired_primary_fb == &fb2.fb.base && fb2.fb.base.refs == 2);
    assert(crtc_st_to.retired_primary_slot == &fb2.fb.prime_staging[0]);
    assert(fb2.fb.prime_staging[0].scanout_pins == 1 && fb1.fb.prime_staging[0].scanout_pins == 1);
    assert(nv_crtc.hw_cursor_fb_id == 0);
    kms.commit_rc = 0;
    nv_rs_fb_slot_unpin(nv_crtc.hw_primary_staging_slot);
    drm_framebuffer_put(nv_crtc.hw_primary_fb);
    nv_crtc.hw_primary_fb = &fb2.fb.base;
    nv_crtc.hw_primary_staging_slot = &fb2.fb.prime_staging[0];
    assert(fb1.fb.base.refs == 1 && fb2.fb.base.refs == 2);

    /* 7. Failed disable during normal runtime keeps active hw FBs pinned; unplug alone does not confirm detach. */
    kms.commit_rc = -EBUSY;
    nv_rs_crtc_atomic_disable(&nv_crtc.base, &st4);
    assert(nv_crtc.hw_primary_fb == &fb2.fb.base && nv_crtc.hw_cursor_fb == &cur2.fb.base);
    dev.unplugged = 1;
    nv_rs_crtc_atomic_disable(&nv_crtc.base, &st4);
    assert(nv_crtc.hw_primary_fb == &fb2.fb.base && nv_crtc.hw_cursor_fb == &cur2.fb.base);
    assert(fb2.fb.base.refs == 2 && cur2.fb.base.refs == 2);
    assert(fb2.fb.prime_staging[0].scanout_pins == 1 && cur2.fb.prime_staging[0].scanout_pins == 1);
    assert(fb2.fb.prime_staging[0].mem == &fb2.staging_mem);
    /* A prepare-time poll is busy as disable arrives. Even a successful
     * disable must keep both active planes and the earlier batch pinned. */
    struct nv_rs_crtc_state disabled = {0};
    nv_rs_drm_atomic_state_t off = { .crtc_state = &disabled.base };
    kms.commit_rc = 0;
    kms.idle = false;
    queue_snapshot(&nv_crtc, &fb1.fb.prime_staging[0]);
    assert(!nv_rs_crtc_retire_fbs(&nv_crtc, false));
    nv_rs_crtc_atomic_disable(&nv_crtc.base, &off);
    assert(!nv_crtc.hw_primary_fb && !nv_crtc.hw_cursor_fb);
    assert(disabled.retired_primary_fb == &fb2.fb.base && disabled.retired_cursor_fb == &cur2.fb.base);
    assert(fb1.fb.base.refs == 2 && fb2.fb.base.refs == 2 && cur2.fb.base.refs == 2);
    /* Model the commit tail after flip_done. */
    nv_rs_crtc_queue_retired_fb(&nv_crtc, disabled.retired_primary_fb, disabled.retired_primary_slot,
                                 calloc(1, sizeof(struct nv_rs_deferred_fb)));
    nv_rs_crtc_queue_retired_fb(&nv_crtc, disabled.retired_cursor_fb, disabled.retired_cursor_slot,
                                 calloc(1, sizeof(struct nv_rs_deferred_fb)));
    assert(!nv_rs_crtc_retire_fbs(&nv_crtc, true));
    run_retry(&nv_crtc);
    assert(fb1.fb.prime_staging[0].scanout_pins && fb2.fb.prime_staging[0].scanout_pins);
    assert(cur2.fb.prime_staging[0].scanout_pins);
    kms.idle = true;
    run_retry(&nv_crtc);
    assert(!nv_crtc.retire_work.work.queued && list_empty(&nv_crtc.deferred_retired_fbs));
    assert(fb1.fb.base.refs == 1 && fb2.fb.base.refs == 1 && cur2.fb.base.refs == 1);
    dev.unplugged = 0;

    /* 8. Finding #1: BAR1 revoke between begin and commit returns -ENODEV, preserves
     * slot mem refcount for fb_destroy, and atomic_flush skips commit_head. */
    struct test_fb_bundle fb_rev;
    init_bundle(&fb_rev, &dev, 0x55, 103);
    INIT_LIST_HEAD(&fb_rev.staging_mem.bar1_revokers);
    INIT_LIST_HEAD(&fb_rev.fb.prime_staging[0].revoker.link);
    fb_rev.fb.prime_staging[0].revoker.revoke = nv_rs_fb_staging_revoke_bar1;
    list_add_tail(&fb_rev.fb.prime_staging[0].revoker.link, &fb_rev.staging_mem.bar1_revokers);
    fb_rev.fb.prime_staging[0].revoker_attached = true;
    struct nv_rs_plane_state ps_rev = { .base = { .fb = &fb_rev.fb.base } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps_rev.base) == 0);
    struct nv_rs_prime_sync_ctx rev_ctx = {0};
    assert(nv_rs_fb_begin_prime_sync(&fb_rev.fb, &ps_rev, &rev_ctx) == 0);
    fb_rev.staging_mem.bar1_revoked = true;
    fb_rev.staging_mem.kmap_addr = NULL;
    fb_rev.fb.prime_staging[0].revoker.revoke(&fb_rev.fb.prime_staging[0].revoker);
    assert(fb_rev.fb.prime_staging[0].revoked && fb_rev.fb.prime_staging[0].mem == &fb_rev.staging_mem);
    assert(nv_rs_fb_commit_prime_sync(&rev_ctx) == -ENODEV);
    assert(!rev_ctx.active && !fb_rev.fb.prime_staging[0].valid);
    nv_rs_plane_cleanup_fb(&primary, &ps_rev.base);
    mock_free_memory_calls = 0;
    kms.fail_alloc = true;
    assert(nv_rs_plane_prepare_fb(&primary, &ps_rev.base) == -ENOMEM);
    assert(!ps_rev.reserved_slot && !fb_rev.fb.prime_staging[0].prepare_reserved);
    assert(list_empty(&fb_rev.staging_mem.bar1_revokers) && mock_free_memory_calls == 1);
    kms.fail_alloc = false;
    assert(!nv_rs_plane_prepare_fb(&primary, &ps_rev.base));
    assert(ps_rev.reserved_slot == &fb_rev.fb.prime_staging[0] && !ps_rev.reserved_slot->revoked);
    assert(!nv_rs_fb_begin_prime_sync(&fb_rev.fb, &ps_rev, &rev_ctx));
    assert(!nv_rs_fb_commit_prime_sync(&rev_ctx));
    assert(!memcmp(rev_ctx.slot->mem->kmap_addr, fb_rev.src_pixels, sizeof(fb_rev.src_pixels)));
    nv_rs_fb_slot_unpin(rev_ctx.slot);
    nv_rs_plane_cleanup_fb(&primary, &ps_rev.base);
    nv_rs_fb_release_staging(&kms, &fb_rev.fb);
    assert(mock_free_memory_calls == 2);

    /* 9. A failed primary sync must force a fresh cursor copy on recovery. */
    struct test_fb_bundle fb_bad, cur_stale;
    init_bundle(&fb_bad, &dev, 0x66, 104);
    init_bundle(&cur_stale, &dev, 0x77, 203);
    struct nv_rs_plane_state ps_bad = { .base = { .fb = &fb_bad.fb.base } };
    struct nv_rs_plane_state cs_stale = { .base = { .fb = &cur_stale.fb.base, .visible = true, .crtc_w = 64, .crtc_h = 4 } };
    assert(nv_rs_plane_prepare_fb(&primary, &ps_bad.base) == 0);
    /* The failed update can also target the cursor already on screen.
     * Its pinned pixels stay valid, but the next primary-only flip must copy. */
    nv_crtc.hw_cursor_fb = &cur_stale.fb.base;
    drm_framebuffer_get(nv_crtc.hw_cursor_fb);
    nv_crtc.hw_cursor_staging_slot = &cur_stale.fb.prime_staging[0];
    nv_rs_fb_slot_pin(nv_crtc.hw_cursor_staging_slot);
    cur_stale.fb.prime_staging[0].valid = true;
    memset(cur_stale.dst_pixels, 0x11, sizeof(cur_stale.dst_pixels));
    assert(nv_rs_plane_prepare_fb(&cursor, &cs_stale.base) == 0);
    cur_stale.fb.prime_staging[1].valid = true;
    fb_bad.dmabuf.begin_cpu_fail_count = 10;
    fb_bad.dmabuf.begin_cpu_err = -EIO;
    primary.state = &ps_bad.base;
    cursor.state = &cs_stale.base;
    int commits_before_f3 = kms.commit_calls;
    struct drm_pending_vblank_event ev_f3 = {0};
    struct nv_rs_crtc_state crtc_st_f3 = { .base = { .active = true, .event = &ev_f3 } };
    nv_rs_drm_atomic_state_t st_f3 = { .crtc_state = &crtc_st_f3.base, .new_primary = &ps_bad.base, .new_cursor = &cs_stale.base };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st_f3);
    assert(kms.commit_calls == commits_before_f3);
    assert(cur_stale.fb.prime_staging[0].valid && cs_stale.prime_dirty);
    assert(!cur_stale.fb.prime_staging[1].valid);
    assert(!cs_stale.reserved_slot && !cur_stale.fb.prime_staging[1].prepare_reserved);
    fb_bad.dmabuf.begin_cpu_fail_count = 0;
    struct nv_rs_crtc_state retry = { .base.active = true };
    nv_rs_drm_atomic_state_t retry_state = { .crtc_state = &retry.base, .new_primary = &ps_bad.base };
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &retry_state);
    assert(kms.commit_calls == commits_before_f3 + 1);
    assert(kms.last_commit.cursor_mem == cur_stale.fb.prime_staging[1].mem);
    assert(!cs_stale.prime_dirty && cur_stale.dst_pixels[0] == 0x11);
    assert(!memcmp(kms.last_commit.cursor_mem->kmap_addr, cur_stale.src_pixels, sizeof(cur_stale.src_pixels)));
    nv_rs_fb_slot_unpin(retry.retired_cursor_slot);
    drm_framebuffer_put(retry.retired_cursor_fb);
    nv_rs_crtc_release_hw_fbs(&nv_crtc);
    nv_rs_fb_release_staging(&kms, &cur_stale.fb);
    nv_rs_plane_cleanup_fb(&primary, &ps_bad.base);
    nv_rs_plane_cleanup_fb(&cursor, &cs_stale.base);

    /* 10. A failed modeset copy must prevent detach and vblank_off. */
    struct test_fb_bundle fb_keep;
    init_bundle(&fb_keep, &dev, 0x88, 105);
    nv_crtc.hw_primary_fb = &fb_keep.fb.base;
    nv_crtc.hw_primary_staging_slot = &fb_keep.fb.prime_staging[0];
    nv_rs_fb_slot_pin(nv_crtc.hw_primary_staging_slot);
    fb_keep.fb.base.refs = 2;
    struct nv_rs_plane_state ps_modeset = { .base = { .fb = &fb_bad.fb.base } };
    primary.state = &ps_modeset.base;
    cursor.state = NULL;
    assert(!nv_rs_plane_prepare_fb(&primary, primary.state));
    fb_bad.dmabuf.begin_cpu_fail_count = 1;
    fb_bad.dmabuf.begin_cpu_err = -EIO;
    nv_crtc.vblank_on = true;
    int vblank_off_before = dev.vblank_off_calls;
    int commits_before_f4 = kms.commit_calls;
    struct nv_rs_crtc_state crtc_st_f4 = { .base = { .active = true, .needs_modeset = true }, };
    nv_rs_drm_atomic_state_t st_f4 = { .crtc_state = &crtc_st_f4.base, .new_primary = primary.state };
    nv_rs_crtc_prestage_modeset(&nv_crtc.base, &crtc_st_f4.base);
    assert(crtc_st_f4.staging_failed && crtc_st_f4.staging_err == -EIO);
    nv_rs_crtc_atomic_disable(&nv_crtc.base, &st_f4);
    assert(kms.commit_calls == commits_before_f4 && dev.vblank_off_calls == vblank_off_before);
    assert(nv_crtc.hw_primary_fb == &fb_keep.fb.base && nv_crtc.vblank_on);
    assert(!fb_bad.dmabuf.begin_cpu_fail_count && nv_crtc.hw_primary_staging_slot->scanout_pins == 1);
    nv_rs_plane_cleanup_fb(&primary, primary.state);

    /* 11. Finding #5: visible cursor with neither staging nor kms_mem retires old cursor on success. */
    struct test_fb_bundle cur_old, cur_nostage;
    init_bundle(&cur_old, &dev, 0x99, 204);
    init_bundle(&cur_nostage, &dev, 0xaa, 205);
    cur_nostage.fb.prime_staging[0].mem = NULL;
    cur_nostage.fb.prime_staging_pitch = 0;
    cur_nostage.gem.kms_mem = NULL;
    nv_crtc.hw_cursor_fb = &cur_old.fb.base;
    cur_old.fb.base.refs = 2;
    fb_keep.fb.prime_staging[0].valid = true;
    struct nv_rs_plane_state ps_keep = { .base = { .fb = &fb_keep.fb.base } };
    struct nv_rs_plane_state cs_nostage = { .base = { .fb = &cur_nostage.fb.base, .visible = true, .crtc_w = 64, .crtc_h = 4 } };
    primary.state = &ps_keep.base;
    cursor.state = &cs_nostage.base;
    struct nv_rs_crtc_state crtc_st_f5 = { .base = { .active = true } };
    nv_rs_drm_atomic_state_t st_f5 = { .crtc_state = &crtc_st_f5.base, .new_cursor = &cs_nostage.base };
    kms.commit_rc = -EBUSY;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st_f5);
    assert(nv_crtc.hw_cursor_fb == &cur_old.fb.base);
    kms.commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st_f5);
    assert(nv_crtc.hw_cursor_fb == NULL && crtc_st_f5.retired_cursor_fb == &cur_old.fb.base);
    assert(nv_crtc.hw_cursor_fb_id == 0);
    drm_framebuffer_put(crtc_st_f5.retired_cursor_fb);
    assert(cur_old.fb.base.refs == 1);
    assert(fb_keep.fb.base.refs == 2);

    /* A completed modeset copy survives loss of either CPU aperture. */
    struct test_fb_bundle modeset_pri, modeset_cur;
    init_bundle(&modeset_pri, &dev, 0x31, 301);
    init_bundle(&modeset_cur, &dev, 0x32, 302);
    struct nv_rs_plane_state mps = { .base = { .fb = &modeset_pri.fb.base } };
    struct nv_rs_plane_state mcs = { .base = { .fb = &modeset_cur.fb.base, .visible = true } };
    primary.state = &mps.base;
    cursor.state = &mcs.base;
    assert(!nv_rs_plane_prepare_fb(&primary, &mps.base));
    assert(!nv_rs_plane_prepare_fb(&cursor, &mcs.base));
    struct nv_rs_crtc_state mstate = { .base = { .active = true, .needs_modeset = true } };
    nv_rs_drm_atomic_state_t ms = { .crtc_state = &mstate.base, .new_primary = &mps.base,
                                    .new_cursor = &mcs.base };
    nv_rs_crtc_prestage_modeset(&nv_crtc.base, &mstate.base);
    assert(mstate.prime_pre_staged);
    nv_rs_fb_staging_revoke_bar1(&mstate.pre_staged_pri_slot->revoker);
    nv_rs_fb_staging_revoke_bar1(&mstate.pre_staged_cur_slot->revoker);
    modeset_pri.staging_mem.kmap_addr = NULL;
    modeset_cur.staging_mem.kmap_addr = NULL;
    nv_rs_crtc_atomic_disable(&nv_crtc.base, &ms);
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &ms);
    assert(!mstate.staging_failed && kms.last_commit.enable);
    assert(kms.last_commit.primary_mem == &modeset_pri.staging_mem);
    assert(kms.last_commit.cursor_mem == &modeset_cur.staging_mem);
    assert(!mps.reserved_slot && !mcs.reserved_slot);
    assert(mstate.retired_primary_fb == &fb_keep.fb.base);
    nv_rs_fb_slot_unpin(mstate.retired_primary_slot);
    drm_framebuffer_put(mstate.retired_primary_fb);

    /* Primary-only and cursor-only flips must not recopy the revoked,
     * still-pinned snapshot of the plane absent from the transaction. */
    int before = kms.commit_calls;
    struct nv_rs_crtc_state flip = { .base.active = true }, move = { .base.active = true };
    nv_rs_drm_atomic_state_t pri = { .crtc_state = &flip.base, .new_primary = &ps_keep.base };
    primary.state = &ps_keep.base;
    assert(!nv_rs_plane_prepare_fb(&primary, primary.state));
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &pri);
    assert(kms.commit_calls == before + 1 && !flip.staging_failed);
    assert(kms.last_commit.primary_mem == &fb_keep.staging_mem);
    assert(kms.last_commit.cursor_mem == &modeset_cur.staging_mem && modeset_cur.dmabuf.begin_cpu_calls == 1);
    nv_rs_fb_slot_unpin(flip.retired_primary_slot);
    drm_framebuffer_put(flip.retired_primary_fb);
    nv_rs_fb_staging_revoke_bar1(&nv_crtc.hw_primary_staging_slot->revoker);
    fb_keep.staging_mem.kmap_addr = NULL;
    struct nv_rs_plane_state cs_move = { .base = { .fb = &cur_old.fb.base, .visible = true } };
    nv_rs_drm_atomic_state_t cur = { .crtc_state = &move.base, .new_cursor = &cs_move.base };
    cursor.state = &cs_move.base;
    assert(!nv_rs_plane_prepare_fb(&cursor, cursor.state));
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &cur);
    assert(kms.commit_calls == before + 2 && !move.staging_failed);
    assert(kms.last_commit.primary_mem == &fb_keep.staging_mem && fb_keep.dmabuf.begin_cpu_calls == 1);
    assert(kms.last_commit.cursor_mem == &cur_old.staging_mem);
    nv_rs_fb_slot_unpin(move.retired_cursor_slot);
    drm_framebuffer_put(move.retired_cursor_fb);
    nv_rs_crtc_release_hw_fbs(&nv_crtc);
    nv_rs_plane_cleanup_fb(&primary, &ps_keep.base);
    nv_rs_plane_cleanup_fb(&cursor, &cs_move.base);
    nv_rs_plane_cleanup_fb(&primary, &mps.base);
    nv_rs_plane_cleanup_fb(&cursor, &mcs.base);

    check_small_cursor(&dev);
    check_clone_updates(&dev);
    check_retirement_retry(&dev);

    nv_rs_plane_cleanup_fb(&primary, &ps1.base);
    nv_rs_plane_cleanup_fb(&primary, &ps1b.base);
    nv_rs_plane_cleanup_fb(&primary, &ps1b_retry.base);
    nv_rs_plane_cleanup_fb(&primary, &ps1c.base);
    nv_rs_plane_cleanup_fb(&primary, &ps2.base);
    nv_rs_plane_cleanup_fb(&cursor, &cs1.base);
    nv_rs_plane_cleanup_fb(&cursor, &cs2.base);
    assert(!ps1.prime_mapped && !ps1b.prime_mapped && !ps1b_retry.prime_mapped && !ps1c.prime_mapped);
    assert(!ps2.prime_mapped && !cs1.prime_mapped && !cs2.prime_mapped);
    assert(fb1.dmabuf.vunmap_calls == 5 && fb2.dmabuf.vunmap_calls == 1);
    assert(cur1.dmabuf.vunmap_calls == 1 && cur2.dmabuf.vunmap_calls == 1);
    nv_rs_fb_release_staging(&kms, &fb1.fb);
    return 0;
}
'''


def definition(source, start, end):
    first = source.index(start)
    return source[first:source.index(end, first) + len(end)]


class ImportedFramebufferTest(unittest.TestCase):
    def test_registration_and_plane_eligibility(self):
        source = DRIVER.read_text()
        callbacks = [definition(source, "struct nv_rs_prime_staging_slot {", "\n};"),
                     definition(source, "struct nv_rs_drm_fb {", "\n};"),
                     definition(source, "static inline bool nv_rs_fb_has_staging(", "\n}"),
                     definition(source, "static inline u64 nv_rs_cursor_pitch(", "\n}"),
                     definition(source, "static inline bool nv_rs_cursor_staging_pitch_ok(", "\n}"),
                     definition(source, "static void nv_rs_fb_staging_revoke_bar1(", "\n}"),
                     definition(source, "static void nv_rs_fb_release_staging_slot(", "\n}"),
                     definition(source, "static void nv_rs_fb_release_staging(", "\n}"),
                     definition(source, "static bool nv_rs_fb_alloc_staging_slot(", "\n}"),
                     definition(source, "static bool nv_rs_fb_setup_prime_staging(", "\n}"),
                     definition(source, "static bool nv_rs_has_window(", "\n}"),
                     definition(source, "static bool nv_rs_import_scannable(", "\n}"),
                     definition(source, "static bool nv_rs_pitch_aligned_64b(", "\n}"),
                     definition(source, "static void nv_rs_fb_drop_staging(", "\n}"),
                     definition(source, "static void nv_rs_fb_destroy(", "\n}"),
                     definition(source, "static struct drm_framebuffer *nv_rs_fb_create(", "\n}"),
                     definition(source, "static int nv_rs_plane_atomic_check(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join([MOCK, *callbacks, CASES]), text=True, check=True)
            run_probe(probe, "drm_imported_framebuffer", cwd=directory)


    def test_prime_staging_prepare_sync_and_failure_handling(self):
        source = DRIVER.read_text()
        callbacks = [definition(source, "struct nv_rs_prime_staging_slot;", ";"),
                     definition(source, "struct nv_rs_deferred_fb {", "\n};"),
                     definition(source, "struct nv_rs_drm_crtc {", "\n};"),
                     definition(source, "struct nv_rs_prime_staging_slot {", "\n};"),
                     definition(source, "struct nv_rs_drm_fb {", "\n};"),
                     definition(source, "static inline bool nv_rs_fb_has_staging(", "\n}"),
                     definition(source, "static inline u64 nv_rs_cursor_pitch(", "\n}"),
                     definition(source, "static inline bool nv_rs_cursor_staging_pitch_ok(", "\n}"),
                     definition(source, "static void nv_rs_fb_staging_revoke_bar1(", "\n}"),
                     definition(source, "static void nv_rs_fb_slot_pin(", "\n}"),
                     definition(source, "static void nv_rs_fb_slot_unpin(", "\n}"),
                     definition(source, "static void nv_rs_fb_release_staging_slot(", "\n}"),
                     definition(source, "static void nv_rs_fb_release_staging(", "\n}"),
                     definition(source, "static bool nv_rs_fb_alloc_staging_slot(", "\n}"),
                     definition(source, "static bool nv_rs_fb_setup_prime_staging(", "\n}"),
                     definition(source, "static int nv_rs_fb_ensure_spare_staging(", "\n}"),
                     definition(source, "static bool nv_rs_has_window(", "\n}"),
                     definition(source, "static bool nv_rs_pitch_aligned_64b(", "\n}"),
                     definition(source, "static int nv_rs_plane_atomic_check(", "\n}"),
                     definition(source, "#ifdef NV_RS_HAVE_LINUX_IOSYS_MAP_H\ntypedef struct iosys_map", "\n#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)")
                     .rsplit("\n#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)", 1)[0],
                     definition(source, "struct nv_rs_crtc_state {", "\n#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)")
                     .rsplit("\n#if defined(NV_RS_HAVE_DRM_ATOMIC_CREATE_STATE)", 1)[0],
                     definition(source, "static void nv_rs_crtc_queue_retired_fb(", "\n}"),
                     definition(source, "static void nv_rs_crtc_release_hw_fbs(", "\n}"),
                     definition(source, "static void nv_rs_drm_release_all_hw_fbs(", "\n}"),
                     definition(source, "static void nv_rs_crtc_atomic_enable(", "\n}"),
                     definition(source, "static void nv_rs_crtc_retire_hw_fbs(", "\n}"),
                     definition(source, "static void nv_rs_crtc_atomic_disable_kms(", "\n}"),
                     definition(source, "static void nv_rs_crtc_atomic_disable(", "\n}"),
                     definition(source, "static bool nv_rs_can_reuse_staging(", "\n}"),
                     definition(source, "static void nv_rs_crtc_atomic_flush_kms(", "\n}"),
                     definition(source, "static void nv_rs_crtc_atomic_flush(", "\n}"),
                     definition(source, "static void nv_rs_crtc_prestage_modeset(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe_staging"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join([STAGING_MOCK, *callbacks, STAGING_CASES]), text=True, check=True)
            run_probe(probe, "drm_prime_staging", cwd=directory)

        commit_tail = definition(source, "static void nv_rs_atomic_commit_tail(", "\n}")
        self.assertLess(commit_tail.index("nv_rs_crtc_prestage_modeset"),
                        commit_tail.index("nv_rs_resolve_modeset_staging_handoff"))
        self.assertLess(commit_tail.index("nv_rs_resolve_modeset_staging_handoff"),
                        commit_tail.index("drm_atomic_helper_commit_modeset_disables"))
        hw_done = commit_tail.index("drm_atomic_helper_commit_hw_done")
        for field in ("primary", "cursor"):
            self.assertLess(commit_tail.index(f"= nv_cs->retired_{field}_fb;"), hw_done)
            self.assertLess(commit_tail.index(f"nv_cs->retired_{field}_fb = NULL;"), hw_done)
        self.assertLess(commit_tail.index("drm_atomic_helper_wait_for_flip_done"),
                        commit_tail.index("nv_rs_crtc_queue_retired_fb"))
        self.assertLess(commit_tail.index("nv_rs_crtc_queue_retired_fb"),
                        commit_tail.index("nv_rs_crtc_retire_fbs"))
        retire = definition(source, "static bool nv_rs_crtc_retire_fbs(", "\n}")
        self.assertLess(retire.index("wait_win_idle"), retire.index("list_splice_init"))
        self.assertLess(retire.index("nv_rs_kms_exit"), retire.index("nv_rs_release_retired_fbs"))


if __name__ == "__main__":
    unittest.main()
