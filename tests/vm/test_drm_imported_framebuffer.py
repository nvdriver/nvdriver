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
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO 1
#define DRM_MODE_FB_MODIFIERS 2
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
struct drm_gem_object { u64 size; int refs; };
struct drm_framebuffer { struct drm_gem_object *obj[4]; u32 offsets[4]; };
struct scatterlist { u64 len; u64 dma_addr; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
struct nv_rs_kms_device { int dummy; };
struct nv_rs_kms_gpu_caps { u32 display_present; u32 window_channel_class; };
struct nv_rs_kms_memory { int prepared; u8 is_vidmem; u8 no_scanout; u64 vram_offset; u32 rm_ctxdma_handle; };
struct nv_rs_gem_object { struct drm_gem_object base; int kind; struct nv_rs_kms_memory *kms_mem; struct sg_table *import_sgt; struct sg_table *fbdev_sgt; };
struct nv_rs_drm_device { struct nv_rs_kms_device *kms_dev; struct nv_rs_kms_gpu_caps caps; u64 modifiers[8]; };
struct drm_device { struct nv_rs_drm_device nv; };
struct drm_file { struct nv_rs_gem_object *objects[2]; };
struct drm_plane { int type; struct drm_device *dev; };
struct drm_crtc_state { int unused; };
struct drm_plane_state { void *crtc; struct drm_framebuffer *fb; unsigned int crtc_w, crtc_h; unsigned int src_x, src_y, src_w, src_h; };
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
static struct {
    int (*prepare_scanout)(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem);
} nv_kms = { .prepare_scanout = mock_prepare_scanout };
#define to_nv_drm_dev(dev) (&(dev)->nv)
#define to_nv_gem(obj) ((struct nv_rs_gem_object *)(obj))
#define to_nv_fb(fb) ((struct nv_rs_drm_fb *)(fb))
#define sg_dma_len(sg) ((sg)->len)
#define sg_dma_address(sg) ((sg)->dma_addr)
#define drm_format_info_min_pitch(format, plane, width) (4U * (width))
#define drm_helper_mode_fill_fb_struct(dev, fb, fmt, cmd) ((void)0)
#define drm_framebuffer_init(dev, fb, funcs) 0
#define drm_atomic_get_new_plane_state(s, p) (&(s)->plane)
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc)
#define drm_atomic_helper_check_plane_state(...) 0
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *file, u32 id) {
    if (!id || id > ARRAY_SIZE(file->objects) || !file->objects[id - 1]) return NULL;
    struct drm_gem_object *obj = &file->objects[id - 1]->base;
    obj->refs++;
    return obj;
}
static void drm_gem_object_put(struct drm_gem_object *obj) { assert(obj->refs > 0); obj->refs--; }
'''
CASES = r'''
static void check(unsigned int planes, unsigned int segments, u64 first_len, u64 size,
                  bool imported, int register_error, int scanout_error) {
    struct nv_rs_kms_device kms_dev = { 0 };
    struct drm_device dev = { .nv = { .kms_dev = &kms_dev, .modifiers = {0, DRM_FORMAT_MOD_INVALID} } };
    struct drm_format_info format = { .num_planes = planes, .hsub = 1, .vsub = 1 };
    struct scatterlist sg = {.len = first_len};
    struct sg_table sgt = {.nents = segments, .sgl = &sg};
    struct nv_rs_gem_object native = {.base.size = 8192};
    struct nv_rs_gem_object buf = {.base.size = size, .kind = imported ? NV_RS_GEM_DMABUF : NV_RS_GEM_NVKMS, .import_sgt = &sgt};
    struct drm_file file = { .objects = {&native, &buf} };
    struct drm_mode_fb_cmd2 cmd = {.width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
                                   .handles = {planes == 1 ? 2 : 1, 2}, .pitches = {256, 256}};
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    if (register_error) {
        assert(fb == ERR_PTR(register_error));
    } else {
        assert((intptr_t)fb > 0);
        nv_rs_drm_atomic_state_t state = { .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 64, .crtc_h = 32} };
        struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY};
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
        plane.type = DRM_PLANE_TYPE_CURSOR;
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
        state.plane.fb = NULL;
        assert(nv_rs_plane_atomic_check(&plane, &state) == 0);
        for (unsigned int i = 0; i < planes; i++) drm_gem_object_put(fb->obj[i]);
        free(fb);
    }
    assert(!native.base.refs && !buf.base.refs);
}
int main(void) {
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
    /* PRRT_kwDOV-kH5s7FXjbf: reject DMA-only PRIME scanout during atomic_check on pre-C97E
     * (e.g. Ada 0xc77e), while accepting single-segment PRIME on C97E+ and ContextDMA on pre-C97E. */
    {
        struct drm_device dev_ada = { .nv = { .caps = { .display_present = 1, .window_channel_class = 0xc77eU } } };
        struct drm_device dev_bw  = { .nv = { .caps = { .display_present = 1, .window_channel_class = 0xc97eU } } };
        struct scatterlist sg_ok = { .len = 8192, .dma_addr = 0x100000ULL };
        struct scatterlist sg_zero = { .len = 8192, .dma_addr = 0ULL };
        struct sg_table sgt_ok = { .nents = 1, .sgl = &sg_ok };
        struct sg_table sgt_zero = { .nents = 1, .sgl = &sg_zero };
        struct nv_rs_kms_memory mem_ctx = { .is_vidmem = 1, .vram_offset = 0x20000ULL, .rm_ctxdma_handle = 0xfeed0001U };
        struct nv_rs_kms_memory mem_no_ctx = { .is_vidmem = 1, .vram_offset = 0x20000ULL, .rm_ctxdma_handle = 0U };
        struct nv_rs_kms_memory mem_sys = { .is_vidmem = 0, .vram_offset = 0ULL, .rm_ctxdma_handle = 0U };
        struct nv_rs_gem_object gem_prime = { .base.size = 8192, .kind = NV_RS_GEM_DMABUF, .import_sgt = &sgt_ok };
        struct nv_rs_gem_object gem_ctx = { .base.size = 8192, .kind = NV_RS_GEM_NVKMS, .kms_mem = &mem_ctx };
        struct nv_rs_gem_object gem_no_ctx = { .base.size = 8192, .kind = NV_RS_GEM_NVKMS, .kms_mem = &mem_no_ctx };
        struct nv_rs_gem_object gem_sys = { .base.size = 8192, .kind = NV_RS_GEM_NVKMS, .kms_mem = &mem_sys, .fbdev_sgt = &sgt_ok };
        struct nv_rs_drm_fb fb_prime = { .nv_gem = &gem_prime };
        struct nv_rs_drm_fb fb_ctx = { .nv_gem = &gem_ctx };
        struct nv_rs_drm_fb fb_no_ctx = { .nv_gem = &gem_no_ctx };
        struct nv_rs_drm_fb fb_sys = { .nv_gem = &gem_sys };
        struct drm_plane p_ada = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev_ada };
        struct drm_plane p_bw  = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev_bw };
        nv_rs_drm_atomic_state_t st = { .plane = { .crtc = &st.crtc, .crtc_w = 64, .crtc_h = 32 } };

        st.plane.fb = &fb_prime.base;
        assert(nv_rs_plane_atomic_check(&p_ada, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == 0);
        gem_prime.import_sgt = &sgt_zero;
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == -EINVAL);
        gem_prime.import_sgt = &sgt_ok;
        fb_prime.base.offsets[0] = 8U;
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == -EINVAL);
        fb_prime.base.offsets[0] = 0U;

        st.plane.fb = &fb_ctx.base;
        assert(nv_rs_plane_atomic_check(&p_ada, &st) == 0);
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == 0);
        fb_ctx.base.offsets[0] = 128U;
        assert(nv_rs_plane_atomic_check(&p_ada, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == 0);
        fb_ctx.base.offsets[0] = 256U;
        assert(nv_rs_plane_atomic_check(&p_ada, &st) == 0);
        fb_ctx.base.offsets[0] = 0U;

        st.plane.fb = &fb_no_ctx.base;
        assert(nv_rs_plane_atomic_check(&p_ada, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == 0);

        st.plane.fb = &fb_sys.base;
        assert(nv_rs_plane_atomic_check(&p_ada, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == 0);
        mem_sys.no_scanout = 1;
        assert(nv_rs_plane_atomic_check(&p_bw, &st) == -EINVAL);
    }
}
'''


def definition(source, start, end):
    first = source.index(start)
    return source[first:source.index(end, first) + len(end)]


class ImportedFramebufferTest(unittest.TestCase):
    def test_registration_and_plane_eligibility(self):
        source = DRIVER.read_text()
        callbacks = [definition(source, "struct nv_rs_drm_fb {", "\n};"),
                     definition(source, "static struct drm_framebuffer *nv_rs_fb_create(", "\n}"),
                     definition(source, "static int nv_rs_plane_atomic_check(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join([MOCK, *callbacks, CASES]), text=True, check=True)
            subprocess.run([probe], cwd=directory, check=True)
