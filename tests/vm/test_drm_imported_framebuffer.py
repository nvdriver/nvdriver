"""Exercise PRIME framebuffer registration and plane checks using the driver callbacks."""

from pathlib import Path
import subprocess
import tempfile
import unittest


DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define __force
#define GFP_KERNEL 0
#define U64_MAX UINT64_MAX
#define ALIGN(x, a) (((x) + ((a) - 1ULL)) & ~((a) - 1ULL))
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(addr) ALIGN((addr), PAGE_SIZE)
#define NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO 1
#define DRM_MODE_FB_MODIFIERS 2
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
#define NV_RS_GEM_DMABUF 2
struct drm_format_info { unsigned int num_planes, hsub, vsub; };
struct drm_mode_fb_cmd2 { u32 width, height, flags, handles[4], pitches[4], offsets[4]; u64 modifier[4]; };
struct dma_buf { size_t size; };
struct dma_buf_attachment { struct dma_buf *dmabuf; };
struct drm_gem_object { u64 size; int refs; struct dma_buf_attachment *import_attach; };
struct drm_device;
struct drm_framebuffer { struct drm_device *dev; struct drm_gem_object *obj[4]; };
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
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    int kind;
    struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
};
struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    struct { u32 window_channel_class; } caps;
    u64 modifiers[8];
};
struct drm_device { struct nv_rs_drm_device nv; };
struct drm_file { struct nv_rs_gem_object *objects[2]; };
struct drm_plane { int type; };
struct drm_crtc_state { int unused; };
struct drm_plane_state { void *crtc; struct drm_framebuffer *fb; unsigned int crtc_w, crtc_h; };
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
#define to_nv_gem(obj) ((struct nv_rs_gem_object *)(obj))
#define to_nv_fb(fb) ((struct nv_rs_drm_fb *)(fb))
#define sg_dma_len(sg) ((sg)->len)
#define for_each_sg(sgl, sg, nents, i) for ((i) = 0, (sg) = (sgl); (i) < (nents); (i)++, (sg)++)
#define drm_format_info_min_pitch(format, plane, width) (4U * (width))
#define drm_helper_mode_fill_fb_struct(dev, fb, fmt, cmd) ((void)0)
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
static void check_ex(u32 win_cls, struct nv_rs_kms_device *kms_dev,
                     unsigned int planes, unsigned int segments,
                     u64 first_len, u64 second_len, u64 size,
                     bool imported, u64 modifier, u32 pitch,
                     int register_error, int scanout_error, bool expect_staging) {
    struct drm_device dev = {
        .nv = {
            .kms_dev = kms_dev,
            .caps = { .window_channel_class = win_cls },
            .modifiers = {0, 0x0300000000000010ULL, DRM_FORMAT_MOD_INVALID},
        },
    };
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
        .width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
        .handles = {planes == 1 ? 2 : 1, 2}, .pitches = {pitch, pitch},
        .modifier = {modifier, modifier},
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    if (register_error) {
        assert(fb == ERR_PTR(register_error));
    } else {
        assert((intptr_t)fb > 0);
        assert((to_nv_fb(fb)->prime_staging_mem != NULL) == expect_staging);
        nv_rs_drm_atomic_state_t state = { .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 64, .crtc_h = 32} };
        struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY};
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
        plane.type = DRM_PLANE_TYPE_CURSOR;
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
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
    check_ex(0xc97eU, NULL, planes, segments, first_len, segments > 1 ? size : 0,
             size, imported, DRM_FORMAT_MOD_LINEAR, 256,
             register_error, scanout_error, false);
}
int main(void) {
    struct nv_rs_kms_device kms = {0};

    /* Baseline checks without staging kms_dev */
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

    /* Multi-SG total DMA size check: 4096 + 2048 < 8192 must fail registration. */
    check_ex(0xc97eU, &kms, 1, 2, 4096, 2048, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, -EINVAL, 0, false);

    /* Ada (0xc77e) without staging rejects nents=1 sysmem DMA-BUF scanout; with staging accepts both nents=1 and nents=2. */
    check_ex(0xc77eU, NULL, 1, 1, 8192, 0, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    check_ex(0xc77eU, &kms, 1, 1, 8192, 0, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);
    check_ex(0xc77eU, &kms, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);

    /* Blackwell (0xc97e) keeps nents=1 zero-copy and stages nents=2 linear (including non-64B source pitch). */
    check_ex(0xc97eU, &kms, 1, 1, 8192, 0, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, false);
    check_ex(0xc97eU, &kms, 1, 2, 4096, 4220, 8316, true, DRM_FORMAT_MOD_LINEAR, 260, 0, 0, true);

    /* Non-linear modifier or multi-plane cannot use linear staging. */
    check_ex(0xc77eU, &kms, 1, 2, 4096, 4096, 8192, true, 0x0300000000000010ULL, 256, 0, -EINVAL, false);
    check_ex(0xc77eU, &kms, 2, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);

    /* Staging failure paths fall back cleanly without leaking kms_mem. */
    kms.fail_alloc = 1;
    check_ex(0xc77eU, &kms, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    kms.fail_alloc = 0;

    kms.no_vidmem = 1;
    check_ex(0xc77eU, &kms, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    kms.no_vidmem = 0;

    kms.no_ctxdma = 1;
    check_ex(0xc77eU, &kms, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    /* Blackwell (0xc97e) does not need rm_ctxdma_handle for staging vidmem. */
    check_ex(0xc97eU, &kms, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, 0, true);
    kms.no_ctxdma = 0;

    kms.fail_ioremap = 1;
    check_ex(0xc77eU, &kms, 1, 2, 4096, 4096, 8192, true, DRM_FORMAT_MOD_LINEAR, 256, 0, -EINVAL, false);
    kms.fail_ioremap = 0;

    assert(kms.total_allocs == kms.total_frees && kms.total_allocs > 0);
}
'''


def definition(source, start, end):
    first = source.index(start)
    return source[first:source.index(end, first) + len(end)]


class ImportedFramebufferTest(unittest.TestCase):
    def test_registration_and_plane_eligibility(self):
        source = DRIVER.read_text()
        callbacks = [definition(source, "struct nv_rs_drm_fb {", "\n};"),
                     definition(source, "static void nv_rs_fb_release_staging(", "\n}"),
                     definition(source, "static bool nv_rs_fb_setup_prime_staging(", "\n}"),
                     definition(source, "static void nv_rs_fb_destroy(", "\n}"),
                     definition(source, "static struct drm_framebuffer *nv_rs_fb_create(", "\n}"),
                     definition(source, "static int nv_rs_plane_atomic_check(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join([MOCK, *callbacks, CASES]), text=True, check=True)
            subprocess.run([probe], cwd=directory, check=True)
