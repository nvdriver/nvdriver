"""Host-executable C/ABI unit tests for Ada D0b/D1a/D1b display bringing-up logic."""

import ctypes
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_C = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
KMS_ABI_H = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h"


def extract_function(source: str, signature_prefix: str) -> str:
    pos = 0
    while True:
        start = source.index(signature_prefix, pos)
        semi = source.find(";", start)
        brace = source.find("{", start)
        if brace != -1 and (semi == -1 or brace < semi):
            end = source.index("\n}", brace) + 2
            return source[start:end]
        pos = start + len(signature_prefix)


class AdaDisplayD1UnitTests(unittest.TestCase):
    def test_c67e_present_control_and_version_guard_compiled_c(self):
        source = MODESET_C.read_text(encoding="utf-8")
        defines = "\n".join(
            line
            for line in source.splitlines()
            if line.startswith("#define NVDISP_WIN_")
            or line.startswith("#define NV_RS_KMS_VERSION_LEN")
            or line.startswith("#define NV_RS_KMS_ALLOC_DEVICE_")
        )
        present_fn = extract_function(source, "static inline u32 nvdisp_win_present_control(")
        ver_fn = extract_function(source, "static bool nv_rs_modeset_version_is_580(")

        program = "\n".join(
            [
                "#include <stdbool.h>",
                "#include <stddef.h>",
                "#include <stdint.h>",
                "typedef uint32_t u32;",
                defines,
                present_fn,
                ver_fn,
                "u32 test_present_ctrl(int tearing) { return nvdisp_win_present_control(tearing != 0); }",
                "u32 test_win_update_val(void) { return NVDISP_WIN_UPDATE_RELEASE_ELV_TRUE; }",
                "int test_ver_580(const char *s, size_t n) { return nv_rs_modeset_version_is_580(s, n) ? 1 : 0; }",
            ]
        )
        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "ada_d1_helpers.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(lib_path)],
                input=program,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.test_present_ctrl.argtypes = [ctypes.c_int]
            lib.test_present_ctrl.restype = ctypes.c_uint32
            lib.test_win_update_val.restype = ctypes.c_uint32
            lib.test_ver_580.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
            lib.test_ver_580.restype = ctypes.c_int

            # clc67e.h:279-290 + nvkms-evo3.c:3811-3844
            self.assertEqual(lib.test_present_ctrl(0), 0x00000001)  # MIN_PRESENT_INTERVAL=1, NON_TEARING
            self.assertEqual(lib.test_present_ctrl(1), 0x00000010)  # MIN_PRESENT_INTERVAL=0, BEGIN_MODE_IMMEDIATE
            self.assertEqual(lib.test_win_update_val(), 0x00000001)  # RELEASE_ELV_TRUE

            # 580.x vs 620.x version guard
            self.assertEqual(lib.test_ver_580(b"580.178.04", 32), 1)
            self.assertEqual(lib.test_ver_580(b"580.196.07", 32), 1)
            self.assertEqual(lib.test_ver_580(b"580", 32), 1)
            self.assertEqual(lib.test_ver_580(b"620.85.02", 32), 0)
            self.assertEqual(lib.test_ver_580(b"620.73.04", 32), 0)
            self.assertEqual(lib.test_ver_580(b"621.73.03", 32), 0)
            self.assertEqual(lib.test_ver_580(b"5800.1.0", 32), 0)
            self.assertEqual(lib.test_ver_580(b"", 32), 0)
            self.assertEqual(lib.test_ver_580(None, 32), 0)

    def test_kms_import_dmabuf_dma_lifecycle_and_error_cleanup(self):
        """Compile kms_reserve_fb_slot, kms_release_fb_slot, kms_import_dmabuf_dma,
        kms_free_memory_entry, and kms_free_memory with mocks and assert zero leaks,
        slot-wrap collision safety, and retryable RM_FREE failure recovery."""
        source = MODESET_C.read_text(encoding="utf-8")
        confirmed_fn = extract_function(source, "static inline bool kms_rm_free_confirmed(")
        reserve_fn = extract_function(source, "static bool kms_reserve_fb_slot(")
        release_fn = extract_function(source, "static void kms_release_fb_slot(")
        sched_fn = extract_function(source, "static void kms_schedule_deferred_free_locked(")
        retry_impl_fn = extract_function(source, "static void kms_retry_deferred_entries_impl(")
        retry_fn = extract_function(source, "static void kms_retry_deferred_entries(")
        import_fn = extract_function(
            source, "static struct nv_rs_kms_memory *kms_import_dmabuf_dma("
        )
        free_entry_fn = extract_function(source, "static int kms_free_memory_entry(")
        free_impl_fn = extract_function(source, "static int kms_free_memory_impl(")
        free_mem_fn = extract_function(source, "static int kms_free_memory(")
        defer_fn = extract_function(source, "static void kms_defer_failed_rollback(")
        harness = r"""
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define PAGE_SIZE 4096ULL
#define PAGE_SHIFT 12
#define GFP_KERNEL 0
#define EBUSY 16
#define READ_ONCE(x) (x)
#define __iomem
#define __force
#define NV_RS_KMS_MAX_HEADS 4
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_SUBDEVICE 0x80002U
#define NV_KMS_H_CORE_CH 0x80020U
#define NV_KMS_H_WIN_CH_BASE 0x80030U
#define NV_KMS_H_FB_MEM_BASE 0x90000U
#define NV_KMS_H_FB_CTX_BASE 0xa0000U

#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
    INIT_LIST_HEAD(e);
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
struct page { int dummy; };
typedef struct { int64_t v; } atomic64_t;
static atomic64_t nv_rs_kms_handle_gen = { 1 };
static inline int64_t atomic64_inc_return(atomic64_t *a) { return ++a->v; }
static int nv_rs_kms_lock;
static inline void mutex_lock(int *m) { (void)m; }
static inline void mutex_unlock(int *m) { (void)m; }
static inline void *kzalloc(size_t sz, int g) { (void)g; return calloc(1, sz); }
static inline void kfree(void *p) { free(p); }
static inline void kvfree(void *p) { free(p); }
static inline void iounmap(void *p) { (void)p; }
static inline void vunmap(void *p) { (void)p; }

struct nv_rs_kms_gpu_caps { u32 window_channel_class; };
struct nv_rs_kms_memory {
    u64 handle_id; u64 size; u32 page_count;
    u8 block_linear; u8 compressible; u8 is_vidmem; u8 no_scanout;
    u64 vram_offset; u64 vram_token; u64 bar1_phys;
    u64 bar1_cookie; u64 sysmem_pin_token;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    struct page **pages; void *kmap_addr; u32 refcount;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u64 export_token;
    u32 fb_slot;
    bool exported;
    bool deferred_free;
};
/* #1272 dynamic BAR1 / sysmem-pin hooks used by kms_free_memory_entry. */
static inline void put_page(struct page *p) { (void)p; }
static inline void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static inline void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static inline void nv_rs_rmapi_os_release_kms_pages(u64 t) { (void)t; }
static inline void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
struct nv_rs_kms_device {
    u32 gpu_id; u32 h_client;
    bool rm_disp_ready; bool hw_channels_ready; bool hw_quiescing;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
    struct list_head mem_list;
    struct list_head deferred_free_list;
    int deferred_free_work;
    u32 deferred_free_backoff_ms;
    bool deferred_free_armed;
    unsigned long deferred_free_deadline;
    bool deferred_free_closing;
    u32 fb_slot_next;
    u64 fb_slot_bits[1024];
};
static int nv_rs_kms_wq_val = 1;
static void *nv_rs_kms_wq = &nv_rs_kms_wq_val;
static unsigned long jiffies = 1000UL;
#define time_before(a, b) ((long)((a) - (b)) < 0)
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
static inline unsigned long msecs_to_jiffies(u32 m) { return (unsigned long)m; }
static inline bool delayed_work_pending(int *w) { (void)w; return false; }
static inline bool queue_delayed_work(void *wq, int *w, unsigned long d) {
    (void)wq; (void)w; (void)d; return true;
}
static inline bool mod_delayed_work(void *wq, int *w, unsigned long d) {
    (void)wq; (void)w; (void)d; return false;
}

static bool readonly_probe = false;
static unsigned int max_alloc_mb = 512;

static int live_mem_handles = 0;
static int live_ctx_handles = 0;
static int bind_calls = 0;
static int fail_register = 0;
static int fail_alloc_ctx = 0;
static int fail_bind_at = 0;
static int fail_free_ctx = 0;
static int fail_free_mem = 0;
static u32 last_reg_class = 0;
static u32 last_ctx_flags = 0;

static u32 nv_rs_modeset_gsp_register_mem(u32 gpu_id, u32 h_client, u32 h_device,
                                          u32 h_memory, u32 h_class, u64 phys_addr,
                                          u64 size, u32 pte_kind, u32 flags) {
    (void)gpu_id; (void)h_client; (void)h_device; (void)h_memory;
    (void)phys_addr; (void)size; (void)pte_kind; (void)flags;
    if (fail_register) return 1;
    last_reg_class = h_class;
    live_mem_handles++;
    return 0;
}
static u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 gpu_id, u32 h_client, u32 h_device,
                                          u32 h_subdevice, u32 h_ctxdma, u32 h_memory,
                                          u32 flags, u64 offset, u64 limit) {
    (void)gpu_id; (void)h_client; (void)h_device; (void)h_subdevice;
    (void)h_ctxdma; (void)h_memory; (void)offset; (void)limit;
    if (fail_alloc_ctx) return 1;
    last_ctx_flags = flags;
    live_ctx_handles++;
    return 0;
}
static u32 nv_rs_modeset_gsp_bind_ctxdma(u32 gpu_id, u32 h_client, u32 h_channel, u32 h_ctxdma) {
    (void)gpu_id; (void)h_client; (void)h_channel; (void)h_ctxdma;
    bind_calls++;
    if (fail_bind_at > 0 && bind_calls == fail_bind_at) return 1;
    return 0;
}
static u32 kms_rm_free(u32 h_root, u32 h_parent, u32 h_old) {
    (void)h_root; (void)h_parent;
    if ((h_old & 0xffff0000U) == NV_KMS_H_FB_CTX_BASE) {
        if (fail_free_ctx) return 0x17U;
        live_ctx_handles--;
        return 0;
    }
    if ((h_old & 0xffff0000U) == NV_KMS_H_FB_MEM_BASE) {
        if (fail_free_mem == 0x57) {
            live_mem_handles--;
            return 0x57U; /* NV_ERR_OBJECT_NOT_FOUND: already freed on GSP */
        }
        if (fail_free_mem) return 0x17U; /* NV_ERR_IN_USE */
        live_mem_handles--;
        return 0;
    }
    return 0;
}
static void nv_rs_modeset_vram_free(u32 gpu_id, u64 token) { (void)gpu_id; (void)token; }
""" + confirmed_fn + "\n" + reserve_fn + "\n" + release_fn + "\n" + free_entry_fn + "\n" + sched_fn + "\n" + defer_fn + "\n" + retry_impl_fn + "\n" + retry_fn + "\n" + import_fn + "\n" + free_impl_fn + "\n" + free_mem_fn + r"""
int run_tests(void) {
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_memory *m, *m1, *m2, *m3;

    memset(&dev, 0, sizeof(dev));
    dev.gpu_id = 0xb00;
    dev.h_client = 0xc1d00001U;
    dev.rm_disp_ready = true;
    dev.hw_channels_ready = true;
    dev.win_ready[0] = true;
    dev.win_ready[1] = true;
    dev.caps.window_channel_class = 0xc67eU;
    dev.fb_slot_next = 1U;
    INIT_LIST_HEAD(&dev.mem_list);
    INIT_LIST_HEAD(&dev.deferred_free_list);

    /* 1. Happy path linear sysmem PRIME dma-buf on Ada C67E (via production kms_free_memory) */
    bind_calls = 0;
    m = kms_import_dmabuf_dma(&dev, 0x100000000ULL, 16ULL * 1024 * 1024, 0);
    if (!m || m->is_vidmem != 0 || m->block_linear != 0 || m->rm_mem_handle == 0 ||
        m->rm_ctxdma_handle == 0 || last_reg_class != 0x003eU || last_ctx_flags != (2U << 16) ||
        bind_calls != 3 || live_mem_handles != 1 || live_ctx_handles != 1)
        return 1;
    if (kms_free_memory(&dev, m) != 0)
        return 2;
    if (live_mem_handles != 0 || live_ctx_handles != 0 || !list_empty(&dev.mem_list))
        return 3;

    /* 2. Happy path block-linear sysmem PRIME dma-buf on Ada C67E */
    bind_calls = 0;
    m = kms_import_dmabuf_dma(&dev, 0x200000000ULL, 4ULL * 1024 * 1024, 1);
    if (!m || m->block_linear != 1 || last_ctx_flags != (1U << 16))
        return 4;
    if (kms_free_memory(&dev, m) != 0)
        return 5;
    if (live_mem_handles != 0 || live_ctx_handles != 0 || !list_empty(&dev.mem_list))
        return 6;

    /* 3. Unaligned DMA addr / unaligned size / Blackwell >= C97E / readonly_probe rejected */
    if (kms_import_dmabuf_dma(&dev, 0x100000080ULL, 4096, 0) != NULL) return 7;
    if (kms_import_dmabuf_dma(&dev, 0x100000000ULL, 4097, 0) != NULL) return 8;
    dev.caps.window_channel_class = 0xc97eU;
    if (kms_import_dmabuf_dma(&dev, 0x100000000ULL, 4096, 0) != NULL) return 9;
    dev.caps.window_channel_class = 0xc67eU;
    readonly_probe = true;
    if (kms_import_dmabuf_dma(&dev, 0x100000000ULL, 4096, 0) != NULL) return 10;
    readonly_probe = false;

    /* 4. Error-path cleanup: alloc_ctxdma failure & partial bind failure leave ZERO leaks */
    fail_alloc_ctx = 1;
    if (kms_import_dmabuf_dma(&dev, 0x100000000ULL, 4096, 0) != NULL) return 11;
    fail_alloc_ctx = 0;
    if (live_mem_handles != 0 || live_ctx_handles != 0) return 12;

    bind_calls = 0;
    fail_bind_at = 2; /* fail on first window bind after core bind succeeded */
    if (kms_import_dmabuf_dma(&dev, 0x100000000ULL, 4096, 0) != NULL) return 13;
    fail_bind_at = 0;
    if (live_mem_handles != 0 || live_ctx_handles != 0) return 14;

    /* 5. Slot-wrap uniqueness: force fb_slot_next onto a live slot and assert no collision */
    dev.fb_slot_next = 1U;
    m1 = kms_import_dmabuf_dma(&dev, 0x300000000ULL, 4096, 0);
    if (!m1 || m1->rm_mem_handle != (NV_KMS_H_FB_MEM_BASE + 1U)) return 15;
    dev.fb_slot_next = 1U; /* simulate 65,535-allocation wrap back onto slot 1 */
    m2 = kms_import_dmabuf_dma(&dev, 0x300010000ULL, 4096, 0);
    if (!m2 || m2->rm_mem_handle == m1->rm_mem_handle ||
        m2->rm_ctxdma_handle == m1->rm_ctxdma_handle)
        return 16;

    /* 6. Failed RM_FREE keeps entry linked and fb_slot reserved until retry succeeds */
    fail_free_mem = 1;
    if (kms_free_memory(&dev, m2) != -EBUSY) return 17;
    if (live_mem_handles != 2 || live_ctx_handles != 1 || m2->rm_mem_handle == 0 ||
        m2->rm_ctxdma_handle != 0)
        return 18;
    /* Wrapping back onto m2's slot MUST skip m2 while RM_FREE is still pending */
    dev.fb_slot_next = m2->rm_mem_handle - NV_KMS_H_FB_MEM_BASE;
    m3 = kms_import_dmabuf_dma(&dev, 0x300020000ULL, 4096, 0);
    if (!m3 || m3->rm_mem_handle == m2->rm_mem_handle ||
        m3->rm_mem_handle == m1->rm_mem_handle)
        return 19;
    fail_free_mem = 0;
    if (kms_free_memory(&dev, m2) != 0) return 20;
    if (kms_free_memory(&dev, m3) != 0) return 21;

    /* 7. While hw_quiescing == true, kms_free_memory MUST return -EBUSY without
     * skipping RM_FREE or releasing entry until h_client teardown completes. */
    dev.hw_quiescing = true;
    if (kms_free_memory(&dev, m1) != -EBUSY) return 22;
    if (live_mem_handles != 1 || live_ctx_handles != 1 || list_empty(&dev.mem_list))
        return 23;
    /* Once kms_rm_free(h_client) finishes, h_client=0 && hw_quiescing=false -> clean release */
    dev.h_client = 0U;
    dev.hw_quiescing = false;
    if (kms_free_memory(&dev, m1) != 0) return 24;
    if (!list_empty(&dev.mem_list))
        return 25;

    /* 8. Rollback RM_FREE failure during alloc_ctxdma or bind returns cleanup-only
     * entry (no_scanout = 1) so DRM keeps the DMA-BUF GEM pinned until RM confirms free. */
    dev.h_client = 0xc1d00001U;
    live_mem_handles = 0;
    live_ctx_handles = 0;
    fail_alloc_ctx = 1;
    fail_free_mem = 1;
    m = kms_import_dmabuf_dma(&dev, 0x400000000ULL, 4096, 0);
    fail_alloc_ctx = 0;
    if (!m || m->no_scanout != 1 || m->rm_mem_handle == 0 || m->rm_ctxdma_handle != 0 ||
        live_mem_handles != 1 || live_ctx_handles != 0 || list_empty(&dev.mem_list))
        return 26;
    if (kms_free_memory(&dev, m) != -EBUSY) return 27;
    fail_free_mem = 0;
    if (kms_free_memory(&dev, m) != 0) return 28;
    if (live_mem_handles != 0 || live_ctx_handles != 0 || !list_empty(&dev.mem_list))
        return 29;

    bind_calls = 0;
    fail_bind_at = 2;
    fail_free_ctx = 1;
    m = kms_import_dmabuf_dma(&dev, 0x400010000ULL, 4096, 0);
    fail_bind_at = 0;
    if (!m || m->no_scanout != 1 || m->rm_mem_handle == 0 || m->rm_ctxdma_handle == 0 ||
        live_mem_handles != 1 || live_ctx_handles != 1 || list_empty(&dev.mem_list))
        return 30;
    if (kms_free_memory(&dev, m) != -EBUSY) return 31;
    fail_free_ctx = 0;
    /* Retried child free returning NV_ERR_OBJECT_NOT_FOUND (0x57) completes release cleanly */
    fail_free_mem = 0x57;
    if (kms_free_memory(&dev, m) != 0) return 32;
    fail_free_mem = 0;
    if (live_mem_handles != 0 || live_ctx_handles != 0 || !list_empty(&dev.mem_list))
        return 33;

    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "prime_import.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(lib_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

    def test_teardown_safety_and_d0b_invariants(self):
        drm = DRM_C.read_text(encoding="utf-8")
        ms = MODESET_C.read_text(encoding="utf-8")

        # fbdev and readonly_probe must default to false (0)
        self.assertRegex(drm, r"(?m)^static bool fbdev;\s*$")
        self.assertRegex(drm, r"(?m)^static bool readonly_probe;\s*$")
        self.assertRegex(ms, r"(?m)^static bool readonly_probe;\s*$")

        # async_page_flip wired in mode_config
        self.assertIn("dev->mode_config.async_page_flip = true;", drm)

        # D0b safety: conflicting fb handoff and fbdev gated on !readonly_probe
        self.assertIn("if (!readonly_probe && nv_dev->pdev && nv_dev->caps.display_present)", drm)
        self.assertIn("if (!modeset || !fbdev || readonly_probe)", drm)
        self.assertIn("if (readonly_probe && crtc_state->active)", drm)

        # Teardown safety (#983): drm_atomic_helper_shutdown runs BEFORE set_drm_callbacks(NULL)
        exit_fn = extract_function(drm, "static void __exit nv_rs_drm_exit(")
        self.assertLess(
            exit_fn.index("drm_atomic_helper_shutdown("),
            exit_fn.index("nv_kms.set_drm_callbacks(NULL);"),
        )

        # Teardown safety: dev->dev_private cleared AFTER drm_mode_config_cleanup
        rel_fn = extract_function(drm, "static void nv_rs_drm_release(")
        self.assertLess(
            rel_fn.index("drm_mode_config_cleanup(dev);"),
            rel_fn.index("dev->dev_private = NULL;"),
        )

        # Teardown safety: prime_kms_mem released BEFORE drm_gem_object_put in fb_destroy
        # and failed RM_FREE retains GEM backing on retained_prime_list.
        fb_destroy = extract_function(drm, "static void nv_rs_fb_destroy(")
        rel_prime = extract_function(drm, "static void nv_rs_release_prime_fb(")
        self.assertLess(
            fb_destroy.index("nv_rs_release_prime_fb("),
            fb_destroy.index("drm_gem_object_put("),
        )
        self.assertIn("nv_kms.free_memory(", rel_prime)
        self.assertIn("retained_prime_list", rel_prime)

        # D0b readonly_probe consistency: single authoritative flag from nvidia_rs_modeset
        drm_init = extract_function(drm, "static int __init nv_rs_drm_init(")
        self.assertIn("if (readonly_probe && !nv_kms.readonly_probe)", drm_init)
        self.assertIn("return -EINVAL;", drm_init)

        # Reload scripts must preserve readonly_probe for both modeset and DRM modules
        dev_reload = (ROOT / "tools" / "dev_reload.sh").read_text(encoding="utf-8")
        reload_stage1 = (ROOT / "tools" / "reload_stage1.sh").read_text(encoding="utf-8")
        self.assertIn("for p in virtual_display modeset_sysfs_compat readonly_probe; do", dev_reload)
        self.assertIn("for p in modeset fbdev compat_drm_name readonly_probe; do", dev_reload)
        self.assertIn("for p in modeset_sysfs_compat readonly_probe; do", reload_stage1)
        self.assertIn("/sys/module/nvidia_rs_drm/parameters/readonly_probe", reload_stage1)

        # Sysmem alloc_page failure must free pages directly without kms_free_memory_entry
        # (the #1272 dynamic-BAR1 revoke-epoch rollback legitimately frees a fully
        # built entry through kms_free_memory_entry, so scope this to the page loop).
        alloc_fn = extract_function(ms, "static struct nv_rs_kms_memory *kms_alloc_memory(")
        page_loop = alloc_fn[
            alloc_fn.index("entry->mem.pages = kvcalloc("):
            alloc_fn.index("entry->mem.handle_id = (u64)atomic64_inc_return(")
        ]
        self.assertNotIn("kms_free_memory_entry(", page_loop)
        self.assertIn("__free_page(entry->mem.pages[j]);", page_loop)
        self.assertIn("if (nv_kms.readonly_probe && !readonly_probe)", drm_init)
        self.assertIn("readonly_probe = true;", drm_init)
        rm_free_fn = extract_function(ms, "static u32 kms_rm_free(")
        self.assertIn("cmd.status = 0xffffU;", rm_free_fn)

        # Scanout pinning & emergency quiesce on failed head disable / teardown
        teardown_ret = extract_function(drm, "static void nv_rs_drm_teardown_retained(")
        destroy_fn = extract_function(drm, "static void nv_rs_drm_destroy_device(")
        remove_fn = extract_function(drm, "static void nv_rs_drm_cb_gpu_remove(")
        postclose_fn = extract_function(drm, "static void nv_rs_drm_postclose(")
        self.assertIn("nv_kms.quiesce_device(", teardown_ret)
        self.assertIn("nv_rs_drm_teardown_retained(", destroy_fn)
        self.assertIn("nv_rs_drm_teardown_retained(", remove_fn)
        self.assertIn("drm_modeset_lock(&nv_crtc->base.mutex, NULL)", postclose_fn)
        self.assertIn("!nv_crtc->base.state->active", postclose_fn)
        stop_vbl_fn = extract_function(ms, "static void kms_stop_vblanks_and_irqs(")
        td_hw_fn = extract_function(ms, "static int kms_teardown_hw_client(")
        self.assertLess(
            stop_vbl_fn.index("mutex_unlock(&nv_rs_kms_lock);"),
            stop_vbl_fn.index("nv_rs_modeset_unregister_irq_callback("),
        )
        # #407 + Round-2: hw_quiescing stays true across kms_rm_free(h_client), root
        # RM_FREE refusal returns -EBUSY BEFORE freeing DMA backing or clearing h_client.
        self.assertLess(
            td_hw_fn.index("dev->hw_quiescing = true;"),
            td_hw_fn.index("kms_rm_free(h_client, 0, h_client);"),
        )
        self.assertLess(
            td_hw_fn.index("kms_rm_free(h_client, 0, h_client);"),
            td_hw_fn.index("return -EBUSY;"),
        )
        self.assertLess(
            td_hw_fn.index("return -EBUSY;"),
            td_hw_fn.index("dev->h_client = 0U;"),
        )
        self.assertLess(
            td_hw_fn.index("dev->h_client = 0U;"),
            td_hw_fn.index("iounmap(bar0);"),
        )
        # Round-2 R2-1: readonly_probe rejects DPMS writes before RM call & state update
        dpms_gsp_fn = extract_function(ms, "static int kms_set_monitor_power_gsp(")
        set_attr_fn = extract_function(ms, "static long nv_rs_modeset_set_dpy_attribute(")
        self.assertIn("if (readonly_probe)\n\t\treturn -EPERM;", dpms_gsp_fn)
        self.assertLess(
            set_attr_fn.index("if (readonly_probe)\n\t\t\treturn -EPERM;"),
            set_attr_fn.index("kms_set_monitor_power_gsp("),
        )
        self.assertLess(
            set_attr_fn.index("if (readonly_probe)\n\t\t\treturn -EPERM;"),
            set_attr_fn.index("nv_rs_nvkms_dpy_attr_set(rm_dev_id, req.dpy_id, 29u"),
        )
        # Round-2 R2-2: shutdown_done gates postclose teardown & release_prime_fb quiesce
        self.assertLess(
            destroy_fn.index("drm_atomic_helper_shutdown(nv_dev->dev);"),
            destroy_fn.index("WRITE_ONCE(nv_dev->shutdown_done, true);"),
        )
        self.assertLess(
            remove_fn.index("drm_atomic_helper_shutdown(dev);"),
            remove_fn.index("WRITE_ONCE(found->shutdown_done, true);"),
        )
        self.assertIn("READ_ONCE(nv_dev->shutdown_done)", postclose_fn)
        self.assertIn("READ_ONCE(nv_dev->shutdown_done)", rel_prime)
        # Round-2 R2-5: retained_prime_drain_lock serializes drains and release_prime_fb
        drain_fn = extract_function(drm, "static bool nv_rs_drain_retained_primes(")
        self.assertIn("retained_prime_drain_lock", drain_fn)
        self.assertIn("retained_prime_drain_lock", rel_prime)
        self.assertLess(
            drain_fn.index("mutex_unlock(&nv_dev->retained_prime_drain_lock);"),
            drain_fn.index("nv_rs_put_drained_primes(&to_put);"),
        )
        # Audit #438: teardown_retained_lock MUST be unlocked BEFORE dropping FB/GEM refs
        self.assertLess(
            teardown_ret.index("mutex_unlock(&nv_dev->teardown_retained_lock);"),
            teardown_ret.index("drm_framebuffer_put(old_fbs[i]);"),
        )
        self.assertLess(
            teardown_ret.index("mutex_unlock(&nv_dev->teardown_retained_lock);"),
            teardown_ret.index("nv_rs_put_drained_primes(&to_put);"),
        )
        # Round-2 R2-6 & R2-10: failed modeset preserves hw_active via hw_modeset_retry
        # and reserves win_pb BEFORE Core kickoff (no post-Core needs_modeset make_room)
        commit_fn = extract_function(ms, "static int kms_hw_commit_head(")
        self.assertNotIn("hs->hw_active = false;", commit_fn)
        self.assertIn("hs->hw_modeset_retry = true;", commit_fn)
        self.assertNotIn("if (needs_modeset &&\n\t\t    !nvdisp_pb_make_room(win_ctrl", commit_fn)
        # Round-2 R2-8: fallback VRAM rollback defers va.token instead of freeing while live
        alloc_fn = extract_function(ms, "static struct nv_rs_kms_memory *kms_alloc_memory(")
        self.assertIn("kms_defer_failed_rollback(dev, entry);", alloc_fn)
        # Round-2 R2-11: CRC capture records hw_crc_disarm_pending at arm and disarms via helper
        crc_fn = extract_function(ms, "static int kms_get_crc32(")
        self.assertIn("hs->hw_crc_disarm_pending = true;", crc_fn)
        self.assertIn("kms_hw_disarm_crc_sync(dev, head, hbase, core_ctrl)", crc_fn)
        # Round-2 R2-7 & R2-9 (Rust gsp_route.rs): fail-closed client free + disp_instmem_update sync
        gsp_route = (ROOT / "src/nvidia/kernel/gsp_route.rs").read_text(encoding="utf-8")
        self.assertIn("fn pre_free_modeset_client(", gsp_route)
        self.assertIn("sync_ctxdma_bind_inputs(node, client, h_ctxdma, node_update, ms_update);", gsp_route)
        self.assertIn("b.desc[1] = w1;", gsp_route)
        # Round-3 R3-1..R3-5 invariants:
        # R3-1 + R4-2: hw_teardown_unconfirmed checked BEFORE !hw_channels_ready no-op,
        # refuses MMIO while root RM_FREE is in flight (hw_quiescing) or after PCI remove
        self.assertLess(
            commit_fn.index("if (dev->hw_teardown_unconfirmed)"),
            commit_fn.index("if (!dev->hw_channels_ready"),
        )
        self.assertIn("if (commit->enable || dev->hw_quiescing)", commit_fn)
        self.assertIn("if (!dev->pci_removed && dev->disp_bar0 && dev->core_pb.cpu_va)", commit_fn)
        self.assertIn("if (dev->pci_removed)", commit_fn)
        stop_vbl_fn = extract_function(ms, "static void kms_stop_vblanks_and_irqs(")
        self.assertIn("if (!dev->pci_removed &&", stop_vbl_fn)
        cb_rem_fn = extract_function(ms, "static void nv_rs_ms_cb_remove(")
        self.assertLess(
            cb_rem_fn.index("up_read(&nv_rs_drm_lifecycle_rwsem);"),
            cb_rem_fn.index("mutex_lock(&nv_rs_kms_open_lock);"),
        )
        self.assertLess(
            cb_rem_fn.index("mutex_lock(&nv_rs_kms_open_lock);"),
            cb_rem_fn.index("mutex_lock(&nv_rs_kms_lock);"),
        )
        self.assertLess(
            cb_rem_fn.index("mutex_lock(&nv_rs_kms_lock);"),
            cb_rem_fn.index("dev->pci_removed = true;"),
        )
        self.assertIn("nv_rs_kms_closing_devices", cb_rem_fn)
        self.assertIn("nv_rs_kms_retained_devices", cb_rem_fn)
        # R4-1: nv_rs_drm_teardown_retained checks retained_prime_list under
        # retained_prime_drain_lock -> retained_prime_lock (no race with concurrent postclose drain)
        td_ret_fn = extract_function(drm, "static void nv_rs_drm_teardown_retained(")
        empty_chk = td_ret_fn.index("if (!list_empty(&nv_dev->retained_prime_list))")
        drain_lk = td_ret_fn.rindex("mutex_lock(&nv_dev->retained_prime_drain_lock);", 0, empty_chk)
        prime_lk = td_ret_fn.rindex("mutex_lock(&nv_dev->retained_prime_lock);", 0, empty_chk)
        self.assertLess(drain_lk, prime_lk)
        self.assertLess(prime_lk, empty_chk)
        # R3-2 & R3-3: separate deferred_free_list + autonomous backoff work canceled outside lock
        ms_close = extract_function(ms, "static void kms_close_device(")
        self.assertLess(
            ms_close.index("dev->deferred_free_closing = true;"),
            ms_close.index("cancel_delayed_work_sync(&dev->deferred_free_work);"),
        )
        self.assertLess(
            ms_close.index("mutex_unlock(&nv_rs_kms_lock);", ms_close.index("dev->deferred_free_closing = true;")),
            ms_close.index("cancel_delayed_work_sync(&dev->deferred_free_work);"),
        )
        # R3-4: shared rm_free_confirmed() treats OBJECT_NOT_FOUND/INVALID_CLIENT as completed free
        rm_conf_fn = gsp_route[gsp_route.index("fn rm_free_confirmed("):gsp_route.index("fn pre_free_modeset_client(")]
        self.assertIn("ST_OBJECT_NOT_FOUND", rm_conf_fn)
        self.assertIn("ST_INVALID_CLIENT", rm_conf_fn)
        pre_mem_fn = gsp_route[gsp_route.index("fn pre_free_modeset_gsp_mem("):gsp_route.index("fn has_modeset_ctx(")]
        self.assertIn("if rm_free_confirmed(r)", pre_mem_fn)
        # R3-5: nv_rs_drm_release sets releasing=true and never calls cancel_delayed_work_sync
        self.assertIn("WRITE_ONCE(nv_dev->releasing, true);", rel_fn)
        self.assertNotIn("cancel_delayed_work_sync(&nv_dev->retained_retry_work)", rel_fn)
        retry_work_fn = extract_function(drm, "static void nv_rs_retained_retry_work_fn(")
        self.assertLess(
            retry_work_fn.index("nv_rs_drm_teardown_retained(nv_dev);"),
            retry_work_fn.index("drm_dev_put(dev);"),
        )
        self.assertLess(
            retry_work_fn.index("drm_dev_put(dev);"),
            retry_work_fn.index("module_put(THIS_MODULE);"),
        )
        # Round-2 R2-12: fence_ctx_closing coordinates close cancel pass with fence creation
        prime_fence_fn = extract_function(drm, "static struct dma_fence *nv_rs_create_prime_fence(")
        sem_fence_fn = extract_function(drm, "static struct dma_fence *nv_rs_create_semsurf_fence(")
        close_fn_chk = extract_function(drm, "static void nv_rs_gem_close_object(")
        self.assertLess(
            close_fn_chk.index("nv_gem->fence_ctx_closing = true;"),
            close_fn_chk.index("nv_rs_cancel_active_fences(nv_gem)"),
        )
        for fn_body in (prime_fence_fn, sem_fence_fn):
            self.assertIn("ctx_gem->fence_ctx_closing", fn_body)
            self.assertLess(
                fn_body.index("list_add_tail(&nf->active_link, &nv_rs_active_fences);"),
                fn_body.index("queue_delayed_work(nv_rs_fence_wq, &nf->timeout_work,"),
            )
            self.assertLess(
                fn_body.index("queue_delayed_work(nv_rs_fence_wq, &nf->timeout_work,"),
                fn_body.index("spin_unlock_irqrestore(&nv_rs_active_fences_lock, flags);",
                              fn_body.index("list_add_tail(")),
            )
        # #407: nv_rs_drm_release drains retained pins both before and after
        # drm_mode_config_cleanup, and before nv_kms.close_device.
        first_td = rel_fn.index("nv_rs_drm_teardown_retained(nv_dev);")
        mc_clean = rel_fn.index("drm_mode_config_cleanup(dev);")
        second_td = rel_fn.index("nv_rs_drm_teardown_retained(nv_dev);", mc_clean)
        close_dev = rel_fn.index("nv_kms.close_device(nv_dev->kms_dev);")
        self.assertLess(first_td, mc_clean)
        self.assertLess(mc_clean, second_td)
        self.assertLess(second_td, close_dev)

        # Round-4 / Round-5: atomic_commit_tail retires latched FBs, native abandon_memory
        # hands off to deferred_free_list, and kms_open_device rejects retiring sessions
        self.assertIn(".atomic_commit_tail = nv_rs_atomic_commit_tail,", drm)
        self.assertIn("dev->mode_config.helper_private = &nv_rs_mode_config_helper_funcs;", drm)
        self.assertIn("nv_rs_abandon_kms_mem(nv_dev, nv_gem->kms_mem);", drm)
        rel_prime_fn = extract_function(drm, "static void nv_rs_release_prime_fb(")
        self.assertIn("nv_kms.free_memory(nv_dev->kms_dev, nv_fb->prime_kms_mem)", rel_prime_fn)
        quiesce_fn = extract_function(ms, "static int kms_quiesce_device(")
        self.assertIn("dev->hw_retired = true;", quiesce_fn)
        # KAPI ABI v2 version + size negotiation
        ops_v2 = extract_function(ms, "int nv_rs_kms_get_ops_v2(")
        self.assertIn("abi_version != NV_RS_KMS_OPS_ABI_VERSION", ops_v2)
        self.assertIn("ops_size != (u32)sizeof(*out_ops)", ops_v2)
        self.assertIn("return -EPROTO;", ops_v2)

        # Teardown safety: closing last handle of private fence context cancels active fences
        self.assertIn(".close        = nv_rs_gem_close_object,", drm)
        close_fn = extract_function(drm, "static void nv_rs_gem_close_object(")
        self.assertIn("nv_rs_cancel_active_fences(nv_gem)", close_fn)
        self.assertIn("flush_workqueue(nv_rs_fence_wq)", close_fn)
        self.assertIn("nv_rs_cancel_active_fences(NULL);", exit_fn)

        # D1b EGL scanout: do not advertise supports_semsurf on real PCI GPUs without 0x00da HW semsurf
        dev_info_fn = extract_function(drm, "static int nv_rs_ioctl_get_dev_info(")
        self.assertIn("p->supports_semsurf = (nv_dev->gpu_id == 0) ? 1 : 0;", dev_info_fn)

        # R620 ALLOC_MEMORY v30_0A wired in Ga10xGpu::rm_alloc_memory_contiguous
        ga10x_rs = (ROOT / "src" / "nvidia" / "kernel" / "ga10x.rs").read_text(encoding="utf-8")
        self.assertIn("AllocMemoryVersion::from_driver_version", ga10x_rs)
        self.assertIn("hdr.encode_versioned(ver,", ga10x_rs)

        # Stock nvReadCRC32Evo parity: never arm CRC continuously in modeset; arm+stop one-shot in kms_get_crc32
        # with Blackwell (>= 0xc97d) guard and sticky interlock clearing on every Core/Window UPDATE.
        commit_fn = extract_function(ms, "static int kms_hw_commit_head(")
        self.assertIn("if (readonly_probe)\n\t\treturn -EPERM;", commit_fn)
        self.assertNotIn("NVDISP_HEAD_SET_CRC_CONTROL", commit_fn)
        self.assertNotIn("NVDISP_HEAD_SET_CONTEXT_DMA_CRC", commit_fn)
        self.assertNotIn("NVDISP_CORE_UPDATE", commit_fn)
        self.assertNotIn("NVDISP_WIN_UPDATE", commit_fn)
        self.assertIn("kms_hw_push_core_update(dev, 0U, 0U);", commit_fn)
        self.assertIn("kms_hw_push_win_update(dev, head, 0U, 0U);", commit_fn)
        # C57D..C87D FP16 pipeline invariants in modeset + open/close lifecycle
        self.assertIn("kms_hw_attach_window_owner(dev, head, core_ctrl)", commit_fn)
        self.assertIn("kms_hw_blank_window_sync(dev, head, win_ctrl, true)", commit_fn)
        self.assertIn("NVDISP_HEAD_SET_CTX_OLUT", commit_fn)
        self.assertIn("NVDISP_WIN_SET_CTX_ILUT", commit_fn)
        self.assertIn("nvdisp_win_present_control(!ilut_changing &&", commit_fn)
        open_fn = extract_function(ms, "static int kms_open_device(")
        self.assertIn("kms_init_default_lut(dev);", open_fn)
        self.assertIn("!existing->hw_retired &&", open_fn)
        self.assertIn("!existing->hw_quiescing && !existing->hw_teardown_unconfirmed", open_fn)
        close_fn = extract_function(ms, "static void kms_close_device(")
        self.assertLess(
            close_fn.index("dev->default_lut = NULL;"),
            close_fn.index("kms_free_memory_entry(dev, entry)"),
        )
        crc_fn = extract_function(ms, "static int kms_get_crc32(")
        disarm_crc_fn = extract_function(ms, "static bool kms_hw_disarm_crc_sync(")
        self.assertIn("NVDISP_HEAD_SET_CONTEXT_DMA_CRC", crc_fn)
        self.assertIn("NVDISP_HEAD_SET_CRC_CONTROL", crc_fn)
        self.assertIn("dev->caps.core_channel_class >= 0xc97dU", crc_fn)
        self.assertEqual(crc_fn.count("kms_hw_push_core_update(dev, 0U, 0U);"), 1)
        self.assertEqual(disarm_crc_fn.count("kms_hw_push_core_update(dev, 0U, 0U);"), 1)
        cur_img_fn = extract_function(ms, "static long nv_rs_modeset_set_cursor_image(")
        self.assertIn("kms_hw_push_core_update(kms_dev, 0U, 0U);", cur_img_fn)
        self.assertNotIn("NVDISP_CORE_UPDATE", cur_img_fn)
        lut_fn = extract_function(ms, "static long nv_rs_modeset_set_lut(")
        self.assertIn("kms_hw_push_core_update(kms_dev, 0U, 0U);", lut_fn)
        self.assertNotIn("NVDISP_CORE_UPDATE", lut_fn)

    def test_identity_lut_fp16_and_unorm16_compiled_c(self):
        """Compile nvdisp_unorm10_to_fp16, nvdisp_olut_unorm16, kms_write_lut_entry, and
        kms_init_default_lut and verify all 1024 FP16 entries bit-exact vs IEEE-754 binary16."""
        ms = MODESET_C.read_text(encoding="utf-8")
        defines = "\n".join(line for line in ms.splitlines() if line.startswith("#define NVDISP_LUT_"))
        fp16_fn = extract_function(ms, "static inline u16 nvdisp_unorm10_to_fp16(")
        olut_fn = extract_function(ms, "static inline u16 nvdisp_olut_unorm16(")
        wr_fn = extract_function(ms, "static inline void kms_write_lut_entry(")
        init_fn = extract_function(ms, "static void kms_init_default_lut(struct nv_rs_kms_device *dev)\n{")

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem

{defines}

struct nv_rs_kms_memory {{
    u8 is_vidmem;
    u32 rm_ctxdma_handle;
    u64 bar1_phys;
    u64 size;
}};
struct nv_rs_kms_device {{
    struct nv_rs_kms_memory *default_lut;
}};

static u8 fake_vram[0x4200];
static struct nv_rs_kms_memory fake_mem;
static int alloc_calls, free_calls, ioremap_calls, iounmap_calls, wmb_calls;
static bool fail_alloc, fail_ioremap;

static inline void writel(u32 v, volatile void *addr) {{
    memcpy((void *)addr, &v, sizeof(v));
}}
static inline u32 readl(const volatile void *addr) {{
    u32 v;
    memcpy(&v, (const void *)addr, sizeof(v));
    return v;
}}
static inline void wmb(void) {{ wmb_calls++; }}
static void *ioremap_wc(u64 phys, unsigned long sz) {{
    (void)phys; (void)sz;
    ioremap_calls++;
    return fail_ioremap ? NULL : (void *)fake_vram;
}}
static void iounmap(void *va) {{ (void)va; iounmap_calls++; }}

static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *dev, u64 size,
                                                 u8 bl, u8 comp, u32 flags) {{
    (void)dev; (void)bl; (void)comp; (void)flags;
    alloc_calls++;
    if (fail_alloc) return NULL;
    fake_mem.size = size;
    return &fake_mem;
}}
static void kms_abandon_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {{
    (void)dev; (void)mem;
    free_calls++;
}}

{fp16_fn}
{olut_fn}
{wr_fn}
{init_fn}

u16 eval_fp16(u32 i) {{ return nvdisp_unorm10_to_fp16(i); }}
u16 eval_olut(u32 i) {{ return nvdisp_olut_unorm16(i); }}

int run_lut_init_tests(u16 *out_base_rgb, u16 *out_olut_rgb) {{
    struct nv_rs_kms_device dev;
    u32 i;

    /* 1. Happy path: populates base[0..1028] @ 0x0000 and output[0..1028] @ 0x2100 */
    memset(&dev, 0, sizeof(dev));
    memset(fake_vram, 0xaa, sizeof(fake_vram));
    memset(&fake_mem, 0, sizeof(fake_mem));
    fake_mem.is_vidmem = 1;
    fake_mem.rm_ctxdma_handle = 0xa0001U;
    fake_mem.bar1_phys = 0x10000000ULL;
    alloc_calls = free_calls = ioremap_calls = iounmap_calls = wmb_calls = 0;
    fail_alloc = fail_ioremap = false;

    kms_init_default_lut(&dev);
    if (dev.default_lut != &fake_mem) return 1;
    if (alloc_calls != 1 || free_calls != 0 || ioremap_calls != 1 || iounmap_calls != 1 || wmb_calls != 1)
        return 2;
    for (i = 0; i < NVDISP_LUT_TOTAL_ENTRIES; i++) {{
        u16 b[4], o[4];
        memcpy(b, fake_vram + i * 8U, sizeof(b));
        memcpy(o, fake_vram + NVDISP_LUT_OLUT_BYTE_OFFSET + i * 8U, sizeof(o));
        if (b[0] != b[1] || b[0] != b[2] || b[3] != 0U) return 3;
        if (o[0] != o[1] || o[0] != o[2] || o[3] != 0U) return 4;
        out_base_rgb[i] = b[0];
        out_olut_rgb[i] = o[0];
    }}

    /* 2. ioremap_wc failure releases allocated VRAM without leaking */
    memset(&dev, 0, sizeof(dev));
    alloc_calls = free_calls = ioremap_calls = iounmap_calls = 0;
    fail_ioremap = true;
    kms_init_default_lut(&dev);
    if (dev.default_lut != NULL || alloc_calls != 1 || free_calls != 1 || iounmap_calls != 0)
        return 5;

    /* 3. Non-vidmem fallback releases allocation cleanly */
    memset(&dev, 0, sizeof(dev));
    fake_mem.is_vidmem = 0;
    alloc_calls = free_calls = ioremap_calls = iounmap_calls = 0;
    fail_ioremap = false;
    kms_init_default_lut(&dev);
    if (dev.default_lut != NULL || alloc_calls != 1 || free_calls != 1 || ioremap_calls != 0)
        return 6;

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "identity_lut.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(lib_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.eval_fp16.argtypes = [ctypes.c_uint32]
            lib.eval_fp16.restype = ctypes.c_uint16
            lib.eval_olut.argtypes = [ctypes.c_uint32]
            lib.eval_olut.restype = ctypes.c_uint16
            lib.run_lut_init_tests.argtypes = [
                ctypes.POINTER(ctypes.c_uint16),
                ctypes.POINTER(ctypes.c_uint16),
            ]
            lib.run_lut_init_tests.restype = ctypes.c_int

            # Verify every single 0..1023 entry bit-for-bit against IEEE-754 binary16(i / 1024.0)
            for i in range(1024):
                expected_fp16 = struct.unpack("<H", struct.pack("<e", i / 1024.0))[0]
                self.assertEqual(lib.eval_fp16(i), expected_fp16, f"FP16 mismatch at i={i}")
                self.assertEqual(lib.eval_olut(i), i << 6, f"OLUT mismatch at i={i}")
            self.assertEqual(lib.eval_fp16(0), 0x0000)
            self.assertEqual(lib.eval_fp16(1), 0x1400)
            self.assertEqual(lib.eval_fp16(512), 0x3800)
            self.assertEqual(lib.eval_fp16(1023), 0x3BFE)
            self.assertEqual(lib.eval_olut(1023), 0xFFC0)

            base_arr = (ctypes.c_uint16 * 1029)()
            olut_arr = (ctypes.c_uint16 * 1029)()
            self.assertEqual(lib.run_lut_init_tests(base_arr, olut_arr), 0)
            for h in range(4):
                self.assertEqual(base_arr[h], 0)
                self.assertEqual(olut_arr[h], 0)
            for i in range(1024):
                self.assertEqual(base_arr[4 + i], lib.eval_fp16(i))
                self.assertEqual(olut_arr[4 + i], i << 6)
            self.assertEqual(base_arr[1028], 0x3BFE)
            self.assertEqual(olut_arr[1028], 0xFFC0)

    def test_hw_disable_head_sequence_compiled_c(self):
        """Compile sequential non-interlocked kms_hw_disable_head + kms_hw_blank_window_sync
        + kms_hw_attach_window_owner + cursor/update helpers and assert exact AD102 sequence."""
        ms = MODESET_C.read_text(encoding="utf-8")
        defines = "\n".join(
            line
            for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_CHANNEL_STRIDE")
        )
        size_fn = extract_function(ms, "static u32 nvdisp_cursor_size_code(")
        ctrl_dis_fn = extract_function(ms, "static u32 nvdisp_cursor_ctrl_disabled(")
        cursor_fn = extract_function(ms, "static void kms_hw_push_cursor_core(")
        pctl_fn = extract_function(ms, "static inline u32 nvdisp_win_present_control(")
        core_upd_fn = extract_function(ms, "static void kms_hw_push_core_update(")
        win_upd_fn = extract_function(ms, "static void kms_hw_push_win_update(")
        poll_fn = extract_function(ms, "static bool nvdisp_poll_armed_eq(")
        attach_fn = extract_function(ms, "static bool kms_hw_attach_window_owner(")
        blank_fn = extract_function(ms, "static bool kms_hw_blank_window_sync(")
        disarm_crc_fn = extract_function(ms, "static bool kms_hw_disarm_crc_sync(")
        disable_fn = extract_function(ms, "static int kms_hw_disable_head(")

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem
#define EBUSY 16
#define NV_RS_KMS_MAX_HEADS 4U

{defines}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
struct nv_rs_kms_memory {{ u8 is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; }};
struct nv_rs_kms_head_commit {{ struct nv_rs_kms_memory *cursor_mem; u32 cursor_w; }};
struct nv_rs_kms_head_state {{
    bool hw_active;
    bool hw_modeset_retry;
    bool hw_win_owned;
    bool hw_win_blanked;
    bool hw_disable_pending;
    bool hw_ilut_armed;
    bool hw_crc_disarm_pending;
    bool hw_win_latch_pending;
    bool hw_cur_latch_pending;
    bool crc_notifier_ready;
    u32 hw_dpy_id;
    u32 hw_sor;
    u32 hw_sor_proto;
    u64 hw_cursor_handle_id;
    u32 hw_cursor_w;
    u32 hw_fb_format;
    u32 hw_mode;
}};
struct nv_rs_kms_device {{
    struct {{ u32 core_channel_class; u32 window_channel_class; u32 max_sors; }} caps;
    void *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};

struct push_rec {{ int is_win; u32 method; u32 data; }};
static struct push_rec log_buf[128];
static int log_len;
static int win_idle_calls, core_idle_calls, mon_power_off_calls;
static int core_kickoffs, win_kickoffs;
static u32 last_core_room, last_win_room;
static bool fail_core_room, fail_win_room, freeze_armed_iso, fail_core_idle;
static int dummy_core_ctrl, dummy_win_ctrl, dummy_pb;
static u8 fake_bar0[0x15000];

static inline u32 readl(const volatile void *addr) {{
    u32 v;
    memcpy(&v, (const void *)addr, sizeof(v));
    return v;
}}
static inline void write_bar0_u32(u32 off, u32 v) {{
    memcpy(fake_bar0 + off, &v, sizeof(v));
}}
static inline void usleep_range(unsigned long a, unsigned long b) {{ (void)a; (void)b; }}

static bool nvdisp_pb_make_room(void __iomem *ctrl, struct nv_rs_modeset_dma_buf *pb,
                                u32 *put, u32 need) {{
    (void)pb; (void)put;
    if (ctrl == &dummy_core_ctrl) {{
        last_core_room = need;
        return !fail_core_room;
    }}
    last_win_room = need;
    return !fail_win_room;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    if (log_len < 128) {{
        log_buf[log_len].is_win = (pb != NULL && pb->cpu_va == (void *)2);
        log_buf[log_len].method = m;
        log_buf[log_len].data = d;
        log_len++;
    }}
    *put += 8U;
}}
static void nvdisp_pb_kickoff(void __iomem *ctrl, u32 put) {{
    (void)put;
    if (ctrl == &dummy_core_ctrl) {{
        core_kickoffs++;
    }} else {{
        win_kickoffs++;
        /* Emulate Window latch into ARMED registers unless frozen by timeout test */
        if (!freeze_armed_iso) {{
            int i;
            for (i = 0; i < log_len; i++) {{
                if (log_buf[i].is_win) {{
                    u32 m = log_buf[i].method;
                    if (m == NVDISP_WIN_SET_CTX_DMA_ISO0 ||
                        m == NVDISP_WIN_SET_SURF_LO_ISO0 ||
                        m == NVDISP_WIN_SET_CTX_ILUT ||
                        m == NVDISP_WIN_SET_COMP_CONTROL) {{
                        write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + m, log_buf[i].data);
                        write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + 2U * NV_UDISP_CHANNEL_STRIDE + m,
                                       log_buf[i].data);
                    }}
                }}
            }}
        }}
    }}
}}
static bool nvdisp_pb_wait_idle(void __iomem *ctrl, u32 put) {{
    (void)put;
    if (ctrl == &dummy_win_ctrl) {{
        win_idle_calls++;
        return true;
    }}
    core_idle_calls++;
    return !fail_core_idle;
}}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *dev, u32 dpy, bool on) {{
    (void)dev; (void)dpy;
    if (!on) mon_power_off_calls++;
    return 0;
}}

{size_fn}
{ctrl_dis_fn}
{cursor_fn}
{pctl_fn}
{core_upd_fn}
{win_upd_fn}
{poll_fn}
{attach_fn}
{blank_fn}
{disarm_crc_fn}
{disable_fn}

static int find_rec(int is_win, u32 method, u32 *out_data) {{
    int i;
    for (i = 0; i < log_len; i++) {{
        if (log_buf[i].is_win == is_win && log_buf[i].method == method) {{
            if (out_data) *out_data = log_buf[i].data;
            return i;
        }}
    }}
    return -1;
}}

static void reset_counters(void) {{
    log_len = 0;
    win_idle_calls = 0;
    core_idle_calls = 0;
    mon_power_off_calls = 0;
    core_kickoffs = 0;
    win_kickoffs = 0;
    last_core_room = 0;
    last_win_room = 0;
    fail_core_room = false;
    fail_win_room = false;
    freeze_armed_iso = false;
    fail_core_idle = false;
}}

int run_tests(void) {{
    struct nv_rs_kms_device dev;
    u32 val = 0;
    int idx_win_iso, idx_win_ilut, idx_win_pctl, idx_win_ilk, idx_win_wilk, idx_win_upd;
    int idx_cur_ctx0, idx_olut, idx_sor, idx_dpy, idx_core_ilk, idx_core_wilk, idx_core_upd;

    /* 1. Ada C77D/C67E sequential non-interlocked 2-step disable:
     *    Window blank (ISO0=0, ILUT=0, NON_TEARING, interlock=0) -> ARMED poll ->
     *    Core detach (cursor=0, OLUT=0, SOR=0, DISPLAY_ID0=0, interlock=0). */
    memset(&dev, 0, sizeof(dev));
    memset(fake_bar0, 0, sizeof(fake_bar0));
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = fake_bar0;
    dev.core_pb.cpu_va = &dummy_pb;
    dev.win_pb[0].cpu_va = (void *)2;
    dev.win_ready[0] = true;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_win_owned = true;
    dev.heads[0].hw_ilut_armed = true;
    dev.heads[0].crc_notifier_ready = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_sor = 2U;
    dev.heads[0].hw_sor_proto = 8U; /* DP_A */
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xa0005U);
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_ILUT, 0xa0001U);
    reset_counters();

    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 1;
    if (last_core_room < 144U || last_win_room < 128U) return 2;
    if (core_kickoffs != 1 || win_kickoffs != 1) return 3;
    if (win_idle_calls != 1 || core_idle_calls != 1 || mon_power_off_calls != 1) return 4;

    /* Step 1: Window blank MUST run BEFORE Core detach, non-interlocked, with NON_TEARING */
    idx_win_iso = find_rec(1, NVDISP_WIN_SET_CTX_DMA_ISO0, &val);
    if (idx_win_iso < 0 || val != 0U) return 5;
    idx_win_ilut = find_rec(1, NVDISP_WIN_SET_CTX_ILUT, &val);
    if (idx_win_ilut <= idx_win_iso || val != 0U) return 6;
    idx_win_pctl = find_rec(1, NVDISP_WIN_SET_CONTROL, &val);
    if (idx_win_pctl <= idx_win_ilut || val != NVDISP_WIN_PRESENT_MIN_INTERVAL_1) return 7;
    idx_win_ilk = find_rec(1, NVDISP_WIN_SET_INTERLOCK_FLAGS, &val);
    if (idx_win_ilk <= idx_win_pctl || val != 0U) return 8;
    idx_win_wilk = find_rec(1, NVDISP_WIN_SET_WIN_INTERLOCK_FLAGS, &val);
    if (idx_win_wilk <= idx_win_ilk || val != 0U) return 9;
    idx_win_upd = find_rec(1, NVDISP_WIN_UPDATE, &val);
    if (idx_win_upd <= idx_win_wilk || val != NVDISP_WIN_UPDATE_RELEASE_ELV_TRUE) return 10;

    /* Step 2: Core detach AFTER Window blank: cursor=0, OLUT=0, SOR=0, DPY=0, interlock=0 */
    idx_cur_ctx0 = find_rec(0, 0x2000U + NVDISP_HEAD_SET_CTX_CURSOR0, &val);
    if (idx_cur_ctx0 <= idx_win_upd || val != 0U) return 11;
    idx_olut = find_rec(0, 0x2000U + NVDISP_HEAD_SET_CTX_OLUT, &val);
    if (idx_olut <= idx_cur_ctx0 || val != 0U) return 12;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, NULL) >= 0) return 13;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_CRC_CONTROL, NULL) >= 0) return 14;
    idx_sor = find_rec(0, NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U, &val);
    if (idx_sor <= idx_olut || val != 0U) return 15;
    idx_dpy = find_rec(0, 0x2000U + NVDISP_HEAD_SET_DISPLAY_ID0, &val);
    if (idx_dpy <= idx_sor || val != 0U) return 16;
    if (find_rec(0, NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_FMT_BOUNDS_OFF, NULL) >= 0) return 17;
    if (find_rec(0, NVDISP_CORE_WIN_SET_CTRL_BASE + NVDISP_CORE_WIN_USAGE_BOUNDS_OFF, NULL) >= 0) return 18;
    if (find_rec(0, NVDISP_CORE_WIN_SET_CTRL_BASE, NULL) >= 0) return 19;
    idx_core_ilk = find_rec(0, NVDISP_CORE_SET_INTERLOCK_FLAGS, &val);
    if (idx_core_ilk <= idx_dpy || val != 0U) return 20;
    idx_core_wilk = find_rec(0, NVDISP_CORE_SET_WIN_INTERLOCK_FLAGS, &val);
    if (idx_core_wilk <= idx_core_ilk || val != 0U) return 21;
    idx_core_upd = find_rec(0, NVDISP_CORE_UPDATE, &val);
    if (idx_core_upd <= idx_core_wilk || val != NVDISP_CORE_UPDATE_RELEASE_ELV_TRUE) return 22;
    if (dev.heads[0].hw_active || dev.heads[0].hw_ilut_armed || !dev.heads[0].hw_win_owned ||
        dev.heads[0].hw_dpy_id != 0 || dev.heads[0].hw_sor != 0) return 23;

    /* 2. Already-disabled head returns 0 without emitting methods */
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 24;
    if (log_len != 0 || core_kickoffs != 0 || win_kickoffs != 0) return 25;

    /* 3. ARMED Window poll timeout aborts BEFORE Core kickoff with -EBUSY */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_ilut_armed = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xa0005U);
    reset_counters();
    freeze_armed_iso = true;
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != -EBUSY) return 26;
    if (win_kickoffs != 1 || core_kickoffs != 0 || !dev.heads[0].hw_active) return 27;

    /* 4. Shared SOR (MST): detaching head 2 preserves head 1 bit & protocol */
    dev.heads[0].hw_active = false;
    dev.win_pb[2].cpu_va = (void *)2;
    dev.win_ready[2] = true;
    dev.heads[2].hw_active = true;
    dev.heads[2].hw_dpy_id = 0x0800U;
    dev.heads[2].hw_sor = 1U;
    dev.heads[2].hw_sor_proto = 8U;
    dev.heads[1].hw_active = true;
    dev.heads[1].hw_sor = 1U;
    dev.heads[1].hw_sor_proto = 8U;
    reset_counters();
    if (kms_hw_disable_head(&dev, 2, 0x2800U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 28;
    if (find_rec(0, NVDISP_CORE_SOR_SET_CTRL_BASE + 1U * 0x20U, &val) < 0 ||
        val != ((8U << 8) | (1U << 1))) return 29;
    if (find_rec(0, NVDISP_CORE_SET_WIN_INTERLOCK_FLAGS, &val) < 0 || val != 0U) return 30;

    /* 5. No window channel ready -> skips Window blank, detaches Core non-interlocked */
    dev.win_ready[0] = false;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_sor = 0U;
    dev.heads[1].hw_active = false;
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 31;
    if (core_kickoffs != 1 || win_kickoffs != 0 || core_idle_calls != 1 || win_idle_calls != 0) return 32;

    /* 6. Modeset Step 0 (attach window owner) + Step 1 (blank + clear bypass 0x02ec=0x10) */
    dev.win_ready[0] = true;
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_COMP_CONTROL, NVDISP_WIN_COMP_BYPASS_BIT);
    reset_counters();
    if (!kms_hw_attach_window_owner(&dev, 0, &dummy_core_ctrl)) return 33;
    if (find_rec(0, NVDISP_CORE_WIN_SET_CTRL_BASE, &val) < 0 || val != 0U) return 34;
    if (core_kickoffs != 1 || core_idle_calls != 1) return 35;
    reset_counters();
    if (!kms_hw_blank_window_sync(&dev, 0, &dummy_win_ctrl, true)) return 36;
    if (find_rec(1, NVDISP_WIN_SET_COMP_CONTROL, &val) < 0 || val != NVDISP_WIN_COMP_CTRL_DEPTH_1) return 37;
    if (find_rec(1, NVDISP_WIN_SET_COMP_CONST_ALPHA, &val) < 0 || val != NVDISP_WIN_COMP_CONST_ALPHA_OPAQUE) return 38;
    if (find_rec(1, NVDISP_WIN_SET_COMP_FACTOR_SELECT, &val) < 0 || val != NVDISP_WIN_COMP_FACTOR_OPAQUE) return 39;
    if ((readl(fake_bar0 + NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_COMP_CONTROL) & NVDISP_WIN_COMP_BYPASS_BIT) != 0U)
        return 40;

    /* 7. Blackwell C97D/C97E clears 64-bit ISO & cursor addresses without pre-C9 ILUT/OLUT */
    dev.caps.core_channel_class = 0xc97dU;
    dev.caps.window_channel_class = 0xc97eU;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_disable_pending = false;
    dev.heads[0].hw_dpy_id = 0x2000U;
    dev.heads[0].hw_sor = 0U;
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_SURF_LO_ISO0, 0x1005U);
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 41;
    if (find_rec(1, NVDISP_WIN_SET_SURF_HI_ISO0, &val) < 0 || val != 0U) return 42;
    if (find_rec(1, NVDISP_WIN_SET_SURF_LO_ISO0, &val) < 0 || val != 0U) return 43;
    if (find_rec(1, NVDISP_WIN_SET_CTX_ILUT, NULL) >= 0) return 44;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_CTX_OLUT, NULL) >= 0) return 45;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_CUR_ADDR_LO, &val) < 0 || val != 0U) return 46;

    /* 8. Core wait_idle timeout preserves pending detach state; retry reissues Core detach */
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_disable_pending = false;
    dev.heads[0].hw_ilut_armed = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_sor = 2U;
    dev.heads[0].hw_sor_proto = 8U;
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xa0005U);
    write_bar0_u32(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_ILUT, 0xa0001U);
    reset_counters();
    fail_core_idle = true;
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != -EBUSY) return 47;
    if (win_kickoffs != 1 || core_kickoffs != 1 || mon_power_off_calls != 0) return 48;
    if (!dev.heads[0].hw_active || !dev.heads[0].hw_win_blanked || !dev.heads[0].hw_disable_pending ||
        dev.heads[0].hw_dpy_id != 0x0800U || dev.heads[0].hw_sor != 2U)
        return 49;
    /* Retry: Window is already confirmed blanked -> skip Step 1, reissue Core detach & finish */
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 50;
    if (win_kickoffs != 0 || core_kickoffs != 1 || mon_power_off_calls != 1) return 51;
    if (find_rec(0, NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U, &val) < 0 || val != 0U) return 52;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_DISPLAY_ID0, &val) < 0 || val != 0U) return 53;
    if (dev.heads[0].hw_active || dev.heads[0].hw_win_blanked || dev.heads[0].hw_disable_pending ||
        dev.heads[0].hw_dpy_id != 0)
        return 54;

    /* 9. Pending one-shot CRC disarm completes idle BEFORE Core detach; failure aborts before detach */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_win_blanked = true;
    dev.heads[0].hw_crc_disarm_pending = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_sor = 2U;
    dev.heads[0].hw_sor_proto = 8U;
    reset_counters();
    fail_core_room = true;
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != -EBUSY) return 55;
    if (!dev.heads[0].hw_crc_disarm_pending || !dev.heads[0].hw_disable_pending || core_kickoffs != 0)
        return 56;
    /* CRC disarm kicks off, then its wait_idle fails -> NO detach submission emitted */
    reset_counters();
    fail_core_idle = true;
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != -EBUSY) return 57;
    if (!dev.heads[0].hw_crc_disarm_pending || !dev.heads[0].hw_disable_pending ||
        !dev.heads[0].hw_active || core_kickoffs != 1 || core_idle_calls != 1)
        return 58;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, &val) < 0 || val != 0U) return 59;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_CRC_CONTROL, &val) < 0 || val != 0U) return 60;
    if (find_rec(0, 0x2000U + NVDISP_HEAD_SET_DISPLAY_ID0, NULL) >= 0) return 61;
    if (find_rec(0, NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U, NULL) >= 0) return 62;
    /* Retry: CRC disarm reaches idle first (kickoff 1), then Core detach runs (kickoff 2) */
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 63;
    if (dev.heads[0].hw_crc_disarm_pending || dev.heads[0].hw_active ||
        core_kickoffs != 2 || core_idle_calls != 2)
        return 64;
    {{
        int idx_crc_ctx = find_rec(0, 0x2000U + NVDISP_HEAD_SET_CONTEXT_DMA_CRC, &val);
        int idx_crc_ctl = find_rec(0, 0x2000U + NVDISP_HEAD_SET_CRC_CONTROL, &val);
        int idx_dpy_det = find_rec(0, 0x2000U + NVDISP_HEAD_SET_DISPLAY_ID0, &val);
        int idx_sor_det = find_rec(0, NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U, &val);
        if (idx_crc_ctx < 0 || idx_crc_ctl < 0 || idx_dpy_det < 0 || idx_sor_det < 0) return 65;
        if (idx_crc_ctx >= idx_dpy_det || idx_crc_ctl >= idx_dpy_det ||
            idx_crc_ctl >= idx_sor_det)
            return 66;
    }}

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            lib_path = Path(tmp) / "disable_head.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(lib_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(lib_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

    def test_kapi_ops_abi_negotiation_and_scanout_pin_compiled_c(self):
        """Compile nv_rs_kms_get_ops_v2 against nv_rs_kms_abi.h AND DRM scanout-pin
        helpers to verify version/size refusal and failed-disable FB retention."""
        ms = MODESET_C.read_text(encoding="utf-8")
        drm = DRM_C.read_text(encoding="utf-8")
        ops_v2_fn = extract_function(ms, "int nv_rs_kms_get_ops_v2(")
        drm_init_fn = extract_function(drm, "static int __init nv_rs_drm_init(")
        ro_start = drm_init_fn.index("if (readonly_probe && !nv_kms.readonly_probe)")
        ro_end = drm_init_fn.index("nv_rs_fence_wq =", ro_start)
        drm_ro_snippet = drm_init_fn[ro_start:ro_end]
        put_ret_fn = extract_function(drm, "static void nv_rs_put_retiring_fbs(")
        has_pin_fn = extract_function(drm, "static bool nv_rs_crtc_has_pinned_fbs(")
        has_ret_fn = extract_function(drm, "static bool nv_rs_crtc_has_retiring_fbs(")
        crtc_chk_fn = extract_function(drm, "static int nv_rs_crtc_atomic_check(")
        drain_ret_fn = extract_function(drm, "static void nv_rs_crtc_drain_retiring_fbs_locked(")
        try_ret_fn = extract_function(drm, "static int nv_rs_crtc_try_retire_latched(")
        ret_flush_fn = extract_function(drm, "static void nv_rs_crtc_retire_on_flush(")
        swap_fn = extract_function(drm, "static void nv_rs_crtc_swap_pinned_fbs(")
        dis_col_fn = extract_function(drm, "static int nv_rs_crtc_try_hw_disable_collect(")
        dis_fn = extract_function(drm, "static int nv_rs_crtc_try_hw_disable(")
        flush_fn = extract_function(drm, "static void nv_rs_crtc_atomic_flush(")
        td_fn = extract_function(drm, "static void nv_rs_drm_teardown_retained(")

        ops_harness = f"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
#ifndef __aligned
#define __aligned(x) __attribute__((__aligned__(x)))
#endif
#define pr_err(...) ((void)0)
#define pr_info(...) ((void)0)
struct page;
#include "{KMS_ABI_H}"
static bool readonly_probe = true;
static int eval_drm_ro_inherit(bool drm_ro, u8 kms_ro, bool *out_ro) {{
    struct nv_rs_kms_ops nv_kms = {{ .readonly_probe = kms_ro }};
    bool readonly_probe = drm_ro;
    {drm_ro_snippet}
    *out_ro = readonly_probe;
    return 0;
}}
static u32 kms_enumerate_gpus(u32 *a, u32 b) {{ (void)a; (void)b; return 0; }}
static int kms_set_drm_callbacks(const struct nv_rs_kms_drm_callbacks *c) {{ (void)c; return 0; }}
static int kms_open_device(u32 a, struct nv_rs_kms_device **b) {{ (void)a; (void)b; return 0; }}
static void kms_close_device(struct nv_rs_kms_device *d) {{ (void)d; }}
static int kms_get_gpu_caps(struct nv_rs_kms_device *d, struct nv_rs_kms_gpu_caps *c) {{ (void)d; (void)c; return 0; }}
static int kms_query_connectors(struct nv_rs_kms_device *d, struct nv_rs_kms_connector_info *c, u32 m, u32 *o) {{ (void)d; (void)c; (void)m; (void)o; return 0; }}
static int kms_get_edid(struct nv_rs_kms_device *d, u32 i, u8 *b, u32 l, u32 *o) {{ (void)d; (void)i; (void)b; (void)l; (void)o; return 0; }}
static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *d, u64 s, u8 b, u8 c, u32 f) {{ (void)d; (void)s; (void)b; (void)c; (void)f; return NULL; }}
static struct nv_rs_kms_memory *kms_import_memory(struct nv_rs_kms_device *d, u64 h, u64 s) {{ (void)d; (void)h; (void)s; return NULL; }}
static struct nv_rs_kms_memory *kms_import_memory_fd(struct nv_rs_kms_device *d, u32 f, u64 s, u8 v) {{ (void)d; (void)f; (void)s; (void)v; return NULL; }}
static int kms_export_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m, u64 *o) {{ (void)d; (void)m; (void)o; return 0; }}
static int kms_export_memory_fd(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m, u32 f) {{ (void)d; (void)m; (void)f; return 0; }}
static int kms_export_dmabuf_sgt_fd(struct nv_rs_kms_device *d, const struct sg_table *s, u64 sz, u32 f, void (*fn)(void *), void *p, struct module *o) {{ (void)d; (void)s; (void)sz; (void)f; (void)fn; (void)p; (void)o; return 0; }}
static int kms_free_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{ (void)d; (void)m; return 0; }}
static int kms_commit_head(struct nv_rs_kms_device *d, const struct nv_rs_kms_head_commit *c) {{ (void)d; (void)c; return 0; }}
static int kms_validate_mode(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c, const struct nv_rs_kms_mode_timings *m, u32 f) {{ (void)d; (void)a; (void)b; (void)c; (void)m; (void)f; return 0; }}
static int kms_enable_vblank(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; return 0; }}
static void kms_disable_vblank(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; }}
static int kms_get_crc32(struct nv_rs_kms_device *d, u32 h, u32 *a, u32 *b, u32 *c) {{ (void)d; (void)h; (void)a; (void)b; (void)c; return 0; }}
static struct nv_rs_kms_semsurf *kms_semsurf_create(struct nv_rs_kms_device *d, u64 s) {{ (void)d; (void)s; return NULL; }}
static struct nv_rs_kms_semsurf *kms_semsurf_import(struct nv_rs_kms_device *d, u32 c, u32 o, u64 s) {{ (void)d; (void)c; (void)o; (void)s; return NULL; }}
static void kms_semsurf_destroy(struct nv_rs_kms_device *d, struct nv_rs_kms_semsurf *s) {{ (void)d; (void)s; }}
static u64 kms_semsurf_read(struct nv_rs_kms_semsurf *s, u64 i) {{ (void)s; (void)i; return 0; }}
static int kms_semsurf_signal(struct nv_rs_kms_semsurf *s, u64 i, u64 v) {{ (void)s; (void)i; (void)v; return 0; }}
static int kms_semsurf_register_waiter(struct nv_rs_kms_semsurf *s, u64 i, u64 v, nv_rs_kms_semsurf_cb_t cb, void *ctx, struct nv_rs_kms_semsurf_waiter **o) {{ (void)s; (void)i; (void)v; (void)cb; (void)ctx; (void)o; return 0; }}
static bool kms_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *s, struct nv_rs_kms_semsurf_waiter *w) {{ (void)s; (void)w; return false; }}
static int kms_grant_permissions(struct nv_rs_kms_device *d, u64 i, s32 f, u32 p, u32 t) {{ (void)d; (void)i; (void)f; (void)p; (void)t; return 0; }}
static int kms_revoke_permissions(struct nv_rs_kms_device *d, u64 i, u32 p, u32 t) {{ (void)d; (void)i; (void)p; (void)t; return 0; }}
static void kms_release_issuer_permissions(u64 i) {{ (void)i; }}
static struct nv_rs_kms_memory *kms_import_dmabuf_dma(struct nv_rs_kms_device *d, u64 a, u64 s, u8 b) {{ (void)d; (void)a; (void)s; (void)b; return NULL; }}
static int kms_quiesce_device(struct nv_rs_kms_device *d) {{ (void)d; return 0; }}
static int kms_wait_head_latched(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; return 0; }}
static void kms_abandon_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{ (void)d; (void)m; }}
static u32 kms_get_ready_head_mask(struct nv_rs_kms_device *d) {{ (void)d; return 1U; }}
{ops_v2_fn}
int run_ops_test(void) {{
    struct nv_rs_kms_ops ops;
    memset(&ops, 0xaa, sizeof(ops));
    if (nv_rs_kms_get_ops_v2(1U, (u32)sizeof(ops), &ops) != -EPROTO) return 1;
    if (nv_rs_kms_get_ops_v2(NV_RS_KMS_OPS_ABI_VERSION, (u32)sizeof(ops) - 8U, &ops) != -EPROTO) return 2;
    if (ops.abi_version != 0xaaaaaaaaU) return 3; /* untouched on mismatch */
    if (nv_rs_kms_get_ops_v2(NV_RS_KMS_OPS_ABI_VERSION, (u32)sizeof(ops), &ops) != 0) return 4;
    if (ops.abi_version != NV_RS_KMS_OPS_ABI_VERSION || ops.ops_size != (u32)sizeof(ops) ||
        ops.readonly_probe != 1U || !ops.import_dmabuf_dma || !ops.quiesce_device ||
        !ops.wait_head_latched || !ops.abandon_memory)
        return 5;
    {{
        bool eff_ro = false;
        if (eval_drm_ro_inherit(false, 1U, &eff_ro) != 0 || !eff_ro) return 6;
        if (eval_drm_ro_inherit(true, 0U, &eff_ro) != -EINVAL) return 7;
        if (eval_drm_ro_inherit(false, 0U, &eff_ro) != 0 || eff_ro) return 8;
        if (eval_drm_ro_inherit(true, 1U, &eff_ro) != 0 || !eff_ro) return 9;
    }}
    return 0;
}}
"""
        pin_harness = f"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4U
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define usleep_range(a, b) ((void)0)
#define pr_warn_ratelimited(...) ((void)0)
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD(name) struct list_head name = {{ &(name), &(name) }}
static inline void INIT_LIST_HEAD(struct list_head *h) {{ h->next = h; h->prev = h; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}}
static inline void list_move_tail(struct list_head *e, struct list_head *h) {{
    list_del_init(e); list_add_tail(e, h);
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))
static int fail_kzalloc_after = -1;
static inline void *kzalloc(size_t sz, int g) {{
    (void)g;
    if (fail_kzalloc_after == 0)
        return NULL;
    if (fail_kzalloc_after > 0)
        fail_kzalloc_after--;
    return calloc(1, sz);
}}
static inline void kfree(void *p) {{ free(p); }}
static int td_lock_depth = 0;
static int put_while_td_locked = 0;
static int retry_schedule_calls = 0;
static inline void mutex_lock(int *m) {{ (*m)++; }}
static inline void mutex_unlock(int *m) {{ (*m)--; }}
struct drm_framebuffer {{ int refs; u32 width, height; u32 pitches[4]; u32 offsets[4]; u64 modifier; struct drm_format_info *format; }};
static int quiesce_calls = 0;
static bool quiesce_confirmed = false;
static int fb_drop_before_quiesce = 0;
static bool enforce_quiesce_before_zero = true;
static int *tracked_td_lock = NULL;
static void drm_framebuffer_get(struct drm_framebuffer *fb) {{ fb->refs++; }}
static void drm_framebuffer_put(struct drm_framebuffer *fb) {{
    if (tracked_td_lock && *tracked_td_lock > 0) put_while_td_locked++;
    fb->refs--;
    if (enforce_quiesce_before_zero && fb->refs == 0 && !quiesce_confirmed) fb_drop_before_quiesce++;
}}
#define DRM_FORMAT_MOD_INVALID UINT64_MAX
#define NV_RS_GEM_DMABUF 1
typedef int nv_rs_drm_atomic_state_t;
struct drm_format_info {{ u32 format; }};
struct drm_device {{ struct nv_rs_drm_device *dev_private; int event_lock; }};
struct drm_crtc {{ struct drm_device *dev; struct drm_plane *primary; struct drm_plane *cursor; }};
struct drm_plane {{ struct drm_plane_state *state; }};
struct drm_plane_state {{ struct drm_framebuffer *fb; bool visible; int crtc_x, crtc_y; u32 crtc_w, crtc_h; }};
struct drm_display_mode {{ u32 clock, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal, flags; }};
struct drm_crtc_state {{ bool enable, active, async_flip; struct drm_display_mode adjusted_mode; void *event; }};
struct nv_rs_retiring_fb;
struct nv_rs_crtc_state {{
    struct drm_crtc_state base;
    struct nv_rs_retiring_fb *retire_node_p;
    struct nv_rs_retiring_fb *retire_node_c;
}};
#define to_nv_crtc_state(s) container_of((s), struct nv_rs_crtc_state, base)
#define drm_atomic_crtc_needs_modeset(s) ((void)(s), false)
struct nv_rs_kms_memory {{ int no_scanout; }};
struct scatterlist {{ u64 dma; }};
struct sg_table {{ u32 nents; struct scatterlist *sgl; }};
struct nv_rs_gem_object {{ int kind; struct sg_table *import_sgt; struct nv_rs_kms_memory *kms_mem; }};
struct nv_rs_drm_fb {{ struct drm_framebuffer base; bool has_modifier; struct nv_rs_kms_memory *prime_kms_mem; struct nv_rs_gem_object *nv_gem; }};
struct drm_connector_state {{ struct drm_crtc *crtc; }};
struct drm_connector {{ struct drm_connector_state *state; }};
struct nv_rs_kms_connector_info {{ u32 dpy_id, type, sor_index; }};
struct nv_rs_drm_connector {{ struct drm_connector base; struct nv_rs_kms_connector_info info; }};
struct nv_rs_kms_mode_timings {{ u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal, flags; }};
struct nv_rs_kms_head_commit {{
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing;
    struct nv_rs_kms_mode_timings mode;
    u32 fb_width, fb_height, fb_pitch, fb_format; u64 fb_modifier; u32 fb_offset;
    struct nv_rs_kms_memory *primary_mem; u64 primary_dma_addr;
    int cursor_x, cursor_y; u32 cursor_w, cursor_h;
    struct nv_rs_kms_memory *cursor_mem;
}};
struct nv_rs_retiring_fb {{
    struct list_head link;
    struct drm_framebuffer *fb;
    u64 seq;
}};
struct nv_rs_drm_crtc {{
    struct drm_crtc base;
    u32 head;
    int scanout_pin_lock;
    struct drm_framebuffer *pinned_primary_fb;
    struct drm_framebuffer *pinned_cursor_fb;
    struct list_head retiring_fbs;
    u64 retire_seq;
    bool disable_pending;
}};
struct nv_rs_drm_device {{
    void *kms_dev;
    u32 num_heads;
    u32 num_connectors;
    bool shutdown_done;
    int teardown_retained_lock;
    int retained_prime_drain_lock;
    int retained_prime_lock;
    struct list_head retained_prime_list;
    u32 retained_retry_backoff_ms;
    struct nv_rs_drm_crtc crtcs[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_drm_connector connectors[4];
}};
static struct drm_crtc_state *mock_new_crtc_state = NULL;
static inline struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *d) {{ return d->dev_private; }}
static inline struct nv_rs_drm_crtc *to_nv_crtc(struct drm_crtc *c) {{ return container_of(c, struct nv_rs_drm_crtc, base); }}
static inline struct nv_rs_drm_fb *to_nv_fb(struct drm_framebuffer *fb) {{ return container_of(fb, struct nv_rs_drm_fb, base); }}
static inline struct drm_crtc_state *drm_atomic_get_new_crtc_state(nv_rs_drm_atomic_state_t *s, struct drm_crtc *c) {{ (void)s; (void)c; return mock_new_crtc_state; }}
static inline struct drm_plane_state *drm_atomic_get_new_plane_state(nv_rs_drm_atomic_state_t *s, struct drm_plane *p) {{ (void)s; return p ? p->state : NULL; }}
static inline struct drm_plane_state *drm_atomic_get_old_plane_state(nv_rs_drm_atomic_state_t *s, struct drm_plane *p) {{ (void)s; return p ? p->state : NULL; }}
static inline struct drm_connector_state *drm_atomic_get_new_connector_state(nv_rs_drm_atomic_state_t *s, struct drm_connector *c) {{ (void)s; return c ? c->state : NULL; }}
static inline bool nv_rs_drm_pclk_exceeds_31bit_limit(const struct nv_rs_drm_device *d, int clk) {{ (void)d; (void)clk; return false; }}
static inline void nv_rs_drm_mode_to_kms_timings(const struct drm_display_mode *m, struct nv_rs_kms_mode_timings *t) {{ (void)m; memset(t, 0, sizeof(*t)); }}
static inline u64 sg_dma_address(struct scatterlist *s) {{ return s->dma; }}
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0UL; }} while (0)
#define spin_unlock_irqrestore(l, f) do {{ (void)(l); (void)(f); }} while (0)
static inline int drm_crtc_vblank_get(struct drm_crtc *c) {{ (void)c; return -EINVAL; }}
static inline void drm_crtc_arm_vblank_event(struct drm_crtc *c, void *e) {{ (void)c; (void)e; }}
static inline void drm_crtc_send_vblank_event(struct drm_crtc *c, void *e) {{ (void)c; (void)e; }}
static bool readonly_probe = false;
static int commit_rc = -EBUSY;
static int quiesce_rc = 0;
static int wait_latch_rc = 0;
static int commit_calls = 0;
static struct nv_rs_kms_memory *last_commit_primary_mem = NULL;
static int last_commit_rc = 0;
static int mock_commit_head(void *dev, const struct nv_rs_kms_head_commit *c) {{
    (void)dev;
    commit_calls++;
    last_commit_primary_mem = c ? c->primary_mem : NULL;
    last_commit_rc = commit_rc;
    return commit_rc;
}}
static int mock_quiesce_device(void *dev) {{
    (void)dev;
    quiesce_calls++;
    if (quiesce_rc == 0)
        quiesce_confirmed = true;
    return quiesce_rc;
}}
static int mock_wait_head_latched(void *dev, u32 head) {{
    (void)dev; (void)head;
    return wait_latch_rc;
}}
static struct {{
    int (*commit_head)(void *, const struct nv_rs_kms_head_commit *);
    int (*validate_mode)(void *, u32, u32, u32, const struct nv_rs_kms_mode_timings *, u32);
    int (*quiesce_device)(void *);
    int (*wait_head_latched)(void *, u32);
}} nv_kms = {{
    .commit_head = mock_commit_head,
    .quiesce_device = mock_quiesce_device,
    .wait_head_latched = mock_wait_head_latched,
}};
static bool nv_rs_drain_retained_primes_locked(struct nv_rs_drm_device *d, struct list_head *to_put) {{
    (void)d; (void)to_put;
    return true;
}}
static void nv_rs_put_drained_primes(struct list_head *to_put) {{
    (void)to_put;
    if (tracked_td_lock && *tracked_td_lock > 0) put_while_td_locked++;
}}
static void nv_rs_drm_schedule_retained_retry(struct nv_rs_drm_device *d, bool made_progress) {{
    (void)d; (void)made_progress;
    if (tracked_td_lock && *tracked_td_lock > 0) put_while_td_locked++;
    retry_schedule_calls++;
}}
{crtc_chk_fn}
{put_ret_fn}
{has_pin_fn}
{has_ret_fn}
{drain_ret_fn}
{try_ret_fn}
{ret_flush_fn}
{swap_fn}
{dis_col_fn}
{dis_fn}
{flush_fn}
{td_fn}
int run_pin_test(void) {{
    int dummy_kms = 1;
    struct nv_rs_drm_device dev;
    struct drm_device drm_dev;
    struct drm_format_info fmt = {{ .format = 0x34325258U }};
    struct drm_plane primary_plane = {{ 0 }};
    struct drm_plane_state ps = {{ 0 }};
    struct nv_rs_crtc_state cs = {{
        .base = {{
            .enable = true,
            .active = true,
            .adjusted_mode = {{ .clock = 148500, .hdisplay = 1920, .vdisplay = 1080 }},
        }},
    }};
    nv_rs_drm_atomic_state_t atomic_state = 0;
    struct drm_framebuffer fb_p = {{ .refs = 1 }}, fb_c = {{ .refs = 1 }};
    struct nv_rs_kms_memory mem_a = {{ 0 }}, mem_b = {{ 0 }}, mem_c = {{ 0 }};
    struct nv_rs_drm_fb fb_a = {{ .base = {{ .refs = 1, .width = 64, .height = 64, .pitches = {{ 256 }}, .format = &fmt }}, .prime_kms_mem = &mem_a }};
    struct nv_rs_drm_fb fb_b = {{ .base = {{ .refs = 1, .width = 64, .height = 64, .pitches = {{ 256 }}, .format = &fmt }}, .prime_kms_mem = &mem_b }};
    struct nv_rs_drm_fb fb_c2 = {{ .base = {{ .refs = 1, .width = 64, .height = 64, .pitches = {{ 256 }}, .format = &fmt }}, .prime_kms_mem = &mem_c }};
    int dummy_kms2 = 2;
    struct nv_rs_drm_device dev2;
    struct drm_device drm_dev2;
    LIST_HEAD(latched_put);
    memset(&dev, 0, sizeof(dev));
    memset(&drm_dev, 0, sizeof(drm_dev));
    drm_dev.dev_private = &dev;
    dev.kms_dev = &dummy_kms;
    dev.num_heads = 1;
    dev.crtcs[0].base.dev = &drm_dev;
    dev.crtcs[0].base.primary = &primary_plane;
    primary_plane.state = &ps;
    INIT_LIST_HEAD(&dev.retained_prime_list);
    INIT_LIST_HEAD(&dev.crtcs[0].retiring_fbs);
    tracked_td_lock = &dev.teardown_retained_lock;
    (void)td_lock_depth;

    /* 1. Active head pins primary + cursor FBs; userspace RMFB drops its own ref */
    nv_rs_crtc_retire_on_flush(&dev.crtcs[0], &fb_p, &fb_c, NULL, NULL);
    if (fb_p.refs != 2 || fb_c.refs != 2) return 1;
    /* 2. Failed disable (-EBUSY) MUST keep both FBs pinned even after userspace drops refs */
    commit_rc = -EBUSY;
    if (nv_rs_crtc_try_hw_disable(&dev, &dev.crtcs[0]) != -EBUSY) return 2;
    if (!dev.crtcs[0].disable_pending || fb_p.refs != 2 || fb_c.refs != 2) return 3;
    drm_framebuffer_put(&fb_p);
    drm_framebuffer_put(&fb_c);
    if (fb_p.refs != 1 || fb_c.refs != 1 || fb_drop_before_quiesce != 0) return 4;
    /* 3. Device teardown while quiesce_device refuses (-EBUSY) MUST preserve pins AND schedule retry */
    quiesce_rc = -EBUSY;
    nv_rs_drm_teardown_retained(&dev);
    if (quiesce_calls != 1 || quiesce_confirmed || fb_drop_before_quiesce != 0 ||
        fb_p.refs != 1 || fb_c.refs != 1 ||
        !dev.crtcs[0].disable_pending || put_while_td_locked != 0 || retry_schedule_calls != 1)
        return 5;
    /* 4. Once quiesce_device confirms (0), teardown drops pinned FBs AFTER unlocking and does not re-arm */
    quiesce_rc = 0;
    nv_rs_drm_teardown_retained(&dev);
    if (quiesce_calls != 2 || !quiesce_confirmed || fb_drop_before_quiesce != 0 ||
        fb_p.refs != 0 || fb_c.refs != 0 ||
        dev.crtcs[0].disable_pending || put_while_td_locked != 0 || retry_schedule_calls != 1 ||
        dev.teardown_retained_lock != 0 || dev.retained_prime_drain_lock != 0)
        return 6;

    /* 5. Recovery flip A -> B (failed in atomic_flush) -> C (succeeded) on a fresh session fixture:
     * keep A alive until C latches. */
    memset(&dev2, 0, sizeof(dev2));
    memset(&drm_dev2, 0, sizeof(drm_dev2));
    drm_dev2.dev_private = &dev2;
    dev2.kms_dev = &dummy_kms2;
    dev2.num_heads = 1;
    dev2.crtcs[0].base.dev = &drm_dev2;
    dev2.crtcs[0].base.primary = &primary_plane;
    INIT_LIST_HEAD(&dev2.retained_prime_list);
    INIT_LIST_HEAD(&dev2.crtcs[0].retiring_fbs);
    tracked_td_lock = &dev2.teardown_retained_lock;
    enforce_quiesce_before_zero = false;
    mock_new_crtc_state = &cs.base;
    commit_calls = 0;
    last_commit_primary_mem = NULL;
    last_commit_rc = 0;
    commit_rc = 0;
    ps.fb = &fb_a.base;
    if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != 0) return 19;
    nv_rs_crtc_atomic_flush(&dev2.crtcs[0].base, &atomic_state);
    if (commit_calls != 1 || last_commit_primary_mem != &mem_a || last_commit_rc != 0)
        return 15;
    drm_framebuffer_put(&fb_a.base); /* userspace dropped A */
    if (fb_a.base.refs != 1 || dev2.crtcs[0].pinned_primary_fb != &fb_a.base) return 7;
    /* Fallible atomic_check MUST reject commit with -ENOMEM when retirement node
     * reservation fails, before DRM swaps state or calls atomic_flush. */
    fail_kzalloc_after = 1;
    if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != -ENOMEM) return 18;
    fail_kzalloc_after = -1;
    kfree(cs.retire_node_p); cs.retire_node_p = NULL;
    kfree(cs.retire_node_c); cs.retire_node_c = NULL;
    if (commit_calls != 1 || last_commit_primary_mem != &mem_a ||
        fb_a.base.refs != 1 || fb_b.base.refs != 1 ||
        dev2.crtcs[0].pinned_primary_fb != &fb_a.base ||
        !list_empty(&dev2.crtcs[0].retiring_fbs))
        return 20;
    /* Submit B via production nv_rs_crtc_atomic_flush() with commit_head failing (-EBUSY):
     * verify B actually reached commit_head (all 3 -EBUSY retry attempts) and returned -EBUSY,
     * and that A remains pinned while B acquires no scanout pin. */
    commit_rc = -EBUSY;
    ps.fb = &fb_b.base;
    if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != 0) return 21;
    nv_rs_crtc_atomic_flush(&dev2.crtcs[0].base, &atomic_state);
    if (commit_calls != 4 || last_commit_primary_mem != &mem_b || last_commit_rc != -EBUSY)
        return 16;
    if (fb_a.base.refs != 1 || fb_b.base.refs != 1 ||
        dev2.crtcs[0].pinned_primary_fb != &fb_a.base ||
        !list_empty(&dev2.crtcs[0].retiring_fbs))
        return 14;
    /* C succeeds in atomic_flush: A moves to retiring_fbs WITHOUT dropping A */
    commit_rc = 0;
    ps.fb = &fb_c2.base;
    if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != 0) return 22;
    nv_rs_crtc_atomic_flush(&dev2.crtcs[0].base, &atomic_state);
    if (commit_calls != 5 || last_commit_primary_mem != &mem_c || last_commit_rc != 0)
        return 17;
    if (fb_a.base.refs != 1 || fb_b.base.refs != 1 || fb_c2.base.refs != 2 ||
        dev2.crtcs[0].pinned_primary_fb != &fb_c2.base ||
        list_empty(&dev2.crtcs[0].retiring_fbs))
        return 8;
    /* Before C latches (wait_head_latched == -EBUSY), A remains pinned */
    wait_latch_rc = -EBUSY;
    if (nv_rs_crtc_try_retire_latched(&dev2, &dev2.crtcs[0], &latched_put) != -EBUSY)
        return 9;
    nv_rs_put_retiring_fbs(&latched_put);
    if (fb_a.base.refs != 1 || list_empty(&dev2.crtcs[0].retiring_fbs))
        return 10;
    /* Once C latches (wait_head_latched == 0), A is released cleanly */
    wait_latch_rc = 0;
    if (nv_rs_crtc_try_retire_latched(&dev2, &dev2.crtcs[0], &latched_put) != 0)
        return 11;
    nv_rs_put_retiring_fbs(&latched_put);
    if (fb_a.base.refs != 0 || !list_empty(&dev2.crtcs[0].retiring_fbs))
        return 12;
    /* Unconfirmed shutdown (disable_pending == false, pinned_primary_fb == C):
     * teardown MUST route through hw disable / quiesce and keep C pinned while both fail! */
    drm_framebuffer_put(&fb_c2.base); /* userspace dropped C -> only scanout pin remains */
    if (fb_c2.base.refs != 1 || dev2.crtcs[0].disable_pending)
        return 23;
    commit_rc = -EBUSY;
    quiesce_rc = -EBUSY;
    nv_rs_drm_teardown_retained(&dev2);
    if (fb_c2.base.refs != 1 || !dev2.crtcs[0].disable_pending ||
        dev2.crtcs[0].pinned_primary_fb != &fb_c2.base)
        return 24;
    quiesce_rc = 0;
    nv_rs_drm_teardown_retained(&dev2);
    if (fb_c2.base.refs != 0 || dev2.crtcs[0].disable_pending ||
        dev2.crtcs[0].pinned_primary_fb != NULL)
        return 25;
    /* Late atomic_flush arriving after shutdown_done MUST skip commit_head and publish no pin! */
    dev2.shutdown_done = true;
    commit_calls = 0;
    commit_rc = 0;
    ps.fb = &fb_b.base;
    if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != 0) return 26;
    nv_rs_crtc_atomic_flush(&dev2.crtcs[0].base, &atomic_state);
    if (commit_calls != 0 || dev2.crtcs[0].pinned_primary_fb != NULL ||
        fb_b.base.refs != 1)
        return 27;
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            for name, src, fn_name in [
                ("ops_v2.so", ops_harness, "run_ops_test"),
                ("scanout_pin.so", pin_harness, "run_pin_test"),
            ]:
                so_path = Path(tmp) / name
                subprocess.run(
                    ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                    input=src,
                    text=True,
                    check=True,
                )
                lib = ctypes.CDLL(str(so_path))
                fn = getattr(lib, fn_name)
                fn.restype = ctypes.c_int
                self.assertEqual(fn(), 0)

    def test_round2_export_retry_and_teardown_quiesce_compiled_c(self):
        """Compile kms_export_dmabuf_sgt_fd + kms_teardown_hw_client from nvidia_rs_modeset.c
        and verify: (1) failed h_tmp RM_FREE is tracked for retry on both export success and
        failure and frees slot only once RM confirms; (2) kms_teardown_hw_client refuses to
        free pushbuffer DMA backing or clear h_client when root RM_FREE fails."""
        ms = MODESET_C.read_text(encoding="utf-8")
        confirmed_fn = extract_function(ms, "static inline bool kms_rm_free_confirmed(")
        reserve_fn = extract_function(ms, "static bool kms_reserve_fb_slot(")
        release_fn = extract_function(ms, "static void kms_release_fb_slot(")
        free_entry_fn = extract_function(ms, "static int kms_free_memory_entry(")
        sched_fn = extract_function(ms, "static void kms_schedule_deferred_free_locked(")
        defer_fn = extract_function(ms, "static void kms_defer_failed_rollback(")
        retry_impl_fn = extract_function(ms, "static void kms_retry_deferred_entries_impl(")
        retry_fn = extract_function(ms, "static void kms_retry_deferred_entries(")
        export_fn = extract_function(ms, "static int kms_export_dmabuf_sgt_fd(")
        td_hw_fn = extract_function(ms, "static int kms_teardown_hw_client(")
        harness = f"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define PAGE_SIZE 4096ULL
