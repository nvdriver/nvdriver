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
#include <stddef.h>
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
#define pr_warn_ratelimited(...) ((void)0)
#define READ_ONCE(x) (x)
#define DRM_PLANE_TYPE_PRIMARY 1
#define DRM_PLANE_TYPE_CURSOR 2
#define DRM_PLANE_NO_SCALING (1 << 16)
#define NV_RS_GEM_DMABUF 2
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
        struct list_head *first = list->next, *last = list->prev, *at = head->next;
        first->prev = head; head->next = first; last->next = at; at->prev = last;
        INIT_LIST_HEAD(list);
    }
}
static inline void list_splice_tail(struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
        struct list_head *first = list->next, *last = list->prev, *at = head->prev;
        first->prev = at; at->next = first; last->next = head; head->prev = last;
    }
}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_first_entry(head, typeof(*(pos)), member), \
         n = list_next_entry(pos, member); \
         &pos->member != (head); \
         pos = n, n = list_next_entry(n, member))
static inline void mutex_lock(int *m) { (void)m; }
static inline void mutex_unlock(int *m) { (void)m; }
struct drm_format_info { unsigned int num_planes, hsub, vsub; };
struct drm_mode_fb_cmd2 { u32 width, height, flags, handles[4], pitches[4], offsets[4]; u64 modifier[4]; };
struct drm_gem_object { u64 size; int refs; };
struct drm_framebuffer { struct drm_device *dev; struct drm_gem_object *obj[4]; };
struct scatterlist { u64 dma_addr; u64 len; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
struct nv_rs_kms_memory { u64 dma_addr; u64 dma_len; u8 is_bl; u8 no_scanout; };
struct nv_rs_prime_retain { struct list_head link; struct nv_rs_kms_memory *kms_mem; struct drm_gem_object *gem_obj; };
struct nv_rs_gem_object { struct drm_gem_object base; struct nv_rs_drm_device *nv_dev; int kind; struct sg_table *import_sgt; };
struct nv_rs_drm_device {
    u64 modifiers[8];
    void *kms_dev;
    struct { u32 window_channel_class; } caps;
    bool removing;
    bool shutdown_done;
    int retained_prime_drain_lock;
    int retained_prime_lock;
    struct list_head retained_prime_list;
};
struct drm_device { struct nv_rs_drm_device nv; };
struct drm_file { struct nv_rs_gem_object *objects[2]; };
struct drm_plane { int type; };
struct drm_crtc_state { int unused; };
struct drm_plane_state { void *crtc; struct drm_framebuffer *fb; unsigned int crtc_w, crtc_h; };
typedef struct { struct drm_plane_state plane; struct drm_crtc_state crtc; } nv_rs_drm_atomic_state_t;
static bool readonly_probe;
static int mock_fb_init_ret;
static int mock_free_ret;
static bool mock_import_fail;
static bool mock_import_no_scanout;
static int mock_quiesce_ret;
static int mock_import_calls;
static int mock_free_calls;
static int mock_quiesce_calls;
static int mock_retry_calls;
static void nv_rs_drm_schedule_retained_retry(struct nv_rs_drm_device *nv_dev, bool made_progress) {
    (void)nv_dev; (void)made_progress;
    mock_retry_calls++;
}
static struct nv_rs_kms_memory mock_prime_mem;
static struct nv_rs_kms_memory *mock_import_dmabuf_dma(
    void *kms_dev, u64 dma_addr, u64 dma_len, u8 is_bl) {
    (void)kms_dev;
    mock_import_calls++;
    if (mock_import_fail)
        return NULL;
    mock_prime_mem.dma_addr = dma_addr;
    mock_prime_mem.dma_len = dma_len;
    mock_prime_mem.is_bl = is_bl;
    mock_prime_mem.no_scanout = mock_import_no_scanout ? 1 : 0;
    return &mock_prime_mem;
}
static int mock_free_memory(void *kms_dev, struct nv_rs_kms_memory *mem) {
    (void)kms_dev;
    assert(mem == &mock_prime_mem);
    mock_free_calls++;
    return mock_free_ret;
}
static int mock_quiesce_device(void *kms_dev) {
    (void)kms_dev;
    mock_quiesce_calls++;
    if (mock_quiesce_ret == 0)
        mock_free_ret = 0;
    return mock_quiesce_ret;
}
static struct {
    struct nv_rs_kms_memory *(*import_dmabuf_dma)(void *, u64, u64, u8);
    int (*free_memory)(void *, struct nv_rs_kms_memory *);
    int (*quiesce_device)(void *);
} nv_kms = {
    .import_dmabuf_dma = mock_import_dmabuf_dma,
    .free_memory = mock_free_memory,
    .quiesce_device = mock_quiesce_device,
};
#define to_nv_drm_dev(dev) (&(dev)->nv)
#define to_nv_gem(obj) ((struct nv_rs_gem_object *)(obj))
#define to_nv_fb(fb) ((struct nv_rs_drm_fb *)(fb))
#define sg_dma_address(sg) ((sg)->dma_addr)
#define sg_dma_len(sg) ((sg)->len)
#define drm_format_info_min_pitch(format, plane, width) (4U * (width))
#define drm_helper_mode_fill_fb_struct(dev, fb, fmt, cmd) ((void)0)
#define drm_framebuffer_init(d, fb, funcs) (mock_fb_init_ret ? mock_fb_init_ret : (((fb)->dev = (d)), 0))
#define drm_framebuffer_cleanup(fb) ((void)0)
#define drm_atomic_get_new_plane_state(s, p) (&(s)->plane)
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc)
#define drm_atomic_helper_check_plane_state(...) 0
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *file, u32 id) {
    if (!id || id > ARRAY_SIZE(file->objects) || !file->objects[id - 1]) return NULL;
    struct drm_gem_object *obj = &file->objects[id - 1]->base;
    obj->refs++;
    return obj;
}
static void drm_gem_object_get(struct drm_gem_object *obj) { obj->refs++; }
static void drm_gem_object_put(struct drm_gem_object *obj) { assert(obj->refs > 0); obj->refs--; }
'''
CASES = r'''
static void check(unsigned int planes, unsigned int segments, u64 first_len, u64 size,
                  bool imported, int register_error, int scanout_error) {
    struct drm_device dev = { .nv.modifiers = {0, DRM_FORMAT_MOD_INVALID} };
    struct drm_format_info format = { .num_planes = planes, .hsub = 1, .vsub = 1 };
    struct scatterlist sg = {.len = first_len};
    struct sg_table sgt = {.nents = segments, .sgl = &sg};
    struct nv_rs_gem_object native = {.base.size = 8192};
    struct nv_rs_gem_object buf = {.base.size = size, .kind = imported ? NV_RS_GEM_DMABUF : 0, .import_sgt = &sgt};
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
static void check_prime_import(u32 win_class, u64 mod, bool ro, bool import_fail,
                               int fb_init_ret, int exp_import_calls,
                               int exp_free_calls, u8 exp_is_bl,
                               bool exp_prime_mem, int exp_scanout_err) {
    int dummy_kms = 1;
    struct drm_device dev = {
        .nv.modifiers = {0, 0x0300000000606014ULL, DRM_FORMAT_MOD_INVALID},
        .nv.kms_dev = &dummy_kms,
        .nv.caps.window_channel_class = win_class,
    };
    INIT_LIST_HEAD(&dev.nv.retained_prime_list);
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct scatterlist sg = {.dma_addr = 0x20000000ULL, .len = 8192};
    struct sg_table sgt = {.nents = 1, .sgl = &sg};
    struct nv_rs_gem_object buf = {.base.size = 8192, .kind = NV_RS_GEM_DMABUF, .import_sgt = &sgt};
    struct drm_file file = { .objects = {&buf, NULL} };
    struct drm_mode_fb_cmd2 cmd = {
        .width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
        .handles = {1}, .pitches = {256}, .modifier = {mod},
    };
    readonly_probe = ro;
    mock_fb_init_ret = fb_init_ret;
    mock_free_ret = 0;
    mock_import_fail = import_fail;
    mock_import_calls = 0;
    mock_free_calls = 0;
    mock_prime_mem = (struct nv_rs_kms_memory){0};

    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(mock_import_calls == exp_import_calls);
    assert(mock_free_calls == exp_free_calls);
    if (fb_init_ret) {
        assert(fb == ERR_PTR(fb_init_ret));
    } else {
        assert((intptr_t)fb > 0);
        if (exp_prime_mem) {
            assert(to_nv_fb(fb)->prime_kms_mem == &mock_prime_mem);
            assert(to_nv_fb(fb)->prime_retain != NULL);
            assert(mock_prime_mem.dma_addr == 0x20000000ULL);
            assert(mock_prime_mem.dma_len == 8192);
            assert(mock_prime_mem.is_bl == exp_is_bl);
        } else {
            assert(to_nv_fb(fb)->prime_kms_mem == NULL);
            assert(to_nv_fb(fb)->prime_retain == NULL);
        }
        nv_rs_drm_atomic_state_t state = {
            .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 64, .crtc_h = 32},
        };
        struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY};
        assert(nv_rs_plane_atomic_check(&plane, &state) == exp_scanout_err);
        nv_rs_release_prime_fb(&dev.nv, to_nv_fb(fb), &fb->obj[0]);
        if (fb->obj[0])
            drm_gem_object_put(fb->obj[0]);
        free(fb);
    }
    assert(!buf.base.refs);
    assert(list_empty(&dev.nv.retained_prime_list));
    readonly_probe = false;
    mock_fb_init_ret = 0;
    mock_free_ret = 0;
    mock_import_fail = false;
}
static void check_prime_failed_free_retains_gem(void) {
    int dummy_kms = 1;
    struct drm_device dev = {
        .nv.modifiers = {0, DRM_FORMAT_MOD_INVALID},
        .nv.kms_dev = &dummy_kms,
        .nv.caps.window_channel_class = 0xc67eU,
    };
    INIT_LIST_HEAD(&dev.nv.retained_prime_list);
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct scatterlist sg = {.dma_addr = 0x20000000ULL, .len = 8192};
    struct sg_table sgt = {.nents = 1, .sgl = &sg};
    struct nv_rs_gem_object buf = {.base.size = 8192, .kind = NV_RS_GEM_DMABUF, .import_sgt = &sgt};
    struct drm_file file = { .objects = {&buf, NULL} };
    struct drm_mode_fb_cmd2 cmd = {
        .width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
        .handles = {1}, .pitches = {256}, .modifier = {0ULL},
    };
    readonly_probe = false;
    mock_fb_init_ret = -ENOMEM;
    mock_free_ret = -EBUSY;
    mock_import_fail = false;
    mock_import_calls = 0;
    mock_free_calls = 0;

    /* drm_framebuffer_init fails while free_memory returns -EBUSY: GEM stays pinned! */
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(fb == ERR_PTR(-ENOMEM));
    assert(mock_import_calls == 1 && mock_free_calls == 1);
    assert(buf.base.refs == 1);
    assert(!list_empty(&dev.nv.retained_prime_list));

    /* Retry still -EBUSY -> remains pinned */
    assert(!nv_rs_drain_retained_primes(&dev.nv));
    assert(mock_free_calls == 2 && buf.base.refs == 1);

    /* Retry succeeds -> GEM released and list drained */
    mock_free_ret = 0;
    assert(nv_rs_drain_retained_primes(&dev.nv));
    assert(mock_free_calls == 3 && buf.base.refs == 0);
    assert(list_empty(&dev.nv.retained_prime_list));

    /* Unplug in progress BEFORE atomic shutdown completes (removing=true, shutdown_done=false):
     * MUST NOT trigger quiesce_device prematurely; retains GEM on retained_prime_list. */
    dev.nv.removing = true;
    dev.nv.shutdown_done = false;
    mock_free_ret = -EBUSY;
    mock_quiesce_ret = 0;
    mock_import_calls = 0;
    mock_free_calls = 0;
    mock_quiesce_calls = 0;
    mock_retry_calls = 0;
    fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(fb == ERR_PTR(-ENOMEM));
    assert(mock_quiesce_calls == 0 && mock_free_calls == 1 && mock_retry_calls == 0);
    assert(buf.base.refs == 1 && !list_empty(&dev.nv.retained_prime_list));
    mock_free_ret = 0;
    assert(nv_rs_drain_retained_primes(&dev.nv));
    assert(buf.base.refs == 0 && list_empty(&dev.nv.retained_prime_list));

    /* Post-shutdown (shutdown_done == true), quiesce_device refused (-EBUSY):
     * MUST NOT drop GEM until RM confirms teardown, and MUST schedule backoff retry. */
    dev.nv.shutdown_done = true;
    mock_free_ret = -EBUSY;
    mock_quiesce_ret = -EBUSY;
    mock_import_calls = 0;
    mock_free_calls = 0;
    mock_quiesce_calls = 0;
    mock_retry_calls = 0;
    fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(fb == ERR_PTR(-ENOMEM));
    assert(mock_quiesce_calls == 1 && mock_free_calls == 1 && mock_retry_calls == 1);
    assert(buf.base.refs == 1 && !list_empty(&dev.nv.retained_prime_list));
    mock_free_ret = 0;
    assert(nv_rs_drain_retained_primes(&dev.nv));
    assert(buf.base.refs == 0 && list_empty(&dev.nv.retained_prime_list));

    /* Post-shutdown (shutdown_done == true), quiesce_device succeeds (0):
     * retries free_memory and drops GEM cleanly without trapping it on list. */
    mock_free_ret = -EBUSY;
    mock_quiesce_ret = 0;
    mock_import_calls = 0;
    mock_free_calls = 0;
    mock_quiesce_calls = 0;
    mock_retry_calls = 0;
    fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(fb == ERR_PTR(-ENOMEM));
    assert(mock_quiesce_calls == 1 && mock_free_calls == 2 && mock_retry_calls == 0);
    assert(buf.base.refs == 0 && list_empty(&dev.nv.retained_prime_list));

    /* Registered PRIME FB destroyed via production nv_rs_fb_destroy() while
     * free_memory returns -EBUSY: retains last GEM ref until drained. */
    dev.nv.removing = false;
    dev.nv.shutdown_done = false;
    mock_fb_init_ret = 0;
    mock_import_no_scanout = false;
    mock_free_ret = -EBUSY;
    mock_import_calls = 0;
    mock_free_calls = 0;
    fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert((intptr_t)fb > 0);
    assert(buf.base.refs == 1);
    nv_rs_fb_destroy(fb);
    assert(mock_free_calls == 1);
    assert(buf.base.refs == 1 && !list_empty(&dev.nv.retained_prime_list));
    mock_free_ret = 0;
    assert(nv_rs_drain_retained_primes(&dev.nv));
    assert(buf.base.refs == 0 && list_empty(&dev.nv.retained_prime_list));

    /* Rollback-failed import returns cleanup-only entry (no_scanout = 1):
     * FB is marked unscannable AND cleanup ownership (KMS entry + GEM ref)
     * moves to retained_prime_list so DMA-BUF stays pinned even after FB destroy. */
    dev.nv.removing = false;
    dev.nv.shutdown_done = false;
    mock_fb_init_ret = 0;
    mock_import_no_scanout = true;
    mock_free_ret = -EBUSY;
    mock_import_calls = 0;
    mock_free_calls = 0;
    fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert((intptr_t)fb > 0);
    assert(to_nv_fb(fb)->has_unscannable_import);
    assert(to_nv_fb(fb)->prime_kms_mem == NULL && to_nv_fb(fb)->prime_retain == NULL);
    {
        nv_rs_drm_atomic_state_t state = {
            .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 64, .crtc_h = 32},
        };
        struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY};
        assert(nv_rs_plane_atomic_check(&plane, &state) == -EINVAL);
    }
    /* FB holds 1 GEM ref + retained_prime_list holds 1 GEM ref = 2 refs total */
    assert(buf.base.refs == 2 && !list_empty(&dev.nv.retained_prime_list));
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    /* After FB destroy, retained_prime_list still pins GEM until RM confirms free */
    assert(buf.base.refs == 1 && !list_empty(&dev.nv.retained_prime_list));
    mock_free_ret = 0;
    assert(nv_rs_drain_retained_primes(&dev.nv));
    assert(buf.base.refs == 0 && list_empty(&dev.nv.retained_prime_list));
    mock_import_no_scanout = false;
    mock_fb_init_ret = 0;
}
int main(void) {
    check(1, 2, 4096, 8192, true, 0, -EINVAL);
    check(2, 2, 4096, 8192, true, 0, -EINVAL);
    check(1, 1, 4096, 8192, true, -EINVAL, 0);
    check(1, 0, 0, 8192, true, -EINVAL, 0);
    check(1, 1, 8192, 8192, true, 0, 0);
    check(1, 0, 0, 8192, false, 0, 0);
    check(2, 1, 4096, 4096, true, -EINVAL, 0);
    /* Ada C67E contiguous PRIME dma-buf import: pitch, block-linear, readonly, failure, cleanup, Blackwell */
    check_prime_import(0xc67eU, 0ULL, false, false, 0, 1, 0, 0, true, 0);
    check_prime_import(0xc67eU, 0x0300000000606014ULL, false, false, 0, 1, 0, 1, true, 0);
    check_prime_import(0xc67eU, 0ULL, true, false, 0, 0, 0, 0, false, 0);
    check_prime_import(0xc67eU, 0ULL, false, true, 0, 1, 0, 0, false, -EINVAL);
    check_prime_import(0xc67eU, 0ULL, false, false, -ENOMEM, 1, 1, 0, false, 0);
    check_prime_import(0xc97eU, 0ULL, false, false, 0, 0, 0, 0, false, 0);
    check_prime_failed_free_retains_gem();
}
'''


def definition(source, start, end):
    first = source.index(start)
    return source[first:source.index(end, first) + len(end)]


class ImportedFramebufferTest(unittest.TestCase):
    def test_registration_and_plane_eligibility(self):
        source = DRIVER.read_text()
        callbacks = [definition(source, "struct nv_rs_drm_fb {", "\n};"),
                     definition(source, "static void nv_rs_put_drained_primes(", "\n}"),
                     definition(source, "static bool nv_rs_drain_retained_primes_locked(", "\n}"),
                     definition(source, "static bool nv_rs_drain_retained_primes(", "\n}"),
                     definition(source, "static void nv_rs_release_prime_fb(", "\n}"),
                     definition(source, "static void nv_rs_fb_destroy(", "\n}"),
                     definition(source, "static struct drm_framebuffer *nv_rs_fb_create(", "\n}"),
                     definition(source, "static int nv_rs_plane_atomic_check(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join([MOCK, *callbacks, CASES]), text=True, check=True)
            subprocess.run([probe], cwd=directory, check=True)
