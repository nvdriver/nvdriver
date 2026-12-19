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
#define NV_RS_KMS_MAX_HEADS 4U
struct list_head { struct list_head *next, *prev; };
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
struct nv_rs_kms_memory { unsigned char is_vidmem; unsigned char no_scanout; u64 vram_offset; u32 rm_ctxdma_handle; int prepared; };
struct nv_rs_gem_object {
    struct drm_gem_object base;
    int kind;
    struct sg_table *import_sgt;
    struct sg_table *fbdev_sgt;
    struct nv_rs_kms_memory *kms_mem;
};
struct nv_rs_kms_gpu_caps { unsigned char display_present; u32 window_channel_class; };
struct nv_rs_drm_device { struct nv_rs_kms_device *kms_dev; u64 modifiers[8]; struct nv_rs_kms_gpu_caps caps; };
struct drm_device { struct nv_rs_drm_device nv; };
struct drm_file { struct nv_rs_gem_object *objects[2]; };
struct drm_plane { struct drm_device *dev; int type; };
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
    /* Hardware class-aware ISO0 encodability checks:
     * C57E..C87E requires a ctxdma handle (single-segment PRIME DMA-BUF rejected on primary);
     * C97E+ accepts single-segment PRIME DMA-BUF when DMA address is nonzero. */
    {
        struct nv_rs_kms_device kms_c57e = { 0 };
        struct nv_rs_kms_device kms_c97e = { 0 };
        struct drm_device dev_c57e = {
            .nv.kms_dev = &kms_c57e,
            .nv.modifiers = {0, DRM_FORMAT_MOD_INVALID},
            .nv.caps = {.display_present = 1, .window_channel_class = 0xc57eU},
        };
        struct drm_device dev_c97e = {
            .nv.kms_dev = &kms_c97e,
            .nv.modifiers = {0, DRM_FORMAT_MOD_INVALID},
            .nv.caps = {.display_present = 1, .window_channel_class = 0xc97eU},
        };
        struct drm_format_info fmt = { .num_planes = 1, .hsub = 1, .vsub = 1 };
        struct scatterlist sg_ok = { .len = 8192, .dma_addr = 0x100000ULL };
        struct scatterlist sg_zero = { .len = 8192, .dma_addr = 0ULL };
        struct sg_table sgt_ok = { .nents = 1, .sgl = &sg_ok };
        struct sg_table sgt_zero = { .nents = 1, .sgl = &sg_zero };
        struct nv_rs_kms_memory mem_ok = { .is_vidmem = 1, .vram_offset = 0x10000ULL, .rm_ctxdma_handle = 0xfeed0001U };
        struct nv_rs_kms_memory mem_zero = { .is_vidmem = 0, .vram_offset = 0ULL, .rm_ctxdma_handle = 0U };
        struct nv_rs_kms_memory mem_vram_zero = { .is_vidmem = 1, .vram_offset = 0ULL, .rm_ctxdma_handle = 0xfeed0002U };
        struct nv_rs_gem_object prime_ok = { .base.size = 8192, .kind = NV_RS_GEM_DMABUF, .import_sgt = &sgt_ok };
        struct nv_rs_gem_object prime_zero = { .base.size = 8192, .kind = NV_RS_GEM_DMABUF, .import_sgt = &sgt_zero };
        struct nv_rs_gem_object native_ok = { .base.size = 8192, .kms_mem = &mem_ok };
        struct nv_rs_gem_object native_zero = { .base.size = 8192, .kms_mem = &mem_zero };
        struct drm_file f_prime = { .objects = {&prime_ok, &prime_zero} };
        struct drm_file f_native = { .objects = {&native_ok, &native_zero} };
        struct drm_mode_fb_cmd2 cmd1 = { .width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
                                         .handles = {1}, .pitches = {256} };
        struct drm_mode_fb_cmd2 cmd2 = { .width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
                                         .handles = {2}, .pitches = {256} };
        struct drm_framebuffer *fb_prime_ok = nv_rs_fb_create(&dev_c57e, &f_prime, &fmt, &cmd1);
        struct drm_framebuffer *fb_prime_zero = nv_rs_fb_create(&dev_c97e, &f_prime, &fmt, &cmd2);
        struct drm_framebuffer *fb_native_ok = nv_rs_fb_create(&dev_c57e, &f_native, &fmt, &cmd1);
        struct drm_framebuffer *fb_native_zero = nv_rs_fb_create(&dev_c57e, &f_native, &fmt, &cmd2);
        struct drm_plane p_c57e = { .dev = &dev_c57e, .type = DRM_PLANE_TYPE_PRIMARY };
        struct drm_plane p_c97e = { .dev = &dev_c97e, .type = DRM_PLANE_TYPE_PRIMARY };
        nv_rs_drm_atomic_state_t st = { .plane = {.crtc = &st.crtc, .crtc_w = 64, .crtc_h = 32} };

        assert((intptr_t)fb_prime_ok > 0 && (intptr_t)fb_prime_zero > 0);
        assert((intptr_t)fb_native_ok > 0 && (intptr_t)fb_native_zero > 0);

        st.plane.fb = fb_prime_ok;
        assert(nv_rs_plane_atomic_check(&p_c57e, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == 0);
        st.plane.fb = fb_prime_zero;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        /* C97E rejects unmapped non-vidmem and zero-offset VRAM, but accepts mapped single-segment fbdev_sgt! */
        st.plane.fb = fb_native_zero;
        assert(nv_rs_plane_atomic_check(&p_c57e, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        native_zero.fbdev_sgt = &sgt_ok;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == 0);
        native_zero.fbdev_sgt = &sgt_zero;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        native_zero.fbdev_sgt = &sgt_ok;
        mem_zero.no_scanout = 1;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        mem_zero.no_scanout = 0;
        native_zero.fbdev_sgt = NULL;
        st.plane.fb = fb_native_ok;
        assert(nv_rs_plane_atomic_check(&p_c57e, &st) == 0);
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == 0);
        native_ok.kms_mem = &mem_vram_zero;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        native_ok.kms_mem = &mem_ok;
        /* PRRT_kwDOV-kH5s7FXXz5: reject unrepresentable plane offsets at atomic_check! */
        fb_native_ok->offsets[0] = 128U;
        assert(nv_rs_plane_atomic_check(&p_c57e, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == 0);
        fb_native_ok->offsets[0] = 256U;
        assert(nv_rs_plane_atomic_check(&p_c57e, &st) == 0);
        fb_native_ok->offsets[0] = 8U;
        assert(nv_rs_plane_atomic_check(&p_c57e, &st) == -EINVAL);
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        fb_native_ok->offsets[0] = 16U;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == 0);
        fb_native_ok->offsets[0] = 0U;
        st.plane.fb = fb_prime_ok;
        fb_prime_ok->offsets[0] = 8U;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == -EINVAL);
        fb_prime_ok->offsets[0] = 16U;
        assert(nv_rs_plane_atomic_check(&p_c97e, &st) == 0);
        fb_prime_ok->offsets[0] = 0U;

        drm_gem_object_put(fb_prime_ok->obj[0]); free(fb_prime_ok);
        drm_gem_object_put(fb_prime_zero->obj[0]); free(fb_prime_zero);
        drm_gem_object_put(fb_native_ok->obj[0]); free(fb_native_ok);
        drm_gem_object_put(fb_native_zero->obj[0]); free(fb_native_zero);
    }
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
}
'''


def definition(source, start, end):
    first = source.index(start)
    return source[first:source.index(end, first) + len(end)]


class ImportedFramebufferTest(unittest.TestCase):
    def test_registration_and_plane_eligibility(self):
        source = DRIVER.read_text()
        callbacks = [definition(source, "struct nv_rs_drm_fb_retire_slot {", "\n};"),
                     definition(source, "struct nv_rs_drm_fb {", "\n};"),
                     definition(source, "static struct drm_framebuffer *nv_rs_fb_create(", "\n}"),
                     definition(source, "static int nv_rs_plane_atomic_check(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join([MOCK, *callbacks, CASES]), text=True, check=True)
            subprocess.run([probe], cwd=directory, check=True)

    def test_crtc_retains_scanout_fb_on_disable_failure(self):
        source = DRIVER.read_text()
        retire_vblanks_def = next(
            line for line in source.splitlines()
            if line.startswith("#define NV_RS_FB_RETIRE_VBLANKS ")
        )
        extracted = [
            definition(source, "struct nv_rs_drm_fb_retire_slot {", "\n};"),
            definition(source, "struct nv_rs_drm_fb {", "\n};"),
            definition(source, "struct nv_rs_drm_crtc {", "\n};"),
            retire_vblanks_def,
            definition(source, "static void nv_rs_crtc_swap_hw_fb(", "\n}"),
            definition(source, "static void nv_rs_crtc_retain_one_fb_locked(", "\n}"),
            definition(source, "static void nv_rs_crtc_retain_quiesce_fbs(", "\n}"),
            definition(source, "static void nv_rs_crtc_release_quiesce_fbs(", "\n}"),
            definition(source, "static void nv_rs_crtc_enqueue_retiring_list_locked(", "\n}"),
            definition(source, "static void nv_rs_crtc_schedule_retire_quiesce_fbs(", "\n}"),
            definition(source, "static void nv_rs_crtc_arm_retiring_vblanks(", "\n}"),
            definition(source, "static void nv_rs_crtc_disarm_retiring_vblanks(", "\n}"),
            definition(source, "static void nv_rs_crtc_retire_work_fn(", "\n}"),
            definition(source, "static void nv_rs_crtc_vblank_notify_retire(", "\n}"),
            definition(source, "static void nv_rs_crtc_atomic_enable(", "\n}"),
            definition(source, "static int nv_rs_drm_commit_head_retry(", "\n}"),
            definition(source, "static void nv_rs_drm_transfer_fb_backing_to_kms(", "\n}"),
            definition(source, "static void nv_rs_drm_drain_pending_quiesce_fbs(", "\n}"),
            definition(source, "static void nv_rs_crtc_atomic_disable(", "\n}"),
            definition(source, "static void nv_rs_crtc_atomic_flush(", "\n}"),
            definition(source, "static void nv_rs_crtc_destroy(", "\n}"),
        ]
        harness = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef int32_t s32;
typedef int64_t s64;
typedef uint8_t u8;
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_MAX_CONNECTORS 4U
#define NV_RS_GEM_DMABUF 1
#define DRM_FORMAT_MOD_INVALID UINT64_MAX
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define pr_warn_ratelimited(...) ((void)0)
#define usleep_range(a, b) ((void)(a), (void)(b))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline bool list_empty(const struct list_head *l) { return l->next == l; }
static inline void list_add_tail(struct list_head *n, struct list_head *head) {
    struct list_head *prev = head->prev;
    prev->next = n; n->prev = prev; n->next = head; head->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
}
static inline void list_del_init(struct list_head *e) { list_del(e); INIT_LIST_HEAD(e); }
#define list_first_entry(ptr, type, member) container_of((ptr)->next, type, member)
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member), \
         n = container_of(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, __typeof__(*n), member))

struct mutex { int locked; int destroyed; };
typedef int spinlock_t;
struct work_struct { void (*fn)(struct work_struct *); bool pending; };
static int mock_wq_obj;
static int *nv_rs_fence_wq = &mock_wq_obj;
static inline void mutex_lock(struct mutex *m) { assert(!m->destroyed && !m->locked); m->locked = 1; }
static inline void mutex_unlock(struct mutex *m) { assert(!m->destroyed && m->locked); m->locked = 0; }
static inline void mutex_destroy(struct mutex *m) { assert(!m->destroyed && !m->locked); m->destroyed = 1; }
static inline bool queue_work(int *wq, struct work_struct *w) {
    (void)wq;
    if (w->pending) return false;
    w->pending = true;
    return true;
}

struct drm_format_info { u32 format; };
struct drm_gem_object { int refs; };
struct drm_framebuffer {
    struct { u32 id; } base;
    int refs;
    u32 width, height;
    u32 pitches[4], offsets[4];
    u64 modifier;
    const struct drm_format_info *format;
    struct drm_gem_object *obj[4];
};
struct scatterlist { u64 dma_addr; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
struct nv_rs_kms_memory { u64 handle_id; u8 is_vidmem; };
struct device { int dummy; };
struct pci_dev { struct device dev; };
#define DMA_TO_DEVICE 1
static inline void dma_sync_sgtable_for_device(struct device *dev, struct sg_table *sgt, int dir) {
    (void)dev; (void)sgt; (void)dir;
}
struct nv_rs_kms_prime_pin { int dummy; };
struct nv_rs_gem_object {
    struct drm_gem_object base;
    int kind;
    struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
    struct sg_table *fbdev_sgt;
    struct nv_rs_kms_prime_pin *prime_pin;
};
#define sg_dma_address(sg) ((sg)->dma_addr)

struct drm_display_mode {
    int clock;
    u32 hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal;
    u32 flags;
};
struct drm_pending_vblank_event { int dummy; };
struct drm_crtc_state {
    bool active;
    bool async_flip;
    struct drm_display_mode adjusted_mode;
    struct drm_pending_vblank_event *event;
};
struct drm_plane_state {
    struct drm_framebuffer *fb;
    bool visible;
    s32 crtc_x, crtc_y;
    u32 crtc_w, crtc_h;
    u32 src_x, src_y, src_w, src_h;
};
struct drm_plane {
    struct drm_plane_state *state;
};
struct drm_device;
struct drm_crtc {
    struct drm_device *dev;
    struct drm_plane *primary;
    struct drm_plane *cursor;
    struct drm_crtc_state *state;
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
    u32 head, enable, dpy_id, connector_type, sor_index;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset;
    u32 src_x, src_y, src_w, src_h;
    u64 fb_modifier, primary_dma_addr, hw_vblank_seq;
    u64 primary_submit_seq, cursor_submit_seq;
    u8 tearing, primary_submitted, cursor_submitted, virtual_scanout;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem, *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
};
struct nv_rs_kms_device { int dummy; };
typedef struct {
    struct drm_crtc_state *old_crtc_state;
    struct drm_crtc_state *new_crtc_state;
    struct drm_plane *primary_plane;
    struct drm_plane_state *old_primary_state;
    struct drm_plane *cursor_plane;
    struct drm_plane_state *old_cursor_state;
} nv_rs_drm_atomic_state_t;

struct nv_rs_drm_device;
struct drm_device {
    struct nv_rs_drm_device *nv;
    int event_lock;
    int refs;
};

static int vblank_refs = 0;
static struct drm_crtc *vblank_slots[4];
static bool mock_vblank_enabled_slot[4];
static int vblank_refs_slot[4];
static int vblank_slot_for(struct drm_crtc *crtc) {
    assert(crtc != NULL);
    for (int i = 0; i < 4; i++) {
        if (vblank_slots[i] == crtc)
            return i;
        if (vblank_slots[i] == NULL) {
            vblank_slots[i] = crtc;
            return i;
        }
    }
    assert(0);
    return 0;
}
static int vblank_refs_for(struct drm_crtc *crtc) {
    return vblank_refs_slot[vblank_slot_for(crtc)];
}
static u64 mock_hw_vblank_seq = 100ULL;
static u64 mock_next_submit_seq[2] = { 1ULL, 1ULL };
static bool mock_plane_latched[2] = { true, true };
static u64 mock_latched_seq_limit[2] = { UINT64_MAX, UINT64_MAX };
static int mock_latch_checks[2] = { 0, 0 };
static int crtc_cleanup_calls = 0;
static int commit_calls = 0;
static u32 last_commit_enable = 0xffffffffU;
static int mock_commit_rc = 0;
static u8 mock_commit_primary_submitted = 1U;
static u8 mock_commit_cursor_submitted = 0U;
static int retain_backing_calls = 0;
static struct nv_rs_kms_prime_pin *last_retained_prime = NULL;
static struct sg_table *last_retained_fbdev_sgt = NULL;
static struct device *last_retained_dma_dev = NULL;
enum { OP_TRANSFER = 1, OP_FB_PUT = 2 };
static int op_log[16];
static int op_log_len = 0;
static struct drm_framebuffer *tracked_prime_fb = NULL;

static void drm_dev_get(struct drm_device *d) { assert(d && d->refs > 0); d->refs++; }
static void drm_dev_put(struct drm_device *d) { assert(d && d->refs > 0); d->refs--; }
static void drm_framebuffer_get(struct drm_framebuffer *fb) {
    assert(fb && fb->refs > 0);
    fb->refs++;
}
static void drm_framebuffer_put(struct drm_framebuffer *fb) {
    assert(fb && fb->refs > 0);
    if (fb == tracked_prime_fb && op_log_len < 16)
        op_log[op_log_len++] = OP_FB_PUT;
    fb->refs--;
}
static void drm_crtc_vblank_on(struct drm_crtc *crtc) {
    mock_vblank_enabled_slot[vblank_slot_for(crtc)] = true;
}
static void drm_crtc_vblank_off(struct drm_crtc *crtc) {
    mock_vblank_enabled_slot[vblank_slot_for(crtc)] = false;
}
static void drm_crtc_cleanup(struct drm_crtc *crtc) { (void)crtc; crtc_cleanup_calls++; }
static int drm_crtc_vblank_get(struct drm_crtc *crtc) {
    int slot = vblank_slot_for(crtc);
    if (!mock_vblank_enabled_slot[slot]) return -EINVAL;
    vblank_refs_slot[slot]++;
    vblank_refs++;
    return 0;
}
static void drm_crtc_vblank_put(struct drm_crtc *crtc) {
    int slot = vblank_slot_for(crtc);
    assert(vblank_refs_slot[slot] > 0 && vblank_refs > 0);
    vblank_refs_slot[slot]--;
    vblank_refs--;
}
static void drm_crtc_arm_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e) {
    (void)crtc; (void)e;
}
static void drm_crtc_send_vblank_event(struct drm_crtc *crtc, struct drm_pending_vblank_event *e) {
    (void)crtc; (void)e;
}
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0UL)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
#define WRITE_ONCE(x, val) ((x) = (val))

static struct drm_crtc_state *drm_atomic_get_new_crtc_state(nv_rs_drm_atomic_state_t *s, struct drm_crtc *c) {
    (void)c; return s ? s->new_crtc_state : NULL;
}

static void nv_rs_fill_commit_audio_eld(struct nv_rs_drm_connector *nv_conn,
                                        struct nv_rs_kms_head_commit *commit) {
    (void)nv_conn; (void)commit;
}

static bool mock_commit_virtual_scanout = false;
static bool mock_commit_timeout_sets_submit_seq = false;

static int mock_commit_head(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_commit *c) {
    (void)dev;
    commit_calls++;
    last_commit_enable = c->enable;
    c->primary_submitted = 0U;
    c->cursor_submitted = 0U;
    c->virtual_scanout = mock_commit_virtual_scanout ? 1U : 0U;
    c->hw_vblank_seq = 0ULL;
    c->primary_submit_seq = 0ULL;
    c->cursor_submit_seq = 0ULL;
    if (mock_commit_rc == 0 && c->enable) {
        if ((c->primary_mem || c->primary_dma_addr != 0ULL) &&
            c->fb_width > 0U && c->fb_height > 0U) {
            c->primary_submitted = mock_commit_primary_submitted;
            if (c->primary_submitted && !mock_commit_virtual_scanout)
                c->primary_submit_seq = mock_next_submit_seq[0]++;
        }
        c->cursor_submitted = 1U;
        if (!mock_commit_virtual_scanout)
            c->cursor_submit_seq = mock_next_submit_seq[1]++;
        c->hw_vblank_seq = mock_hw_vblank_seq;
    } else if (mock_commit_rc == -ETIMEDOUT && c->enable && c->tearing) {
        if ((c->primary_mem || c->primary_dma_addr != 0ULL) &&
            c->fb_width > 0U && c->fb_height > 0U) {
            c->primary_submitted = mock_commit_primary_submitted;
            if (c->primary_submitted && mock_commit_timeout_sets_submit_seq)
                c->primary_submit_seq = mock_next_submit_seq[0]++;
        }
        c->cursor_submitted = mock_commit_cursor_submitted;
        if (c->cursor_submitted && mock_commit_timeout_sets_submit_seq)
            c->cursor_submit_seq = mock_next_submit_seq[1]++;
        if (mock_commit_timeout_sets_submit_seq)
            c->hw_vblank_seq = mock_hw_vblank_seq;
    }
    return mock_commit_rc;
}
static bool mock_scanout_replacement_latched(struct nv_rs_kms_device *dev,
                                             u32 head, u32 plane_kind,
                                             u64 submit_seq) {
    (void)dev;
    (void)head;
    assert(plane_kind < 2U);
    mock_latch_checks[plane_kind]++;
    if (submit_seq == 0ULL)
        return true;
    return mock_plane_latched[plane_kind] && submit_seq <= mock_latched_seq_limit[plane_kind];
}
static void mock_retain_scanout_backing(struct nv_rs_kms_device *dev,
                                        u32 head,
                                        struct nv_rs_kms_memory *mem,
                                        struct nv_rs_kms_prime_pin *prime,
                                        struct sg_table **dma_sgt_io,
                                        struct device *dma_dev) {
    (void)dev;
    (void)head;
    (void)mem;
    retain_backing_calls++;
    if (dma_sgt_io && *dma_sgt_io) {
        if (tracked_prime_fb) {
            /* fbdev_sgt backing transfer MUST occur while the FB still holds a live ref. */
            assert(tracked_prime_fb->refs > 0);
            if (op_log_len < 16)
                op_log[op_log_len++] = OP_TRANSFER;
        }
        last_retained_fbdev_sgt = *dma_sgt_io;
        last_retained_dma_dev = dma_dev;
        *dma_sgt_io = NULL;
    }
    if (prime) {
        if (tracked_prime_fb) {
            /* PRIME backing transfer MUST occur while the FB still holds a live ref. */
            assert(tracked_prime_fb->refs > 0);
            if (op_log_len < 16)
                op_log[op_log_len++] = OP_TRANSFER;
        }
        last_retained_prime = prime;
    }
}
static struct {
    int (*commit_head)(struct nv_rs_kms_device *, struct nv_rs_kms_head_commit *);
    bool (*scanout_replacement_latched)(struct nv_rs_kms_device *, u32, u32, u64);
    void (*retain_scanout_backing)(struct nv_rs_kms_device *, u32,
                                   struct nv_rs_kms_memory *,
                                   struct nv_rs_kms_prime_pin *, struct sg_table **,
                                   struct device *);
} nv_kms = {
    .commit_head = mock_commit_head,
    .scanout_replacement_latched = mock_scanout_replacement_latched,
    .retain_scanout_backing = mock_retain_scanout_backing,
};

''' + extracted[0] + "\n" + extracted[1] + "\n" + extracted[2] + r'''

struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    struct pci_dev *pdev;
    u32 num_heads;
    u32 num_connectors;
    bool mode_config_inited;
    struct nv_rs_drm_crtc crtcs[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_drm_connector connectors[NV_RS_KMS_MAX_CONNECTORS];
};

static inline struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *dev) { return dev->nv; }
static inline struct nv_rs_drm_crtc *to_nv_crtc(struct drm_crtc *crtc) {
    return (struct nv_rs_drm_crtc *)crtc;
}
static inline struct nv_rs_drm_fb *to_nv_fb(struct drm_framebuffer *fb) {
    return (struct nv_rs_drm_fb *)fb;
}
static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *obj) {
    return container_of(obj, struct nv_rs_gem_object, base);
}

''' + "\n".join(extracted[3:]) + r'''

int main(void) {
    struct nv_rs_kms_device kms_dev = {0};
    struct nv_rs_drm_device nv_dev;
    struct drm_device dev = { .nv = &nv_dev, .refs = 1 };
    struct drm_format_info fmt = { .format = 0x34325258U };
    struct nv_rs_kms_memory mem1 = { .handle_id = 1ULL }, mem2 = { .handle_id = 2ULL }, mem3 = { .handle_id = 3ULL }, mem4 = { .handle_id = 4ULL };
    struct nv_rs_kms_memory cur_mem1 = { .handle_id = 11ULL }, cur_mem2 = { .handle_id = 12ULL };
    struct nv_rs_kms_prime_pin prime1 = { .dummy = 1 };
    struct scatterlist prime_sg = { .dma_addr = 0x300000ULL };
    struct sg_table prime_sgt = { .nents = 1U, .sgl = &prime_sg };
    struct nv_rs_gem_object gem1 = { .kms_mem = &mem1 }, gem2 = { .kms_mem = &mem2 }, gem3 = { .kms_mem = &mem3 }, gem4 = { .kms_mem = &mem4 };
    struct nv_rs_gem_object cur_gem1 = { .kms_mem = &cur_mem1 }, cur_gem2 = { .kms_mem = &cur_mem2 };
    struct nv_rs_gem_object gem_prime = { .kind = NV_RS_GEM_DMABUF, .import_sgt = &prime_sgt, .prime_pin = &prime1 };
    struct nv_rs_drm_fb fb1, fb2, fb3, fb4, fb_prime, cur_fb, cur_fb2;
    struct drm_plane_state old_ps, new_ps, old_cs, new_cs;
    struct drm_plane primary = { .state = &new_ps }, cursor = { .state = &new_cs };
    struct drm_crtc_state old_crtc_st, new_crtc_st;
    nv_rs_drm_atomic_state_t st;

    memset(&nv_dev, 0, sizeof(nv_dev));
    nv_dev.kms_dev = &kms_dev;
    nv_dev.num_heads = 1U;
    nv_dev.mode_config_inited = true;
    nv_dev.crtcs[0].base.dev = &dev;
    nv_dev.crtcs[0].base.primary = &primary;
    nv_dev.crtcs[0].base.cursor = &cursor;
    nv_dev.crtcs[0].head = 0U;
    nv_dev.crtcs[0].hw_vblank_seq = mock_hw_vblank_seq;
    INIT_LIST_HEAD(&nv_dev.crtcs[0].pending_quiesce_fbs[0]);
    INIT_LIST_HEAD(&nv_dev.crtcs[0].pending_quiesce_fbs[1]);
    INIT_LIST_HEAD(&nv_dev.crtcs[0].retiring_fbs);
    nv_dev.crtcs[0].retire_work.fn = nv_rs_crtc_retire_work_fn;
    nv_dev.crtcs[0].pending_quiesce_lock_init = true;

    memset(&fb1, 0, sizeof(fb1));
    fb1.base.refs = 1; fb1.base.width = 1920; fb1.base.height = 1080; fb1.base.pitches[0] = 7680;
    fb1.base.format = &fmt; fb1.nv_gem = &gem1; fb1.base.obj[0] = &gem1.base;
    memset(&fb2, 0, sizeof(fb2));
    fb2.base.refs = 1; fb2.base.width = 1920; fb2.base.height = 1080; fb2.base.pitches[0] = 7680;
    fb2.base.format = &fmt; fb2.nv_gem = &gem2; fb2.base.obj[0] = &gem2.base;
    memset(&fb3, 0, sizeof(fb3));
    fb3.base.refs = 1; fb3.base.width = 1920; fb3.base.height = 1080; fb3.base.pitches[0] = 7680;
    fb3.base.format = &fmt; fb3.nv_gem = &gem3; fb3.base.obj[0] = &gem3.base;
    memset(&fb4, 0, sizeof(fb4));
    fb4.base.refs = 1; fb4.base.width = 1920; fb4.base.height = 1080; fb4.base.pitches[0] = 7680;
    fb4.base.format = &fmt; fb4.nv_gem = &gem4; fb4.base.obj[0] = &gem4.base;
    memset(&fb_prime, 0, sizeof(fb_prime));
    fb_prime.base.refs = 1; fb_prime.base.width = 1920; fb_prime.base.height = 1080; fb_prime.base.pitches[0] = 7680;
    fb_prime.base.format = &fmt; fb_prime.nv_gem = &gem_prime; fb_prime.base.obj[0] = &gem_prime.base;
    memset(&cur_fb, 0, sizeof(cur_fb));
    cur_fb.base.refs = 1; cur_fb.base.width = 64; cur_fb.base.height = 64; cur_fb.base.format = &fmt;
    cur_fb.nv_gem = &cur_gem1; cur_fb.base.obj[0] = &cur_gem1.base;
    memset(&cur_fb2, 0, sizeof(cur_fb2));
    cur_fb2.base.refs = 1; cur_fb2.base.width = 64; cur_fb2.base.height = 64; cur_fb2.base.format = &fmt;
    cur_fb2.nv_gem = &cur_gem2; cur_fb2.base.obj[0] = &cur_gem2.base;

    /* 1. Establish active hardware scanout (fb1 + cur_fb), then disable fails with -EBUSY (3 retries):
     * hw primary & cursor FBs stay pinned! */
    memset(&old_ps, 0, sizeof(old_ps));
    memset(&new_ps, 0, sizeof(new_ps));
    memset(&old_cs, 0, sizeof(old_cs));
    memset(&new_cs, 0, sizeof(new_cs));
    memset(&old_crtc_st, 0, sizeof(old_crtc_st));
    memset(&new_crtc_st, 0, sizeof(new_crtc_st));
    memset(&st, 0, sizeof(st));
    st.old_crtc_state = &old_crtc_st; st.new_crtc_state = &new_crtc_st;
    st.primary_plane = &primary; st.old_primary_state = &old_ps;
    st.cursor_plane = &cursor;   st.old_cursor_state = &old_cs;
    new_crtc_st.active = true;
    new_ps.fb = &fb1.base;
    new_cs.fb = &cur_fb.base; new_cs.visible = true;
    mock_commit_rc = 0;
    mock_commit_primary_submitted = 1U;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(nv_dev.crtcs[0].hw_primary_fb == &fb1.base && nv_dev.crtcs[0].hw_cursor_fb == &cur_fb.base);
    assert(fb1.base.refs == 2 && cur_fb.base.refs == 2); /* caller + hw_fb */

    old_ps.fb = &fb1.base; new_ps.fb = NULL;
    old_cs.fb = &cur_fb.base; new_cs.fb = NULL; new_cs.visible = false;
    mock_commit_rc = -EBUSY;
    commit_calls = 0;
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(commit_calls == 3 && last_commit_enable == 0U);
    assert(fb1.retire[0][0].retained && !list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
    assert(cur_fb.retire[0][1].retained && !list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[1]));
    assert(fb1.base.refs == 3 && cur_fb.base.refs == 3); /* caller + hw_fb + pending_quiesce */
    drm_framebuffer_put(&fb1.base);
    drm_framebuffer_put(&cur_fb.base);
    assert(fb1.base.refs == 2 && cur_fb.base.refs == 2);

    /* 2a. Active flush with NO primary surface (!new_ps.fb) MUST NOT release retained fb1! */
    new_crtc_st.active = true;
    new_ps.fb = NULL;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 2);

    /* 2b. Active flush where KMS returns 0 WITHOUT submitting ISO0 (primary_submitted == 0)
     * MUST NOT schedule retirement of retained fb1 or change hw_primary_fb! */
    new_ps.fb = &fb2.base;
    mock_commit_rc = 0;
    mock_commit_primary_submitted = 0U;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 2 && nv_dev.crtcs[0].hw_primary_fb == &fb1.base);
    mock_commit_primary_submitted = 1U;

    /* 3. PRRT_kwDOV-kH5s7EtuCX: Repeated pre-submission failed flips (-EIO, primary_submitted=0)
     * MUST NOT accumulate pins on rejected DRM plane-state FBs (fb2, fb3); fb1 stays the sole
     * pinned hardware candidate! */
    old_crtc_st.active = true;
    old_ps.fb = &fb2.base;
    new_ps.fb = &fb3.base;
    old_cs.fb = NULL;
    commit_calls = 0;
    mock_commit_rc = -EIO;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(commit_calls == 1);
    assert(fb1.retire[0][0].retained && !fb2.retire[0][0].retained && !fb3.retire[0][0].retained);
    assert(fb1.base.refs == 2 && fb2.base.refs == 1 && fb3.base.refs == 1);
    /* Another pre-submission failure (fb3 -> fb4) still pins NEITHER fb3 NOR fb4! */
    old_ps.fb = &fb3.base;
    new_ps.fb = &fb4.base;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.retire[0][0].retained && !fb2.retire[0][0].retained &&
           !fb3.retire[0][0].retained && !fb4.retire[0][0].retained);
    assert(fb1.base.refs == 2 && fb2.base.refs == 1 && fb3.base.refs == 1 && fb4.base.refs == 1);

    /* 4. Off->on recovery commit (rc == 0, primary_submitted == 1) in production commit-tail
     * order (atomic_enable before atomic_flush) arms retirement directly on flush and defers
     * releasing fb1 & cur_fb until a real hardware vblank after submission (synthetic timer ticks
     * MUST NOT retire)! */
    old_crtc_st.active = false;
    new_ps.fb = &fb2.base;
    new_cs.fb = NULL;
    mock_commit_rc = 0;
    drm_crtc_vblank_off(&nv_dev.crtcs[0].base);
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
    assert(!list_empty(&nv_dev.crtcs[0].retiring_fbs));
    assert(nv_dev.crtcs[0].hw_primary_fb == &fb2.base && nv_dev.crtcs[0].hw_cursor_fb == NULL);
    assert(fb1.base.refs == 1 && fb2.base.refs == 2); /* fb2: caller + hw_primary_fb */
    assert(vblank_refs == 1 || vblank_refs == 2); /* fb1 (and cur_fb if still queued) */
    /* Synthetic timer vblank ticks MUST NOT retire! */
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], false, mock_hw_vblank_seq + 2ULL);
    assert(!nv_dev.crtcs[0].retire_work.pending && fb1.base.refs == 1);
    /* Real HW callback at current (pre-next) sequence MUST NOT retire yet. */
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    assert(!nv_dev.crtcs[0].retire_work.pending && fb1.base.refs == 1);
    /* First post-submission HW vblank (+1) MUST NOT retire yet! */
    mock_hw_vblank_seq++;
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    assert(!nv_dev.crtcs[0].retire_work.pending && fb1.base.refs == 1);
    /* Second post-submission HW vblank (+2) retires fb1 cleanly! */
    mock_hw_vblank_seq++;
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    assert(nv_dev.crtcs[0].retire_work.pending);
    nv_dev.crtcs[0].retire_work.pending = false;
    nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
    assert(list_empty(&nv_dev.crtcs[0].retiring_fbs));
    assert(fb1.base.refs == 0 && cur_fb.base.refs == 0 && fb2.base.refs == 2 && vblank_refs == 0 && dev.refs == 1);
    /* Cleanly disable so hw_primary_fb drops its ref to fb2 -> refs == 1. */
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(nv_dev.crtcs[0].hw_primary_fb == NULL && fb2.base.refs == 1);

    /* 4b. Flush-then-enable rearming: an entry queued while vblank is still disabled is armed
     * when nv_rs_crtc_atomic_enable() subsequently turns vblank on. */
    fb1.base.refs = 1;
    fb2.base.refs = 1;
    new_ps.fb = &fb1.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_crtc_st.active = true;
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    old_cs.fb = NULL;
    mock_commit_rc = -EIO;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 3);
    old_crtc_st.active = false;
    mock_commit_rc = 0;
    drm_crtc_vblank_off(&nv_dev.crtcs[0].base);
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
    assert(!list_empty(&nv_dev.crtcs[0].retiring_fbs) && vblank_refs == 0);
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    assert(vblank_refs == 1);
    mock_hw_vblank_seq += 2ULL;
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    assert(nv_dev.crtcs[0].retire_work.pending);
    nv_dev.crtcs[0].retire_work.pending = false;
    nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
    assert(list_empty(&nv_dev.crtcs[0].retiring_fbs));
    assert(fb1.base.refs == 1 && vblank_refs == 0 && dev.refs == 1);
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(fb2.base.refs == 1);

    /* 4c. PRRT_kwDOV-kH5s7E23cY: a primary or cursor FB already queued on retiring_fbs with
     * deadline N+2 that departs again on a later successful commit at N+1 MUST raise its
     * deadline to N+3 (staying pinned at N+2 and retiring only at N+3). */
    {
        u64 seq_n;

        nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        fb3.base.refs = 1;
        cur_fb.base.refs = 1;
        cur_fb2.base.refs = 1;
        new_ps.fb = &fb1.base;
        new_cs.fb = &cur_fb.base;
        new_cs.visible = true;
        mock_commit_rc = 0;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb1.base && fb1.base.refs == 2);
        assert(nv_dev.crtcs[0].hw_cursor_fb == &cur_fb.base && cur_fb.base.refs == 2);

        /* Failed commit retains fb1 (primary) and cur_fb (cursor). */
        old_crtc_st.active = true;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb1.base;
        old_cs.fb = &cur_fb.base;
        new_cs.fb = &cur_fb.base;
        mock_commit_rc = -EIO;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(fb1.retire[0][0].retained && cur_fb.retire[0][1].retained);
        assert(fb1.base.refs == 3 && cur_fb.base.refs == 3);

        /* Commit at seq N keeps fb1/cur_fb active and moves both onto retiring_fbs (deadline N+2). */
        seq_n = mock_hw_vblank_seq;
        mock_commit_rc = 0;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(fb1.retire[0][0].queued && fb1.retire[0][0].retire_vblank == seq_n + 2ULL);
        assert(cur_fb.retire[0][1].queued && cur_fb.retire[0][1].retire_vblank == seq_n + 2ULL);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb1.base && nv_dev.crtcs[0].hw_cursor_fb == &cur_fb.base);

        /* At seq N+1, commit replaces fb1->fb2 and cur_fb->cur_fb2: both departing FBs MUST
         * raise their queued retirement deadlines from N+2 to N+3! */
        mock_hw_vblank_seq = seq_n + 1ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(!nv_dev.crtcs[0].retire_work.pending);
        new_ps.fb = &fb2.base;
        new_cs.fb = &cur_fb2.base;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(fb1.retire[0][0].queued && fb1.retire[0][0].retire_vblank == seq_n + 3ULL);
        assert(cur_fb.retire[0][1].queued && cur_fb.retire[0][1].retire_vblank == seq_n + 3ULL);
        assert(fb1.base.refs == 2 && cur_fb.base.refs == 2); /* caller + retiring_fbs */

        /* Vblank N+2 MUST NOT retire either departing FB yet! */
        mock_hw_vblank_seq = seq_n + 2ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(!nv_dev.crtcs[0].retire_work.pending);
        drm_dev_get(&dev);
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(fb1.retire[0][0].queued && fb1.base.refs == 2);
        assert(cur_fb.retire[0][1].queued && cur_fb.base.refs == 2);

        /* Vblank N+3 retires BOTH cleanly! */
        mock_hw_vblank_seq = seq_n + 3ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs));
        assert(fb1.base.refs == 1 && cur_fb.base.refs == 1 && vblank_refs == 0);
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        assert(fb2.base.refs == 1 && cur_fb2.base.refs == 1);
        new_cs.fb = NULL;
    }

    /* 5a. Same-mode active recovery flip: A(fb1)->B(fb2) fails, then advance plane state to
     * B(fb2)->C(fb3) while CRTC stays active. fb1 stays referenced on synthetic vblank, at
     * current HW vblank seq, and on +1, then retires on +2 real HW vblank while CRTC stays active! */
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    fb1.base.refs = 1;
    fb2.base.refs = 1;
    fb3.base.refs = 1;
    new_ps.fb = &fb1.base; new_cs.fb = NULL;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_crtc_st.active = true;
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    old_cs.fb = NULL;
    new_cs.fb = NULL;
    mock_commit_rc = -EBUSY;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 3 && !fb2.retire[0][0].retained);
    drm_framebuffer_put(&fb1.base);
    assert(fb1.base.refs == 2);
    /* Advance plane state B(fb2) -> C(fb3) while CRTC & vblank stay active. */
    old_ps.fb = &fb2.base;
    new_ps.fb = &fb3.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
    assert(fb1.base.refs == 1 && vblank_refs == 1 && !list_empty(&nv_dev.crtcs[0].retiring_fbs));
    /* Synthetic vblank, current HW vblank seq, and first (+1) HW vblank MUST keep fb1 referenced. */
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], false, mock_hw_vblank_seq + 2ULL);
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    mock_hw_vblank_seq++;
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    assert(!nv_dev.crtcs[0].retire_work.pending && fb1.base.refs == 1);
    /* Second (+2) real HW vblank releases fb1 while CRTC stays active! */
    mock_hw_vblank_seq++;
    nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
    assert(nv_dev.crtcs[0].retire_work.pending);
    nv_dev.crtcs[0].retire_work.pending = false;
    nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
    assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb1.base.refs == 0 && vblank_refs == 0);
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(fb3.base.refs == 1);

    /* 5b. Separate case: confirmed synchronous disable (rc == 0) immediately drains retiring_fbs
     * without waiting for a hardware vblank. */
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    fb1.base.refs = 1;
    new_ps.fb = &fb1.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    mock_commit_rc = -EBUSY;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    drm_framebuffer_put(&fb1.base);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 2);
    old_ps.fb = &fb2.base;
    new_ps.fb = &fb3.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.base.refs == 1 && vblank_refs == 1 && !list_empty(&nv_dev.crtcs[0].retiring_fbs));
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb1.base.refs == 0 && fb3.base.refs == 1 && vblank_refs == 0);

    /* 5c. Allocation-free retirement handoff: embedded retire slots let recovery flip B->C
     * submit and vacate pending_quiesce_fbs with zero dynamic allocation, and re-retaining an
     * already-retiring fb1 pulls it back to pending_quiesce_fbs cleanly without double-ref! */
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    fb1.base.refs = 1;
    fb2.base.refs = 1;
    fb3.base.refs = 1;
    new_ps.fb = &fb1.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_crtc_st.active = true;
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    mock_commit_rc = -EIO;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    drm_framebuffer_put(&fb1.base);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 2);
    /* Recovery flip B->C uses the embedded retirement slot (allocation-free) and vacates pending_quiesce_fbs! */
    old_ps.fb = &fb2.base;
    new_ps.fb = &fb3.base;
    commit_calls = 0;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(commit_calls == 1 && list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
    assert(!list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb1.base.refs == 1 && vblank_refs == 1);
    /* Re-submitting an already-retiring fb1 (post-submission timeout) pulls it back into
     * pending_quiesce_fbs, drops its stale vblank ref without taking a duplicate FB ref,
     * and re-arms a later deadline on recovery! */
    u64 orig_retire_vb = fb1.retire[0][0].retire_vblank;
    fb1.base.refs++;
    new_crtc_st.async_flip = true;
    old_ps.fb = &fb3.base;
    new_ps.fb = &fb1.base;
    mock_commit_rc = -ETIMEDOUT;
    mock_commit_primary_submitted = 1U;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(fb1.retire[0][0].retained && !fb1.retire[0][0].queued && fb1.base.refs == 2 && vblank_refs == 0);
    assert(fb3.retire[0][0].retained && fb3.base.refs == 3);
    drm_framebuffer_put(&fb1.base); /* drop caller temp ref -> 1 retained ref */
    assert(fb1.base.refs == 1);
    new_crtc_st.async_flip = false;
    mock_hw_vblank_seq += 2ULL;
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
    assert(fb1.base.refs == 1 && vblank_refs == 2); /* fb1 + fb3 */
    assert(fb1.retire[0][0].retire_vblank == mock_hw_vblank_seq + NV_RS_FB_RETIRE_VBLANKS &&
           fb1.retire[0][0].retire_vblank > orig_retire_vb);
    drm_framebuffer_put(&fb3.base);
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(fb1.base.refs == 0 && fb3.base.refs == 0 && fb2.base.refs == 1 && vblank_refs == 0 && !fb1.retire[0][0].queued);

    /* 5d. Same FB retired simultaneously on two different heads (0 and 1) uses independent
     * per-head embedded slots without list corruption. */
    nv_dev.crtcs[1].base.dev = &dev;
    nv_dev.crtcs[1].base.primary = &primary;
    nv_dev.crtcs[1].base.cursor = &cursor;
    nv_dev.crtcs[1].head = 1U;
    nv_dev.crtcs[1].hw_vblank_seq = mock_hw_vblank_seq;
    INIT_LIST_HEAD(&nv_dev.crtcs[1].pending_quiesce_fbs[0]);
    INIT_LIST_HEAD(&nv_dev.crtcs[1].pending_quiesce_fbs[1]);
    INIT_LIST_HEAD(&nv_dev.crtcs[1].retiring_fbs);
    nv_dev.crtcs[1].retire_work.fn = nv_rs_crtc_retire_work_fn;
    nv_dev.crtcs[1].pending_quiesce_lock_init = true;
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[1].base, &st);
    fb1.base.refs = 1;
    fb3.base.refs = 1;
    new_ps.fb = &fb1.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[1].base, &st);
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    mock_commit_rc = -EIO;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[1].base, &st);
    drm_framebuffer_put(&fb1.base);
    assert(fb1.base.refs == 4); /* 2 hw_primary_fb + 2 pending_quiesce */
    old_ps.fb = &fb2.base;
    new_ps.fb = &fb3.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[1].base, &st);
    assert(fb1.retire[0][0].queued && fb1.retire[1][0].queued && fb1.base.refs == 2 &&
           vblank_refs == 2 &&
           vblank_refs_for(&nv_dev.crtcs[0].base) == 1 &&
           vblank_refs_for(&nv_dev.crtcs[1].base) == 1);
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    assert(!fb1.retire[0][0].queued && fb1.retire[1][0].queued && fb1.base.refs == 1 &&
           vblank_refs == 1 &&
           vblank_refs_for(&nv_dev.crtcs[0].base) == 0 &&
           vblank_refs_for(&nv_dev.crtcs[1].base) == 1);
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[1].base, &st);
    assert(!fb1.retire[1][0].queued && fb1.base.refs == 0 && fb3.base.refs == 1 &&
           vblank_refs == 0 &&
           vblank_refs_for(&nv_dev.crtcs[0].base) == 0 &&
           vblank_refs_for(&nv_dev.crtcs[1].base) == 0);

    /* 5e. Pre-submission captured vblank delivered AFTER replacement submission (PRRT_kwDOV-kH5s7Dw-0K):
     * Hard-IRQ captured vblank N+1 before submission while DRM still holds hw_vblank_seq == N.
     * Replacement commit samples capture_seq == N+1; delayed delivery of N+1 and an in-flight
     * N+2 MUST NOT retire fb1; only N+3 (submit_seq + 2) retires fb1! */
    nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
    fb1.base.refs = 1;
    new_ps.fb = &fb1.base; new_cs.fb = NULL;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_crtc_st.active = true;
    old_ps.fb = &fb1.base;
    new_ps.fb = &fb2.base;
    old_cs.fb = NULL;
    new_cs.fb = NULL;
    mock_commit_rc = -EIO;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    drm_framebuffer_put(&fb1.base);
    assert(fb1.retire[0][0].retained && fb1.base.refs == 2);
    {
        u64 pre_submit_drm_seq = nv_dev.crtcs[0].hw_vblank_seq;
        /* Hard-IRQ captures pre-submission vblank (N+1) before threaded delivery reaches DRM. */
        u64 pre_submit_capture_seq = pre_submit_drm_seq + 1ULL;
        mock_hw_vblank_seq = pre_submit_capture_seq;
        old_ps.fb = &fb2.base;
        new_ps.fb = &fb3.base;
        mock_commit_rc = 0;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
        assert(fb1.retire[0][0].queued && fb1.retire[0][0].retire_vblank == pre_submit_capture_seq + 2ULL);
        /* Delayed delivery of the pre-submission captured vblank (N+1) MUST NOT retire fb1! */
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, pre_submit_capture_seq);
        assert(!nv_dev.crtcs[0].retire_work.pending && fb1.base.refs == 1);
        /* First post-submission capture (N+2) MUST ALSO keep fb1 pinned (guards in-flight edge/DMA race). */
        mock_hw_vblank_seq = pre_submit_capture_seq + 1ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(!nv_dev.crtcs[0].retire_work.pending && fb1.base.refs == 1);
        /* Second post-submission capture (N+3) confirms replacement and retires fb1! */
        mock_hw_vblank_seq = pre_submit_capture_seq + 2ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb1.base.refs == 0 && vblank_refs == 0);
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        assert(fb3.base.refs == 1);
    }

    /* 5f. PRRT_kwDOV-kH5s7EqlBt: Two consecutive post-submission tearing timeouts (A->B then B->C)
     * MUST keep ALL THREE primary FBs (A, B, and C) pinned simultaneously without allocating in
     * atomic_flush, survive a subsequent failed disable, and retire A, B, and C cleanly
     * after 2 HW vblanks on confirmed replacement! */
    {
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        fb3.base.refs = 1;
        fb4.base.refs = 1;
        nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
        new_crtc_st.active = true;
        new_crtc_st.async_flip = false;
        new_ps.fb = &fb1.base;
        mock_commit_rc = 0;
        mock_commit_primary_submitted = 1U;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        old_crtc_st.active = true;
        new_crtc_st.async_flip = true;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb2.base;
        mock_commit_rc = -ETIMEDOUT;
        mock_commit_primary_submitted = 1U;
        mock_commit_cursor_submitted = 0U;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(fb1.retire[0][0].retained && fb2.retire[0][0].retained);
        assert(fb1.base.refs == 3 && fb2.base.refs == 2);
        /* Second consecutive tearing flip B -> C also times out after submission! */
        old_ps.fb = &fb2.base;
        new_ps.fb = &fb3.base;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(fb1.retire[0][0].retained && fb2.retire[0][0].retained && fb3.retire[0][0].retained);
        assert(fb1.base.refs == 3 && fb2.base.refs == 2 && fb3.base.refs == 2);
        /* Subsequent failed disable keeps A, B, and C pinned after old-state cleanup! */
        old_ps.fb = &fb3.base;
        new_ps.fb = NULL;
        mock_commit_rc = -EBUSY;
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        drm_framebuffer_put(&fb1.base);
        drm_framebuffer_put(&fb2.base);
        drm_framebuffer_put(&fb3.base);
        assert(fb1.base.refs == 2 && fb2.base.refs == 1 && fb3.base.refs == 1);
        /* Confirmed replacement flip schedules A, B, and C for 2-vblank retirement! */
        old_crtc_st.active = false;
        new_crtc_st.active = true;
        new_crtc_st.async_flip = false;
        old_ps.fb = NULL;
        new_ps.fb = &fb4.base;
        mock_commit_rc = 0;
        mock_hw_vblank_seq = 500ULL;
        nv_dev.crtcs[0].hw_vblank_seq = 500ULL;
        drm_crtc_vblank_on(&nv_dev.crtcs[0].base);
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]));
        assert(fb1.base.refs == 1 && fb2.base.refs == 1 && fb3.base.refs == 1 && vblank_refs == 3);
        /* Sequence 501 (first vblank) MUST NOT retire any of A, B, or C! */
        mock_hw_vblank_seq = 501ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(!nv_dev.crtcs[0].retire_work.pending);
        assert(fb1.base.refs == 1 && fb2.base.refs == 1 && fb3.base.refs == 1 && vblank_refs == 3);
        mock_hw_vblank_seq = 502ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) &&
               fb1.base.refs == 0 && fb2.base.refs == 0 && fb3.base.refs == 0 && vblank_refs == 0);
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        assert(fb4.base.refs == 1);
        new_ps.fb = NULL;
        old_crtc_st.active = true;
    }

    /* 5g. PRRT_kwDOV-kH5s7EqlB8: Cursor X is on screen; commit 1 (X->Y) fails before Core
     * (cursor_submitted=0), retaining X without pinning Y; commit 2 (tearing primary flip with
     * live cursor Y) submits Y to Core (cursor_submitted=1) before Window -ETIMEDOUT -> BOTH X
     * and Y MUST remain pinned across a subsequent failed disable until confirmed cursor replacement! */
    {
        cur_fb.base.refs = 1;
        cur_fb2.base.refs = 1;
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
        new_crtc_st.active = true;
        new_crtc_st.async_flip = false;
        new_ps.fb = &fb1.base;
        new_cs.fb = &cur_fb.base;
        new_cs.visible = true;
        mock_commit_rc = 0;
        mock_commit_primary_submitted = 1U;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(nv_dev.crtcs[0].hw_cursor_fb == &cur_fb.base);

        old_crtc_st.active = true;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb1.base;
        old_cs.fb = &cur_fb.base;
        new_cs.fb = &cur_fb2.base;
        new_cs.visible = true;
        mock_commit_rc = -EBUSY;
        mock_commit_primary_submitted = 0U;
        mock_commit_cursor_submitted = 0U;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(cur_fb.retire[0][1].retained && !cur_fb2.retire[0][1].retained);
        assert(cur_fb.base.refs == 3 && cur_fb2.base.refs == 1);
        drm_framebuffer_put(&cur_fb.base); /* caller drops X */
        assert(cur_fb.base.refs == 2);
        /* Commit 2: primary-only tearing flip where KMS submits cursor Y to Core before Window timeout! */
        old_crtc_st.active = false;
        new_crtc_st.async_flip = true;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb2.base;
        old_cs.fb = &cur_fb2.base;
        new_cs.fb = &cur_fb2.base;
        new_cs.visible = true;
        mock_commit_rc = -ETIMEDOUT;
        mock_commit_primary_submitted = 1U;
        mock_commit_cursor_submitted = 1U;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(cur_fb.retire[0][1].retained && cur_fb2.retire[0][1].retained);
        assert(cur_fb.base.refs == 2 && cur_fb2.base.refs == 2);
        /* Subsequent failed disable keeps BOTH X and Y pinned after caller drops Y! */
        old_cs.fb = &cur_fb2.base;
        new_cs.fb = NULL;
        mock_commit_rc = -EBUSY;
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        drm_framebuffer_put(&cur_fb2.base);
        assert(cur_fb.base.refs == 2 && cur_fb2.base.refs == 1);
        /* Confirmed replacement retires both cursor X and cursor Y after 2 HW vblanks! */
        new_crtc_st.async_flip = false;
        old_ps.fb = NULL;
        new_ps.fb = &fb1.base;
        old_cs.fb = NULL;
        new_cs.fb = NULL;
        new_cs.visible = false;
        mock_commit_rc = 0;
        mock_commit_primary_submitted = 1U;
        mock_commit_cursor_submitted = 0U;
        mock_hw_vblank_seq = 600ULL;
        nv_dev.crtcs[0].hw_vblank_seq = 600ULL;
        drm_crtc_vblank_on(&nv_dev.crtcs[0].base);
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[1]));
        assert(cur_fb.base.refs == 1 && cur_fb2.base.refs == 1 && vblank_refs == 4);
        /* Sequence 601 (first vblank) MUST NOT retire either cursor X or cursor Y! */
        mock_hw_vblank_seq = 601ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(!nv_dev.crtcs[0].retire_work.pending);
        assert(cur_fb.base.refs == 1 && cur_fb2.base.refs == 1 && vblank_refs == 4);
        mock_hw_vblank_seq = 602ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) &&
               cur_fb.base.refs == 0 && cur_fb2.base.refs == 0 && vblank_refs == 0);
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        old_crtc_st.active = true;
    }

    /* 5h. Stalled non-tearing replacement (normal flip without prior failure):
     * even when the already-running head keeps generating real hardware vblanks (2..10+),
     * DRM MUST keep the departing FB pinned until KMS confirms the replacement latched
     * (or head stop), must NOT starve cursor retirement on the same CRTC, and must
     * transfer backing to KMS if teardown runs while still stalled! */
    {
        nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        fb3.base.refs = 1;
        cur_fb.base.refs = 1;
        cur_fb2.base.refs = 1;
        new_crtc_st.active = true;
        new_crtc_st.async_flip = false;
        new_ps.fb = &fb1.base;
        new_cs.fb = &cur_fb.base;
        new_cs.visible = true;
        mock_commit_rc = 0;
        mock_commit_primary_submitted = 1U;
        mock_plane_latched[0] = true;
        mock_plane_latched[1] = true;
        mock_hw_vblank_seq = 700ULL;
        nv_dev.crtcs[0].hw_vblank_seq = 700ULL;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb1.base && fb1.base.refs == 2);
        assert(nv_dev.crtcs[0].hw_cursor_fb == &cur_fb.base && cur_fb.base.refs == 2);

        /* Normal non-tearing flip fb1->fb2 and cur_fb->cur_fb2 succeeds at kickoff,
         * but primary Window update stalls (mock_plane_latched[0] = false) while
         * Core cursor latches normally (mock_plane_latched[1] = true). */
        mock_plane_latched[0] = false;
        mock_plane_latched[1] = true;
        mock_latch_checks[0] = 0;
        mock_latch_checks[1] = 0;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb2.base;
        old_cs.fb = &cur_fb.base;
        new_cs.fb = &cur_fb2.base;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        /* Caller drops its refs (simulating cleanup_planes after flip_done). */
        drm_framebuffer_put(&fb1.base);
        drm_framebuffer_put(&cur_fb.base);
        assert(fb1.retire[0][0].queued && fb1.base.refs == 1);
        assert(cur_fb.retire[0][1].queued && cur_fb.base.refs == 1);
        assert(vblank_refs == 2);

        /* 2 real HW vblanks pass: cursor retires cleanly, primary fb1 MUST stay pinned! */
        mock_hw_vblank_seq = 702ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(mock_latch_checks[0] >= 1 && mock_latch_checks[1] >= 1);
        assert(!cur_fb.retire[0][1].queued && cur_fb.base.refs == 0);
        assert(fb1.retire[0][0].queued && fb1.base.refs == 1 && vblank_refs == 1);

        /* 8 more real HW vblanks pass while Window stays stalled: fb1 STILL stays pinned! */
        mock_hw_vblank_seq = 710ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(fb1.retire[0][0].queued && fb1.base.refs == 1 && vblank_refs == 1);

        /* Once Window replacement finally latches, the next HW vblank retires fb1 cleanly! */
        mock_plane_latched[0] = true;
        mock_hw_vblank_seq = 711ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) &&
               !fb1.retire[0][0].queued && fb1.base.refs == 0 && vblank_refs == 0);

        /* Teardown while a PRIME FB replacement is STILL stalled (and disable fails -EBUSY)
         * MUST transfer prime_pin to KMS BEFORE releasing the DRM FB wrapper! */
        fb_prime.base.refs = 1;
        new_ps.fb = &fb_prime.base;
        new_cs.fb = NULL;
        new_cs.visible = false;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        /* Retire fb2 cleanly first so only fb_prime is active. */
        mock_hw_vblank_seq = 713ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(fb2.base.refs == 1 && cur_fb2.base.refs == 1 && vblank_refs == 0);

        mock_plane_latched[0] = false;
        old_ps.fb = &fb_prime.base;
        new_ps.fb = &fb3.base;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        drm_framebuffer_put(&fb_prime.base);
        mock_hw_vblank_seq = 720ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(fb_prime.retire[0][0].queued && fb_prime.base.refs == 1);

        mock_commit_rc = -EBUSY;
        retain_backing_calls = 0;
        last_retained_prime = NULL;
        op_log_len = 0;
        tracked_prime_fb = &fb_prime.base;
        nv_rs_drm_drain_pending_quiesce_fbs(&nv_dev);
        tracked_prime_fb = NULL;
        assert(last_retained_prime == &prime1 && retain_backing_calls >= 1);
        assert(op_log_len >= 2 && op_log[0] == OP_TRANSFER && op_log[op_log_len - 1] == OP_FB_PUT);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb_prime.base.refs == 0 && vblank_refs == 0);
        mock_plane_latched[0] = true;
        mock_commit_rc = 0;
        fb3.base.refs = 1;
        cur_fb.base.refs = 1;
        cur_fb2.base.refs = 1;
        new_ps.fb = NULL;
        new_cs.fb = NULL;
        old_crtc_st.active = true;
    }

    /* 6. Device teardown drain:
     * (a) When disable retry succeeds (rc == 0), drops retained FB without transferring backing.
     * (b) When disable retry FAILS (rc == -EBUSY), transfers KMS, PRIME, and fbdev_sgt backing
     *     refs to KMS BEFORE releasing DRM FB wrappers (asserting live ref & exact op order)! */
    fb1.base.refs = 1;
    new_ps.fb = &fb1.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_ps.fb = &fb1.base;
    new_ps.fb = NULL;
    mock_commit_rc = -EBUSY;
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    drm_framebuffer_put(&fb1.base);
    assert(fb1.base.refs == 2 && fb1.retire[0][0].retained);
    commit_calls = 0;
    retain_backing_calls = 0;
    mock_commit_rc = 0;
    nv_rs_drm_drain_pending_quiesce_fbs(&nv_dev);
    assert(commit_calls == 1 && last_commit_enable == 0U && retain_backing_calls == 0);
    assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]) && fb1.base.refs == 0);

    /* (b) Unquiesced teardown with PRIME FB transfers prime_pin to KMS BEFORE final FB put! */
    fb_prime.base.refs = 1;
    new_ps.fb = &fb_prime.base;
    mock_commit_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
    old_ps.fb = &fb_prime.base;
    mock_commit_rc = -EBUSY;
    nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
    drm_framebuffer_put(&fb_prime.base);
    assert(fb_prime.base.refs == 2 && fb_prime.retire[0][0].retained);
    commit_calls = 0;
    retain_backing_calls = 0;
    last_retained_prime = NULL;
    op_log_len = 0;
    tracked_prime_fb = &fb_prime.base;
    nv_rs_drm_drain_pending_quiesce_fbs(&nv_dev);
    tracked_prime_fb = NULL;
    assert(commit_calls == 3 && retain_backing_calls == 2 && last_retained_prime == &prime1);
    assert(op_log_len >= 2 && op_log[0] == OP_TRANSFER && op_log[op_log_len - 1] == OP_FB_PUT);
    assert(list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]) && fb_prime.base.refs == 0);

    /* (c) PRRT_kwDOV-kH5s7EtuCM: Unquiesced teardown with mapped fbdev_sgt transfers fbdev_sgt
     * ownership to KMS (clearing gem->fbdev_sgt) so GEM destruction cannot unmap live scanout! */
    {
        struct pci_dev fake_pdev = {0};
        struct scatterlist fbdev_sg = { .dma_addr = 0x200000ULL };
        struct sg_table fbdev_sgt = { .nents = 1U, .sgl = &fbdev_sg };
        nv_dev.pdev = &fake_pdev;
        gem1.fbdev_sgt = &fbdev_sgt;
        fb1.base.refs = 1;
        new_ps.fb = &fb1.base;
        mock_commit_rc = 0;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        mock_commit_rc = -EBUSY;
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        drm_framebuffer_put(&fb1.base);
        last_retained_fbdev_sgt = NULL;
        last_retained_dma_dev = NULL;
        op_log_len = 0;
        tracked_prime_fb = &fb1.base;
        nv_rs_drm_drain_pending_quiesce_fbs(&nv_dev);
        tracked_prime_fb = NULL;
        assert(gem1.fbdev_sgt == NULL);
        assert(last_retained_fbdev_sgt == &fbdev_sgt && last_retained_dma_dev == &fake_pdev.dev);
        assert(op_log_len >= 2 && op_log[0] == OP_TRANSFER && op_log[op_log_len - 1] == OP_FB_PUT);
        assert(fb1.base.refs == 0);
        nv_dev.pdev = NULL;
    }

    /* 5k. PRRT_kwDOV-kH5s7Gbdx1: Virtual/headless scanout (virtual_scanout==1) retires
     * superseded buffers immediately without parking on retiring_fbs or waiting for HW vblank. */
    {
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
        new_crtc_st.active = true;
        new_crtc_st.async_flip = false;
        new_ps.fb = &fb1.base;
        new_cs.fb = NULL;
        new_cs.visible = false;
        mock_commit_rc = 0;
        mock_commit_primary_submitted = 1U;
        mock_commit_virtual_scanout = true;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb1.base && fb1.base.refs == 2);
        drm_framebuffer_put(&fb1.base); /* caller drops fb1 -> only hw_primary_fb holds ref */
        assert(fb1.base.refs == 1);

        old_crtc_st.active = true;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb2.base;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb2.base);
        assert(fb1.base.refs == 0 && list_empty(&nv_dev.crtcs[0].retiring_fbs) &&
               list_empty(&nv_dev.crtcs[0].pending_quiesce_fbs[0]) && vblank_refs == 0);
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        assert(fb2.base.refs == 1);
        mock_commit_virtual_scanout = false;
    }

    /* 5l. PRRT_kwDOV-kH5s7Gbdx4: Timed-out tearing flip with nonzero submit_seq moves
     * predecessors onto retiring_fbs gated by that submit_seq while keeping the submitted FB
     * pinned; predecessors stay pinned while stalled and retire once the replacement latches! */
    {
        u64 seq_fb2;
        fb1.base.refs = 1;
        fb2.base.refs = 1;
        fb3.base.refs = 1;
        nv_rs_crtc_atomic_enable(&nv_dev.crtcs[0].base, &st);
        new_crtc_st.active = true;
        new_crtc_st.async_flip = false;
        new_ps.fb = &fb1.base;
        new_cs.fb = NULL;
        new_cs.visible = false;
        mock_commit_rc = 0;
        mock_commit_primary_submitted = 1U;
        mock_hw_vblank_seq = 700ULL;
        nv_dev.crtcs[0].hw_vblank_seq = 700ULL;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        drm_framebuffer_put(&fb1.base); /* caller drops fb1 -> only hw_primary_fb holds ref */
        assert(fb1.base.refs == 1 && nv_dev.crtcs[0].hw_primary_fb == &fb1.base);

        /* Tearing flip fb1 -> fb2 times out AFTER Window kickoff (nonzero primary_submit_seq). */
        old_crtc_st.active = true;
        new_crtc_st.async_flip = true;
        old_ps.fb = &fb1.base;
        new_ps.fb = &fb2.base;
        mock_commit_rc = -ETIMEDOUT;
        mock_commit_primary_submitted = 1U;
        mock_commit_cursor_submitted = 0U;
        mock_commit_timeout_sets_submit_seq = true;
        mock_plane_latched[0] = false;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        mock_commit_timeout_sets_submit_seq = false;
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb2.base);
        assert(fb2.retire[0][0].retained && !fb2.retire[0][0].queued);
        assert(fb1.retire[0][0].queued && !fb1.retire[0][0].retained);
        seq_fb2 = fb1.retire[0][0].retire_submit_seq;
        assert(seq_fb2 != 0ULL && fb1.base.refs == 1 && vblank_refs == 1);

        /* Pre-submission failure to fb3 keeps fb2 pinned without pinning unsubmitted fb3! */
        old_ps.fb = &fb2.base;
        new_ps.fb = &fb3.base;
        mock_commit_rc = -EBUSY;
        mock_commit_primary_submitted = 0U;
        nv_rs_crtc_atomic_flush(&nv_dev.crtcs[0].base, &st);
        assert(!fb3.retire[0][0].retained && fb3.base.refs == 1);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb2.base && fb2.retire[0][0].retained);

        /* While timed-out fb2 has NOT latched, HW vblanks + retire_work must NOT retire fb1! */
        mock_hw_vblank_seq = 705ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(!list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb1.base.refs == 1 && vblank_refs == 1);

        /* Once timed-out fb2 later latches, predecessor fb1 retires cleanly while fb2 stays pinned! */
        mock_plane_latched[0] = true;
        mock_hw_vblank_seq = 706ULL;
        nv_rs_crtc_vblank_notify_retire(&nv_dev.crtcs[0], true, mock_hw_vblank_seq);
        assert(nv_dev.crtcs[0].retire_work.pending);
        nv_dev.crtcs[0].retire_work.pending = false;
        nv_rs_crtc_retire_work_fn(&nv_dev.crtcs[0].retire_work);
        assert(list_empty(&nv_dev.crtcs[0].retiring_fbs) && fb1.base.refs == 0 && vblank_refs == 0);
        assert(nv_dev.crtcs[0].hw_primary_fb == &fb2.base && fb2.base.refs >= 2);

        mock_commit_rc = 0;
        new_crtc_st.async_flip = false;
        nv_rs_crtc_atomic_disable(&nv_dev.crtcs[0].base, &st);
        assert(fb2.base.refs == 1 && fb3.base.refs == 1);
    }

    /* 7. Partially initialized CRTC (pending_quiesce_lock_init == false) skips private mutex
     * lock/destroy in nv_rs_crtc_destroy while still calling drm_crtc_cleanup (Finding 4)! */
    struct nv_rs_drm_crtc partial_crtc;
    memset(&partial_crtc, 0, sizeof(partial_crtc));
    partial_crtc.pending_quiesce_lock.destroyed = 1; /* Would assert if touched! */
    partial_crtc.pending_quiesce_lock_init = false;
    crtc_cleanup_calls = 0;
    nv_rs_crtc_destroy(&partial_crtc.base);
    assert(crtc_cleanup_calls == 1);

    /* Fully initialized CRTC destroy cleans up mutex and calls drm_crtc_cleanup cleanly. */
    nv_rs_crtc_destroy(&nv_dev.crtcs[0].base);
    assert(crtc_cleanup_calls == 2 && nv_dev.crtcs[0].pending_quiesce_lock.destroyed == 1 &&
           !nv_dev.crtcs[0].pending_quiesce_lock_init);
    return 0;
}
'''
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "crtc_fb_retain_probe"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input=harness, text=True, check=True)
            subprocess.run([probe], cwd=directory, check=True)