#define GFP_KERNEL 0
#define __iomem
#define __force
#define NV_RS_KMS_MAX_HEADS 4
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_FB_MEM_BASE 0x90000U
#define pr_warn_ratelimited(...) ((void)0)
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD(name) struct list_head name = {{ &(name), &(name) }}
static inline void INIT_LIST_HEAD(struct list_head *h) {{ h->next = h; h->prev = h; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {{
    if (!list_empty(list)) {{
        struct list_head *first = list->next, *last = list->prev, *at = head->next;
        first->prev = head; head->next = first; last->next = at; at->prev = last;
        INIT_LIST_HEAD(list);
    }}
}}
static inline void list_splice_tail(struct list_head *list, struct list_head *head) {{
    if (!list_empty(list)) {{
        struct list_head *first = list->next, *last = list->prev, *at = head->prev;
        first->prev = at; at->next = first; last->next = head; head->prev = last;
    }}
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

struct page {{ int d; }};
struct sg_table {{ int d; }};
struct module {{ int d; }};
typedef struct {{ int64_t v; }} atomic64_t;
static atomic64_t nv_rs_kms_handle_gen = {{ 1 }};
static inline int64_t atomic64_inc_return(atomic64_t *a) {{ return ++a->v; }}
static int nv_rs_kms_lock;
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
static int fail_kzalloc_after = -1;
static inline void *kzalloc(size_t sz, int g) {{
    (void)g;
    if (fail_kzalloc_after == 0)
        return NULL;
    if (fail_kzalloc_after > 0)
        fail_kzalloc_after--;
    return calloc(1, sz);
}}
static inline void kfree(void *p) {{ free(p); }}
static inline void kvfree(void *p) {{ free(p); }}
static inline void vunmap(void *p) {{ (void)p; }}
static inline void module_put(struct module *m) {{ (void)m; }}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; u64 dma_addr; u64 size; void *os_handle; }};
struct nv_rs_kms_memory {{
    u64 handle_id; u64 size; u32 page_count;
    u8 block_linear; u8 compressible; u8 is_vidmem; u8 no_scanout;
    u64 vram_offset; u64 vram_token; u64 bar1_phys;
    u64 bar1_cookie; u64 sysmem_pin_token;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    struct page **pages; void *kmap_addr; u32 refcount;
}};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u64 export_token;
    u32 fb_slot;
    bool exported;
    bool deferred_free;
}};
/* #1272 dynamic BAR1 / sysmem-pin hooks used by kms_free_memory_entry. */
static inline void put_page(struct page *p) {{ (void)p; }}
static inline void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) {{ (void)m; }}
static inline void nv_rs_modeset_bar1_unmap(u32 g, u64 c) {{ (void)g; (void)c; }}
static inline void nv_rs_rmapi_os_release_kms_pages(u64 t) {{ (void)t; }}
static inline void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) {{ (void)e; }}
struct nv_rs_kms_head_state {{
    bool hw_active; bool hw_modeset_retry; bool hw_win_blanked;
    bool hw_disable_pending; bool hw_ilut_armed; bool hw_crc_disarm_pending;
    bool hw_win_latch_pending; bool hw_cur_latch_pending;
    bool crc_notifier_ready; u32 crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_device {{
    u32 gpu_id; u32 h_client;
    bool rm_disp_ready; bool hw_channels_ready; bool hw_quiescing;
    bool hw_teardown_unconfirmed;
    void *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    bool cursor_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    struct list_head deferred_free_list;
    int deferred_free_work;
    u32 deferred_free_backoff_ms;
    bool deferred_free_armed;
    unsigned long deferred_free_deadline;
    bool deferred_free_closing;
    u32 fb_slot_next;
    u64 fb_slot_bits[1024];
}};
static int nv_rs_kms_wq_val = 1;
static void *nv_rs_kms_wq = &nv_rs_kms_wq_val;
static int defer_queue_calls = 0;
static bool defer_work_pending = false;
static unsigned long last_defer_delay = 0;
static unsigned long jiffies = 1000UL;
#define time_before(a, b) ((long)((a) - (b)) < 0)
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
static inline unsigned long msecs_to_jiffies(u32 m) {{ return (unsigned long)m; }}
static inline bool delayed_work_pending(int *w) {{ (void)w; return defer_work_pending; }}
static inline bool queue_delayed_work(void *wq, int *w, unsigned long d) {{
    (void)wq; (void)w;
    if (defer_work_pending)
        return false;
    defer_work_pending = true;
    defer_queue_calls++;
    last_defer_delay = d;
    return true;
}}
static inline bool mod_delayed_work(void *wq, int *w, unsigned long d) {{
    bool was_pending = defer_work_pending;
    (void)wq; (void)w;
    defer_work_pending = true;
    if (!was_pending)
        defer_queue_calls++;
    last_defer_delay = d;
    return was_pending;
}}

static int live_tmp_handles = 0;
static u32 export_ctrl_st = 0;
static u32 free_tmp_st = 0;
static u32 free_root_st = 0;
static int dma_free_calls = 0;
static int iounmap_calls = 0;
static void iounmap(void *p) {{ (void)p; iounmap_calls++; }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{ (void)b; dma_free_calls++; }}
static void nv_rs_modeset_vram_free(u32 g, u64 t) {{ (void)g; (void)t; }}
static int nv_rs_rmapi_register_external_sgt(u32 c, u32 d, u32 h, u32 g,
                                             const struct sg_table *s, u64 sz,
                                             void (*fn)(void *), void *p, struct module *o) {{
    (void)c; (void)d; (void)h; (void)g; (void)s; (void)sz; (void)fn; (void)p; (void)o;
    live_tmp_handles++;
    return 0;
}}
static u32 kms_rm_control(u32 c, u32 o, u32 cmd, void *p, u32 sz) {{
    (void)c; (void)o; (void)cmd; (void)p; (void)sz;
    return export_ctrl_st;
}}
static u32 kms_rm_free(u32 r, u32 p, u32 o) {{
    (void)p;
    if (o == r)
        return free_root_st;
    if (free_tmp_st == 0x57U) {{
        live_tmp_handles--;
        return 0x57U; /* NV_ERR_OBJECT_NOT_FOUND */
    }}
    if (free_tmp_st != 0)
        return free_tmp_st;
    live_tmp_handles--;
    return 0;
}}
{confirmed_fn}
{reserve_fn}
{release_fn}
{free_entry_fn}
{sched_fn}
{defer_fn}
{retry_impl_fn}
{retry_fn}
{export_fn}
{td_hw_fn}
int run_r2_tests(void) {{
    struct nv_rs_kms_device dev;
    struct sg_table sgt = {{ 1 }};
    int dummy_bar = 1, dummy_core = 2, dummy_win = 3, dummy_crc = 4;

    memset(&dev, 0, sizeof(dev));
    dev.gpu_id = 0xb00;
    dev.h_client = 0xc1d00001U;
    dev.rm_disp_ready = true;
    dev.hw_channels_ready = true;
    dev.disp_bar0 = &dummy_bar;
    dev.core_pb.os_handle = &dummy_core;
    dev.win_pb[0].os_handle = &dummy_win;
    dev.heads[0].crc_notifier_buf.os_handle = &dummy_crc;
    dev.fb_slot_next = 1U;
    dev.deferred_free_backoff_ms = 50U;
    INIT_LIST_HEAD(&dev.mem_list);
    INIT_LIST_HEAD(&dev.deferred_free_list);

    /* 1. Failed h_tmp RM_FREE uses separate deferred_free_list + schedules backoff work */
    export_ctrl_st = 0;
    free_tmp_st = 0x17U;
    if (kms_export_dmabuf_sgt_fd(&dev, &sgt, 4096, 10, NULL, NULL, NULL) != 0) return 1;
    if (live_tmp_handles != 1 || !list_empty(&dev.mem_list) ||
        list_empty(&dev.deferred_free_list) || !defer_work_pending ||
        defer_queue_calls != 1 || last_defer_delay != 50UL ||
        (dev.fb_slot_bits[0] & (1ULL << 1)) == 0)
        return 2;
    /* Foreground retry while initial 50 ms work is still pending does NOT advance backoff */
    kms_retry_deferred_entries(&dev);
    if (live_tmp_handles != 1 || !defer_work_pending || defer_queue_calls != 1 ||
        dev.deferred_free_backoff_ms != 50U || last_defer_delay != 50UL ||
        (dev.fb_slot_bits[0] & (1ULL << 1)) == 0)
        return 11;
    /* Dispatching the pending 50 ms worker item while still busy doubles backoff 50 -> 100 ms */
    defer_work_pending = false;
    kms_retry_deferred_entries_impl(&dev, true);
    if (live_tmp_handles != 1 || !defer_work_pending || defer_queue_calls != 2 ||
        dev.deferred_free_backoff_ms != 100U || last_defer_delay != 100UL)
        return 12;
    export_ctrl_st = 0x33U;
    if (kms_export_dmabuf_sgt_fd(&dev, &sgt, 4096, 11, NULL, NULL, NULL) != -EINVAL) return 3;
    if (live_tmp_handles != 2 || !list_empty(&dev.mem_list) ||
        !defer_work_pending || dev.deferred_free_backoff_ms != 50U || last_defer_delay != 50UL ||
        (dev.fb_slot_bits[0] & ((1ULL << 1) | (1ULL << 2))) != ((1ULL << 1) | (1ULL << 2)))
        return 4;
    /* Once RM_FREE returns OBJECT_NOT_FOUND (0x57), retry clears deferred entries, releases slots & resets backoff */
    free_tmp_st = 0x57U;
    export_ctrl_st = 0;
    if (kms_export_dmabuf_sgt_fd(&dev, &sgt, 4096, 12, NULL, NULL, NULL) != 0) return 5;
    if (live_tmp_handles != 0 || !list_empty(&dev.deferred_free_list) ||
        dev.deferred_free_backoff_ms != 50U ||
        (dev.fb_slot_bits[0] & ((1ULL << 1) | (1ULL << 2) | (1ULL << 3))) != 0)
        return 6;

    /* 2. Refused root RM_FREE keeps h_client, DMA, AND hw_teardown_unconfirmed = true */
    free_root_st = 0x65U; /* NV_ERR_TIMEOUT */
    if (kms_teardown_hw_client(&dev) != -EBUSY) return 7;
    if (dev.h_client != 0xc1d00001U || dev.hw_quiescing || !dev.hw_teardown_unconfirmed ||
        !dev.core_pb.os_handle || !dev.win_pb[0].os_handle ||
        !dev.heads[0].crc_notifier_buf.os_handle || !dev.disp_bar0 ||
        dma_free_calls != 0 || iounmap_calls != 0)
        return 8;

    /* 3. Confirmed root RM_FREE (0x57) clears hw_teardown_unconfirmed, h_client, and frees DMA */
    free_root_st = 0x57U;
    if (kms_teardown_hw_client(&dev) != 0) return 9;
    if (dev.h_client != 0U || dev.hw_teardown_unconfirmed || dev.core_pb.os_handle ||
        dev.win_pb[0].os_handle || dev.heads[0].crc_notifier_buf.os_handle ||
        dev.disp_bar0 || dma_free_calls != 3 || iounmap_calls != 1)
        return 10;

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "r2_tests.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_r2_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_r2_tests(), 0)

    def test_kms_gpu_caps_abi_matches_rust(self):
        sys.path.insert(0, str(ROOT / "tools"))
        import check_drm_ioctl_abi

        res = check_drm_ioctl_abi.verify_kms_gpu_caps_abi()
        self.assertTrue(res["passed"], f"verify_kms_gpu_caps_abi diffs: {res['diffs']}")
        self.assertEqual(res["struct_size"], 88)

    def test_abandon_memory_and_latch_poll_compiled_c(self):
        """Compile kms_free_memory_impl / kms_free_memory / kms_abandon_memory and
        kms_poll_head_latched_locked from nvidia_rs_modeset.c and verify:
        (1) abandoned native entries hand off to deferred_free_list on -EBUSY and recover;
        (2) PRIME kms_free_memory keeps -EBUSY entries on mem_list for caller retry;
        (3) kms_poll_head_latched_locked enforces pci_removed, PB idle, and ARMED match."""
        ms = MODESET_C.read_text(encoding="utf-8")
        defines = "\n".join(
            line
            for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_CHANNEL_STRIDE")
        )
        confirmed_fn = extract_function(ms, "static inline bool kms_rm_free_confirmed(")
        release_fn = extract_function(ms, "static void kms_release_fb_slot(")
        free_entry_fn = extract_function(ms, "static int kms_free_memory_entry(")
        sched_fn = extract_function(ms, "static void kms_schedule_deferred_free_locked(")
        defer_fn = extract_function(ms, "static void kms_defer_failed_rollback(")
        retry_impl_fn = extract_function(ms, "static void kms_retry_deferred_entries_impl(")
        retry_fn = extract_function(ms, "static void kms_retry_deferred_entries(")
        free_impl_fn = extract_function(ms, "static int kms_free_memory_impl(")
        free_fn = extract_function(ms, "static int kms_free_memory(")
        abandon_fn = extract_function(ms, "static void kms_abandon_memory(")
        poll_latch_fn = extract_function(ms, "static int kms_poll_head_latched_locked(")

        harness = f"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define GFP_KERNEL 0
#define __iomem
#define __force
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_KMS_H_DEVICE 0x80001U
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))

{defines}

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD(name) struct list_head name = {{ &(name), &(name) }}
static inline void INIT_LIST_HEAD(struct list_head *h) {{ h->next = h; h->prev = h; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {{
    if (!list_empty(list)) {{
        struct list_head *first = list->next, *last = list->prev, *at = head->next;
        first->prev = head; head->next = first; last->next = at; at->prev = last;
        INIT_LIST_HEAD(list);
    }}
}}
static inline void list_splice_tail(struct list_head *list, struct list_head *head) {{
    if (!list_empty(list)) {{
        struct list_head *first = list->next, *last = list->prev, *at = head->prev;
        first->prev = at; at->next = first; last->next = head; head->prev = last;
    }}
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

static int fail_kzalloc_after = -1;
static inline void *kzalloc(size_t sz, int g) {{
    (void)g;
    if (fail_kzalloc_after == 0)
        return NULL;
    if (fail_kzalloc_after > 0)
        fail_kzalloc_after--;
    return calloc(1, sz);
}}
static inline void kfree(void *p) {{ free(p); }}
static inline void kvfree(void *p) {{ free(p); }}
static inline void vunmap(void *p) {{ (void)p; }}
static inline void iounmap(void *p) {{ (void)p; }}
static inline void nv_rs_modeset_vram_free(u32 g, u64 t) {{ (void)g; (void)t; }}
static int nv_rs_kms_lock;
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
static unsigned long jiffies = 1000UL;
#define time_before(a, b) ((long)((a) - (b)) < 0)
static inline unsigned long msecs_to_jiffies(u32 m) {{ return (unsigned long)m; }}
static int nv_rs_kms_wq_val = 1;
static void *nv_rs_kms_wq = &nv_rs_kms_wq_val;
static bool defer_pending = false;
static int defer_calls = 0;
static inline bool delayed_work_pending(int *w) {{ (void)w; return defer_pending; }}
static inline bool queue_delayed_work(void *wq, int *w, unsigned long d) {{
    (void)wq; (void)w; (void)d;
    if (defer_pending) return false;
    defer_pending = true; defer_calls++; return true;
}}
static inline bool mod_delayed_work(void *wq, int *w, unsigned long d) {{
    bool was = defer_pending;
    (void)wq; (void)w; (void)d;
    defer_pending = true; if (!was) defer_calls++; return was;
}}

static u8 fake_bar0[0x20000];
static int bar0_read_calls = 0;
static u32 readl(const volatile void *addr) {{
    u32 v;
    bar0_read_calls++;
    memcpy(&v, (const void *)addr, sizeof(v));
    return v;
}}
static void writel_fake(u32 off, u32 v) {{
    memcpy(fake_bar0 + off, &v, sizeof(v));
}}

static u32 rm_free_status = 0x17U;
static int live_handles = 0;
static u32 kms_rm_free(u32 c, u32 p, u32 o) {{
    (void)c; (void)p; (void)o;
    if (rm_free_status != 0U) return rm_free_status;
    live_handles--;
    return 0U;
}}

struct nv_rs_kms_memory {{
    u64 handle_id; u64 size; u32 page_count;
    u8 block_linear; u8 compressible; u8 is_vidmem; u8 no_scanout;
    u64 vram_offset; u64 vram_token; u64 bar1_phys;
    u64 bar1_cookie; u64 sysmem_pin_token;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    void **pages; void *kmap_addr; u32 refcount;
}};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u32 fb_slot;
    bool exported;
    bool deferred_free;
}};
/* #1272 dynamic BAR1 / sysmem-pin hooks used by kms_free_memory_entry. */
static inline void put_page(void *p) {{ (void)p; }}
static inline void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) {{ (void)m; }}
static inline void nv_rs_modeset_bar1_unmap(u32 g, u64 c) {{ (void)g; (void)c; }}
static inline void nv_rs_rmapi_os_release_kms_pages(u64 t) {{ (void)t; }}
static inline void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) {{ (void)e; }}
struct nv_rs_kms_head_state {{
    bool hw_win_latch_pending;
    u32 hw_latch_win_hi, hw_latch_win_lo, hw_latch_win_ctx, hw_latch_win_off;
    bool hw_cur_latch_pending;
    u32 hw_latch_cur_hi, hw_latch_cur_lo, hw_latch_cur_ctx;
}};
struct nv_rs_kms_device {{
    u32 gpu_id, h_client, num_heads;
    bool hw_channels_ready, hw_quiescing, hw_teardown_unconfirmed, pci_removed;
    bool has_physical_connectors;
    struct {{ u32 core_channel_class, window_channel_class; }} caps;
    void *disp_bar0;
    u32 core_put, win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list, deferred_free_list;
    int deferred_free_work;
    u32 deferred_free_backoff_ms;
    bool deferred_free_armed;
    unsigned long deferred_free_deadline;
    bool deferred_free_closing;
    u64 fb_slot_bits[1024];
}};

{confirmed_fn}
{release_fn}
{free_entry_fn}
{sched_fn}
{defer_fn}
{retry_impl_fn}
{retry_fn}
{free_impl_fn}
{free_fn}
{abandon_fn}
{poll_latch_fn}

int run_tests(void) {{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_mem_entry *nat = kzalloc(sizeof(*nat), 0);
    struct nv_rs_kms_mem_entry *pri = kzalloc(sizeof(*pri), 0);

    memset(&dev, 0, sizeof(dev));
    dev.h_client = 0xc1d00001U;
    dev.num_heads = 1;
    dev.deferred_free_backoff_ms = 50U;
    dev.fb_slot_bits[0] = (1ULL << 1) | (1ULL << 2);
    INIT_LIST_HEAD(&dev.mem_list);
    INIT_LIST_HEAD(&dev.deferred_free_list);

    nat->fb_slot = 1; nat->mem.rm_mem_handle = 0x90001U; nat->mem.refcount = 1;
    INIT_LIST_HEAD(&nat->link);
    list_add_tail(&nat->link, &dev.mem_list);

    pri->fb_slot = 2; pri->mem.rm_mem_handle = 0x90002U; pri->mem.refcount = 1;
    INIT_LIST_HEAD(&pri->link);
    list_add_tail(&pri->link, &dev.mem_list);
    live_handles = 2;

    /* 1. Native abandon_memory on -EBUSY moves to deferred_free_list + schedules work */
    rm_free_status = 0x17U;
    kms_abandon_memory(&dev, &nat->mem);
    if (live_handles != 2 || !defer_pending || defer_calls != 1 ||
        dev.deferred_free_list.next != &nat->link || (dev.fb_slot_bits[0] & (1ULL << 1)) == 0)
        return 1;

    /* 2. PRIME kms_free_memory on -EBUSY stays on mem_list (caller-owned) */
    if (kms_free_memory(&dev, &pri->mem) != -EBUSY)
        return 2;
    if (dev.mem_list.next != &pri->link || dev.deferred_free_list.next != &nat->link ||
        dev.deferred_free_list.next->next != &dev.deferred_free_list)
        return 3;

    /* 3. Worker retry once RM recovers frees nat and releases fb_slot 1, leaving pri on mem_list */
    rm_free_status = 0U;
    defer_pending = false;
    kms_retry_deferred_entries_impl(&dev, true);
    if (live_handles != 1 || !list_empty(&dev.deferred_free_list) ||
        (dev.fb_slot_bits[0] & (1ULL << 1)) != 0 ||
        dev.mem_list.next != &pri->link)
        return 4;
    if (kms_free_memory(&dev, &pri->mem) != 0 || live_handles != 0 ||
        !list_empty(&dev.mem_list) || (dev.fb_slot_bits[0] & (1ULL << 2)) != 0)
        return 5;

    /* 4. kms_poll_head_latched_locked isolates PB idle vs ARMED match and skips BAR0 on pci_removed */
    memset(fake_bar0, 0, sizeof(fake_bar0));
    dev.disp_bar0 = fake_bar0;
    dev.hw_channels_ready = true;
    dev.has_physical_connectors = true;
    dev.win_ready[0] = true;
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc77eU;
    dev.win_put[0] = 0x40U;
    dev.core_put = 0x20U;
    dev.heads[0].hw_win_latch_pending = true;
    dev.heads[0].hw_latch_win_ctx = 0xaa0001U;
    dev.heads[0].hw_latch_win_off = 0x10U;
    dev.heads[0].hw_cur_latch_pending = true;
    dev.heads[0].hw_latch_cur_ctx = 0xbb0002U;

    /* 4a. Window ARMED already matches while Window GET != PUT -> -EAGAIN, latch remains pending */
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xaa0001U);
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_OFFSET_ISO0, 0x10U);
    if (kms_poll_head_latched_locked(&dev, 0) != -EAGAIN || !dev.heads[0].hw_win_latch_pending)
        return 6;
    /* 4b. Advance Window GET == PUT while ARMED mismatches -> -EAGAIN */
    writel_fake(0x10000U + 4U, 0x40U);
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0x0U);
    if (kms_poll_head_latched_locked(&dev, 0) != -EAGAIN || !dev.heads[0].hw_win_latch_pending)
        return 7;
    /* 4c. Window ARMED matches with GET == PUT -> Window latch clears, Core still pending */
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xaa0001U);
    if (kms_poll_head_latched_locked(&dev, 0) != -EAGAIN || dev.heads[0].hw_win_latch_pending ||
        !dev.heads[0].hw_cur_latch_pending)
        return 8;
    /* 4d. Core ARMED already matches while Core GET != PUT -> -EAGAIN, Core latch remains pending */
    writel_fake(NVDISP_CORE_ARMED_BAR0_OFF + NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_CTX_CURSOR0, 0xbb0002U);
    if (kms_poll_head_latched_locked(&dev, 0) != -EAGAIN || !dev.heads[0].hw_cur_latch_pending)
        return 9;
    /* 4e. Advance Core GET == PUT while Core ARMED cursor context mismatches -> -EAGAIN, latch remains pending */
    writel_fake(4U, 0x20U);
    writel_fake(NVDISP_CORE_ARMED_BAR0_OFF + NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_CTX_CURSOR0, 0x0U);
    if (kms_poll_head_latched_locked(&dev, 0) != -EAGAIN || !dev.heads[0].hw_cur_latch_pending)
        return 10;
    /* 4f. Core ARMED cursor context matches with GET == PUT -> Core latch clears and returns 0 */
    writel_fake(NVDISP_CORE_ARMED_BAR0_OFF + NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_CTX_CURSOR0, 0xbb0002U);
    if (kms_poll_head_latched_locked(&dev, 0) != 0 || dev.heads[0].hw_cur_latch_pending)
        return 11;
    /* 4g. With pending latches, pci_removed returns -EBUSY without touching BAR0 readl() */
    dev.heads[0].hw_win_latch_pending = true;
    dev.heads[0].hw_cur_latch_pending = true;
    dev.pci_removed = true;
    bar0_read_calls = 0;
    if (kms_poll_head_latched_locked(&dev, 0) != -EBUSY || bar0_read_calls != 0)
        return 12;

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "abandon_latch.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)


if __name__ == "__main__":
    unittest.main()
