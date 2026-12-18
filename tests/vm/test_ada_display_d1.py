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
        confirmed_fn = (
            extract_function(source, "static inline bool kms_rm_free_status_confirmed(")
            + "\n"
            + extract_function(source, "static bool kms_rm_free_confirmed(")
        )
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
    int bar1_lock;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    struct page **pages; void *kmap_addr; u32 refcount;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u64 export_token;
    u32 fb_slot;
    u32 unconfirmed_ctxdma_handle;
    bool exported;
    bool deferred_free;
};
struct ida { u64 bits[1024]; };
static inline int ida_alloc_range(struct ida *ida, unsigned int min, unsigned int max, int gfp) {
    unsigned int s;
    (void)gfp;
    for (s = min; s <= max && s < 65536U; s++) {
        u64 mask = 1ULL << (s & 63U);
        if ((ida->bits[s >> 6] & mask) == 0ULL) {
            ida->bits[s >> 6] |= mask;
            return (int)s;
        }
    }
    return -28;
}
static inline void ida_free(struct ida *ida, unsigned int id) {
    if (id < 65536U)
        ida->bits[id >> 6] &= ~(1ULL << (id & 63U));
}
/* #1272 dynamic BAR1 / sysmem-pin hooks used by kms_free_memory_entry. */
static inline void put_page(struct page *p) { (void)p; }
static inline void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static inline void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static inline void nv_rs_rmapi_os_release_kms_pages(u64 t) { (void)t; }
static inline void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
static inline void kms_release_sysmem_dma(struct nv_rs_kms_mem_entry *e) { (void)e; }
static inline void kms_release_sysmem_pages(struct nv_rs_kms_mem_entry *e) {
    u32 i;
    if (e->mem.pages) {
        for (i = 0; i < e->mem.page_count; i++)
            if (e->mem.pages[i]) put_page(e->mem.pages[i]);
        kvfree(e->mem.pages);
        e->mem.pages = NULL;
    }
    if (e->mem.sysmem_pin_token) {
        nv_rs_rmapi_os_release_kms_pages(e->mem.sysmem_pin_token);
        e->mem.sysmem_pin_token = 0;
    }
}
static inline struct nv_rs_kms_mem_entry *kms_alloc_mem_entry(void) {
    return (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(struct nv_rs_kms_mem_entry));
}
static inline void kms_free_mem_entry_shell(struct nv_rs_kms_mem_entry *e) { free(e); }
struct nv_rs_kms_device {
    u32 gpu_id; u32 h_client;
    bool rm_disp_ready; bool hw_channels_ready; bool hw_quiescing; bool pci_removed;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
    struct list_head mem_list;
    struct list_head deferred_free_list;
    int deferred_free_work;
    u32 deferred_free_backoff_ms;
    bool deferred_free_armed;
    unsigned long deferred_free_deadline;
    bool deferred_free_closing;
    struct ida fb_slot_ida;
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
static u32 kms_rm_free_status(u32 h_root, u32 h_parent, u32 h_old) {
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

    /* 5. Slot-wrap uniqueness: IDA never collides with a live slot */
    m1 = kms_import_dmabuf_dma(&dev, 0x300000000ULL, 4096, 0);
    if (!m1 || m1->rm_mem_handle != (NV_KMS_H_FB_MEM_BASE + 1U)) return 15;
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
    /* Subsequent allocation MUST skip m2's slot while RM_FREE is still pending */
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
        rm_free_fn = extract_function(ms, "static u32 kms_rm_free_status(")
        self.assertIn("cmd.status = 0xffffU;", rm_free_fn)

        # Scanout pinning & emergency quiesce on failed head disable / teardown
        teardown_ret = extract_function(drm, "static void nv_rs_drm_teardown_retained(")
        destroy_fn = extract_function(drm, "static void nv_rs_drm_destroy_device(")
        unplug_fn = extract_function(drm, "static void nv_rs_drm_unplug_locked(")
        remove_fn = extract_function(drm, "static void nv_rs_drm_cb_gpu_remove(")
        postclose_fn = extract_function(drm, "static void nv_rs_drm_postclose(")
        retry_dis_fn = extract_function(drm, "static bool nv_rs_crtc_retry_pending_disable(")
        retry_act_fn = extract_function(drm, "static void nv_rs_drm_retry_active_retained(")
        conn_det_fn = extract_function(drm, "static enum drm_connector_status nv_rs_conn_detect(")
        setup_kms_fn = extract_function(drm, "static int nv_rs_setup_kms_objects(")
        alloc_dev_fn = extract_function(ms, "static long nv_rs_modeset_alloc_device(")
        self.assertIn("nv_kms.quiesce_device(", teardown_ret)
        self.assertIn("nv_rs_drm_teardown_retained(", destroy_fn)
        self.assertIn("nv_rs_drm_teardown_retained(", unplug_fn)
        self.assertIn("nv_rs_drm_unplug_locked(", remove_fn)
        self.assertIn("nv_rs_crtc_retry_pending_disable(", postclose_fn)
        self.assertIn("nv_rs_crtc_retry_pending_disable(", retry_act_fn)
        self.assertIn("drm_modeset_lock(&nv_crtc->base.mutex, NULL)", retry_dis_fn)
        self.assertIn("!nv_crtc->base.state->active", retry_dis_fn)
        self.assertNotIn("nv_rs_drain_retained_primes_locked(", rel_prime)
        self.assertIn("if ((force || readonly_probe) && nv_dev->kms_dev)", conn_det_fn)
        self.assertIn("DRM_CONNECTOR_POLL_CONNECT", setup_kms_fn)
        self.assertIn("DRM_CONNECTOR_POLL_DISCONNECT", setup_kms_fn)
        self.assertIn("!has_device && !atomic_read(&f->abi_established)", alloc_dev_fn)
        self.assertLess(
            alloc_dev_fn.index("if (atomic_read(&f->abi_mismatch))"),
            alloc_dev_fn.index("atomic_set(&f->abi_established, 1);"),
        )
        self.assertIn("nv_rs_drm_schedule_retained_retry(nv_dev, true);", rel_prime)
        self.assertIn("verify_stage2_matches_running_srcversion 0", reload_stage1)
        self.assertIn("verify_stage2_matches_running_srcversion 1", reload_stage1)
        self.assertIn("stage_and_verify_stage2_rollback", reload_stage1)
        self.assertIn("mutex_trylock(&dev->commit_lock)", extract_function(ms, "static int kms_poll_head_latched("))
        self.assertIn('"nv_rs_kms_get_ops_v2"', reload_stage1)
        self.assertIn('"nv_rs_kms_get_ops"', reload_stage1)
        self.assertIn("awk -v sym=", reload_stage1)
        self.assertIn("modinfo -F srcversion", reload_stage1)
        self.assertIn("modinfo -F parm", reload_stage1)
        self.assertIn("modinfo -F vermagic", reload_stage1)
        stop_vbl_fn = extract_function(ms, "static void kms_stop_vblanks_and_irqs(")
        td_hw_fn = extract_function(ms, "static int kms_teardown_hw_client(")
        self.assertLess(
            stop_vbl_fn.index("mutex_unlock(&dev->commit_lock);"),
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
            unplug_fn.index("drm_atomic_helper_shutdown(dev);"),
            unplug_fn.index("WRITE_ONCE(found->shutdown_done, true);"),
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
        self.assertIn("sync_ctxdma_bind_inputs(node, gpu_id, client, h_ctxdma, node_update, ms_update);", gsp_route)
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
            cb_rem_fn.index("WRITE_ONCE(dev->pci_removed, true);"),
        )
        # PRRT_kwDOV-kH5s7E231K: kms_commit_head keeps the brief tearing-flip Window GET
        # poll inside dev->commit_lock and re-checks READ_ONCE(dev->pci_removed) so
        # nv_rs_ms_cb_remove()'s commit_lock barrier drains every BAR0 MMIO read.
        commit_head_fn = extract_function(ms, "static int kms_commit_head(")
        self.assertLess(
            commit_head_fn.index("if (ret == 0 && wait_win_ctrl && !READ_ONCE(dev->pci_removed))"),
            commit_head_fn.index("mutex_unlock(&dev->commit_lock);"),
        )
        self.assertNotIn(
            "nvdisp_pb_wait_idle",
            commit_head_fn[commit_head_fn.index("mutex_unlock(&dev->commit_lock);"):],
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
        # Round-2 R2-12 + #1553: fence_ctx_closing coordinates close cancel pass with fence creation
        prime_fence_fn = extract_function(drm, "static struct dma_fence *nv_rs_create_prime_fence(")
        sem_fence_fn = extract_function(drm, "static struct dma_fence *nv_rs_create_semsurf_fence(")
        close_fn_chk = extract_function(drm, "static void nv_rs_gem_close_object(")
        self.assertLess(
            close_fn_chk.index("WRITE_ONCE(nv_gem->fence_ctx_closing, true);"),
            close_fn_chk.index("nv_rs_cancel_active_fences(nv_gem)"),
        )
        for fn_body in (prime_fence_fn, sem_fence_fn):
            self.assertIn("ctx_gem->fence_ctx_closing", fn_body)
            self.assertIn("list_add_tail(&nf->active_link, &nv_rs_active_fences);", fn_body)
            self.assertIn("cancel_delayed_work_sync(&nf->timeout_work)", fn_body)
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
        self.assertIn("abi_version != NV_RS_KMS_ABI_VERSION", ops_v2)
        self.assertIn("ops_size != sizeof(*out_ops)", ops_v2)
        self.assertIn("head_commit_size != sizeof(struct nv_rs_kms_head_commit)", ops_v2)
        self.assertIn("return -EINVAL;", ops_v2)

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
        self.assertIn("if (do_modeset ? need_ilut : (hs->hw_ilut_dirty || need_ilut != hs->hw_ilut_armed))", commit_fn)
        self.assertIn("nvdisp_win_present_control(commit->tearing != 0)", commit_fn)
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
        self.assertIn("nvdisp_core_is_c9_plus(dev)", crc_fn)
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
static bool mapped_active, range_violation;
static unsigned long mapped_size;

static inline void check_vram_access(const volatile void *addr, size_t len) {{
    uintptr_t base = (uintptr_t)fake_vram;
    uintptr_t ptr = (uintptr_t)addr;
    if (!mapped_active || ptr < base || (ptr - base) + len > mapped_size ||
        (ptr - base) + len > sizeof(fake_vram))
        range_violation = true;
}}
static inline void writel(u32 v, volatile void *addr) {{
    check_vram_access(addr, sizeof(v));
    if (!range_violation)
        memcpy((void *)addr, &v, sizeof(v));
}}
static inline u32 readl(const volatile void *addr) {{
    u32 v = 0;
    check_vram_access(addr, sizeof(v));
    if (!range_violation)
        memcpy(&v, (const void *)addr, sizeof(v));
    return v;
}}
static inline void wmb(void) {{ wmb_calls++; }}
static void *ioremap_wc(u64 phys, unsigned long sz) {{
    (void)phys;
    ioremap_calls++;
    if (fail_ioremap) return NULL;
    mapped_size = sz;
    mapped_active = true;
    return (void *)fake_vram;
}}
static void iounmap(void *va) {{
    (void)va;
    mapped_active = false;
    iounmap_calls++;
}}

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

int run_lut_init_tests(u16 *out_base_rgb, u16 *out_olut_rgb, u32 out_cap) {{
    struct nv_rs_kms_device dev;
    u32 i;

    if (NVDISP_LUT_TOTAL_ENTRIES > out_cap ||
        (0x2100UL + (unsigned long)NVDISP_LUT_TOTAL_ENTRIES * 8UL) > sizeof(fake_vram))
        return 11;

    /* 1. Happy path: populates base[0..1028] @ 0x0000 and output[0..1028] @ 0x2100 */
    memset(&dev, 0, sizeof(dev));
    memset(fake_vram, 0xaa, sizeof(fake_vram));
    memset(&fake_mem, 0, sizeof(fake_mem));
    fake_mem.is_vidmem = 1;
    fake_mem.rm_ctxdma_handle = 0xa0001U;
    fake_mem.bar1_phys = 0x10000000ULL;
    alloc_calls = free_calls = ioremap_calls = iounmap_calls = wmb_calls = 0;
    fail_alloc = fail_ioremap = false;
    mapped_active = range_violation = false;
    mapped_size = 0UL;

    kms_init_default_lut(&dev);
    if (dev.default_lut != &fake_mem) return 1;
    if (alloc_calls != 1 || free_calls != 0 || ioremap_calls != 1 || iounmap_calls != 1 || wmb_calls != 1)
        return 2;
    if (range_violation || mapped_active || mapped_size < (0x2100UL + 1029UL * 8UL))
        return 10;
    for (i = 0; i < NVDISP_LUT_TOTAL_ENTRIES; i++) {{
        u16 b[4], o[4];
        memcpy(b, fake_vram + i * 8U, sizeof(b));
        memcpy(o, fake_vram + 0x2100U + i * 8U, sizeof(o));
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
                ctypes.c_uint32,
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
            self.assertEqual(lib.run_lut_init_tests(base_arr, olut_arr, 1029), 0)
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
    bool hw_ilut_dirty;
    bool hw_crc_disarm_pending;
    bool hw_win_latch_pending;
    bool hw_cur_latch_pending;
    bool hw_dsc_enabled;
    struct {{ u32 unused; }} hw_dsc_plan;
    bool crc_notifier_ready;
    u32 hw_dpy_id;
    u32 hw_pending_cleanup_dpy_mask;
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
    u32 dsc_disconnected_mask;
    u32 dsc_pending_power_off_mask;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};
static inline bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev) {{
    return dev->caps.core_channel_class >= 0xc97dU;
}}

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
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *dev, u32 a, u32 b, u32 c) {{
    (void)dev; (void)a; (void)b; (void)c;
}}
static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *dev, u32 dpy_id) {{
    return (dev->dsc_disconnected_mask & dpy_id) != 0U;
}}
static void kms_dp_set_pending_power_off(struct nv_rs_kms_device *dev, u32 dpy_id, bool bump_gen) {{
    (void)bump_gen;
    if ((dev->dsc_disconnected_mask & dpy_id) == 0U)
        dev->dsc_pending_power_off_mask |= dpy_id;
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

    /* 5b. PRRT_kwDOV-kH5s7E06Ow: confirmed-disconnected DSC and non-DSC sinks MUST NOT
     * trigger monitor power-off or re-arm dsc_pending_power_off_mask on emergency disable. */
    dev.dsc_disconnected_mask = 0x0800U;
    dev.dsc_pending_power_off_mask = 0U;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_dpy_id = 0x0800U;
    dev.heads[0].hw_sor = 0U;
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 45;
    if (mon_power_off_calls != 0 || (dev.dsc_pending_power_off_mask & 0x0800U) != 0U) return 46;
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = false;
    dev.heads[0].hw_dpy_id = 0x0800U;
    reset_counters();
    if (kms_hw_disable_head(&dev, 0, 0x2000U, &dummy_core_ctrl, &dummy_win_ctrl) != 0) return 47;
    if (mon_power_off_calls != 0 || (dev.dsc_pending_power_off_mask & 0x0800U) != 0U) return 48;
    dev.dsc_disconnected_mask = 0U;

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
        fp16_fn = extract_function(drm, "static bool nv_rs_drm_fourcc_is_fp16(")
        async_prog_fn = extract_function(drm, "static bool nv_rs_async_flip_fb_programmable(")
        crtc_chk_fn = extract_function(drm, "static int nv_rs_crtc_atomic_check(")
        drain_ret_fn = extract_function(drm, "static void nv_rs_crtc_drain_retiring_fbs_locked(")
        try_ret_ex_fn = extract_function(drm, "static int nv_rs_crtc_try_retire_latched_ex(")
        try_ret_fn = extract_function(drm, "static int nv_rs_crtc_try_retire_latched(")
        ret_flush_fn = extract_function(drm, "static void nv_rs_crtc_retire_on_flush(")
        swap_fn = extract_function(drm, "static void nv_rs_crtc_swap_pinned_fbs(")
        dis_col_fn = extract_function(drm, "static int nv_rs_crtc_try_hw_disable_collect(")
        retry_dis_fn = extract_function(drm, "static bool nv_rs_crtc_retry_pending_disable(")
        ev_client_fn = extract_function(drm, "static bool nv_rs_crtc_event_has_client(")
        ev_deliver_fn = extract_function(drm, "static void nv_rs_crtc_deliver_event(")
        ev_deliver_vbl_fn = extract_function(
            drm, "static void nv_rs_crtc_deliver_event_with_vblank_ref("
        )
        take_pend_fn = (
            extract_function(drm, "static bool nv_rs_crtc_pending_latched_locked(")
            + "\n"
            + extract_function(drm, "static void nv_rs_crtc_take_pending_locked(")
        )
        detach_comp_fn = extract_function(drm, "static void nv_rs_crtc_detach_event_completion(")
        complete_det_fn = extract_function(drm, "static void nv_rs_crtc_complete_detached(")
        cancel_ev_fn = extract_function(drm, "static void nv_rs_crtc_cancel_failed_event(")
        retry_ev_fn = extract_function(drm, "static bool nv_rs_crtc_retry_pending_event(")
        atomic_dis_fn = extract_function(drm, "static void nv_rs_crtc_atomic_disable(")
        flush_fn = extract_function(drm, "static void nv_rs_crtc_atomic_flush(")
        rel_prime_fn = extract_function(drm, "static void nv_rs_release_prime_fb(")
        td_fn = extract_function(drm, "static void nv_rs_drm_teardown_retained(")
        retry_act_fn = extract_function(drm, "static void nv_rs_drm_retry_active_retained(")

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
static int kms_move_cursor(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) {{ (void)d; (void)h; (void)x; (void)y; return 0; }}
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
static int kms_prepare_scanout(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{ (void)d; (void)m; return 0; }}
static void kms_set_drm_master(u32 g, u32 p, u64 t) {{ (void)g; (void)p; (void)t; }}
static struct nv_rs_kms_memory *kms_import_dmabuf_dma(struct nv_rs_kms_device *d, u64 a, u64 s, u8 b) {{ (void)d; (void)a; (void)s; (void)b; return NULL; }}
static int kms_quiesce_device(struct nv_rs_kms_device *d) {{ (void)d; return 0; }}
static int kms_wait_head_latched(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; return 0; }}
static int kms_poll_head_latched(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; return 0; }}
static void kms_abandon_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{ (void)d; (void)m; }}
static u32 kms_get_ready_head_mask(struct nv_rs_kms_device *d) {{ (void)d; return 1U; }}
{ops_v2_fn}
int run_ops_test(void) {{
    struct nv_rs_kms_ops ops;
    memset(&ops, 0xaa, sizeof(ops));
    if (nv_rs_kms_get_ops_v2(&ops, 1U, sizeof(ops), sizeof(struct nv_rs_kms_head_commit)) != -EINVAL) return 1;
    if (nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops) - 8U, sizeof(struct nv_rs_kms_head_commit)) != -EINVAL) return 2;
    if (nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops), sizeof(struct nv_rs_kms_head_commit) - 1U) != -EINVAL) return 10;
    {{
        const u8 *raw = (const u8 *)&ops;
        for (size_t k = 0; k < sizeof(ops); k++) {{
            if (raw[k] != 0xaaU) return 3; /* untouched on mismatch */
        }}
    }}
    if (nv_rs_kms_get_ops_v2(&ops, NV_RS_KMS_ABI_VERSION, sizeof(ops), sizeof(struct nv_rs_kms_head_commit)) != 0) return 4;
    if (ops.abi_version != NV_RS_KMS_ABI_VERSION || ops.ops_size != (u32)sizeof(ops) ||
        ops.readonly_probe != 1U || !ops.prepare_scanout || !ops.import_dmabuf_dma || !ops.quiesce_device ||
        !ops.wait_head_latched || !ops.poll_head_latched || !ops.abandon_memory)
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
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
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
struct drm_framebuffer {{ struct {{ u32 id; }} base; int refs; u32 width, height; u32 pitches[4]; u32 offsets[4]; u64 modifier; struct drm_format_info *format; }};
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
#define DRM_FORMAT_ABGR16161616F 0x48344241U
#define DRM_FORMAT_XBGR16161616F 0x48344258U
#define NV_RS_GEM_DMABUF 1
typedef int nv_rs_drm_atomic_state_t;
struct drm_format_info {{ u32 format; }};
struct completion {{ int done; int released; }};
struct dma_fence {{ int err; int signaled; int refs; }};
struct drm_pending_event {{
    struct completion *completion;
    void (*completion_release)(struct completion *);
    struct dma_fence *fence;
    void *file_priv;
}};
struct drm_pending_vblank_event {{ struct drm_pending_event base; }};
struct drm_gem_object {{ int dummy; }};
struct nv_rs_prime_retain {{
    struct list_head link;
    struct nv_rs_kms_memory *kms_mem;
    struct drm_gem_object *gem_obj;
}};
static int event_send_calls = 0;
static int event_cancel_calls = 0;
static inline void dma_fence_set_error(struct dma_fence *f, int err) {{ f->err = err; }}
static inline void dma_fence_signal(struct dma_fence *f) {{ f->signaled++; }}
static inline void dma_fence_put(struct dma_fence *f) {{ f->refs--; }}
static inline void complete_all(struct completion *c) {{ c->done++; }}
struct drm_device;
struct drm_crtc;
static inline void drm_crtc_vblank_off(struct drm_crtc *c) {{ (void)c; }}
static inline void drm_event_cancel_free(struct drm_device *d, struct drm_pending_event *p) {{
    (void)d; (void)p; event_cancel_calls++;
}}
static inline void drm_modeset_lock(int *m, void *ctx) {{ (void)ctx; (*m)++; }}
static inline void drm_modeset_unlock(int *m) {{ (*m)--; }}
struct drm_device {{ struct nv_rs_drm_device *dev_private; int event_lock; }};
struct drm_crtc_state;
struct drm_crtc {{ struct drm_device *dev; struct drm_plane *primary; struct drm_plane *cursor; struct drm_crtc_state *state; int mutex; }};
struct drm_plane {{ struct drm_plane_state *state; }};
struct drm_plane_state {{ struct drm_framebuffer *fb; bool visible; int crtc_x, crtc_y; u32 crtc_w, crtc_h; u32 src_x, src_y, src_w, src_h; }};
struct drm_display_mode {{ u32 clock, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal, flags; }};
struct drm_crtc_state {{ bool enable, active, async_flip; struct drm_display_mode adjusted_mode; struct drm_pending_vblank_event *event; }};
struct nv_rs_retiring_fb;
struct nv_rs_crtc_state {{
    struct drm_crtc_state base;
    struct nv_rs_retiring_fb *retire_node_p;
    struct nv_rs_retiring_fb *retire_node_c;
    int disable_rc;
}};
#define to_nv_crtc_state(s) container_of((s), struct nv_rs_crtc_state, base)
#define drm_atomic_crtc_needs_modeset(s) ((void)(s), false)
struct nv_rs_kms_memory {{ int no_scanout; u8 is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle; }};
struct scatterlist {{ u64 dma; }};
struct sg_table {{ u32 nents; struct scatterlist *sgl; }};
struct pci_dev {{ int dev; }};
#define DMA_TO_DEVICE 1
static inline void dma_sync_sgtable_for_device(int *dev, struct sg_table *sgt, int dir) {{
    (void)dev; (void)sgt; (void)dir;
}}
struct nv_rs_gem_object {{ int kind; struct sg_table *import_sgt; struct sg_table *fbdev_sgt; struct nv_rs_kms_memory *kms_mem; }};
struct nv_rs_drm_fb {{ struct drm_framebuffer base; bool has_modifier; struct nv_rs_kms_memory *prime_kms_mem; struct nv_rs_prime_retain *prime_retain; struct nv_rs_gem_object *nv_gem; }};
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
    u32 src_x, src_y, src_w, src_h;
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
    int cursor_lock;
    u32 hw_cursor_fb_id;
    int scanout_pin_lock;
    struct drm_framebuffer *pinned_primary_fb;
    struct drm_framebuffer *pinned_cursor_fb;
    struct list_head retiring_fbs;
    u64 retire_seq;
    bool disable_pending;
    bool ilut_dirty;
    bool pending_flip_valid;
    bool pending_flip_awaiting_latch;
    bool pending_flip_vblank_ref;
    bool pending_event_is_disable;
    int pending_flip_last_rc;
    struct nv_rs_kms_head_commit pending_flip_commit;
    struct drm_framebuffer *pending_flip_primary_fb;
    struct drm_framebuffer *pending_flip_cursor_fb;
    struct nv_rs_retiring_fb *pending_flip_node_p;
    struct nv_rs_retiring_fb *pending_flip_node_c;
    struct drm_pending_vblank_event *pending_event;
}};
struct nv_rs_drm_device {{
    struct {{ u8 display_present; u32 core_channel_class; u32 window_channel_class; }} caps;
    void *kms_dev;
    struct pci_dev *pdev;
    u32 num_heads;
    u32 num_connectors;
    bool mode_config_inited;
    bool shutdown_done;
    int teardown_retained_lock;
    int retained_prime_drain_lock;
    int retained_prime_lock;
    struct list_head retained_prime_list;
    u32 retained_retry_backoff_ms;
    u32 active_retry_attempts;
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
static int vblank_refcount = 0;
static int vblank_get_rc = 0;
static int event_arm_calls = 0;
static struct drm_pending_vblank_event *delivered_events[16];
static struct dma_fence *delivered_event_fences[16];
static int delivered_event_count = 0;
static inline void mock_complete_delivered_event(struct drm_pending_vblank_event *e) {{
    if (delivered_event_count < 16) {{
        delivered_events[delivered_event_count] = e;
        delivered_event_fences[delivered_event_count] = e ? e->base.fence : NULL;
        delivered_event_count++;
    }}
    if (e && e->base.fence) {{
        struct dma_fence *f = e->base.fence;
        e->base.fence = NULL;
        dma_fence_signal(f);
        dma_fence_put(f);
    }}
    event_send_calls++;
}}
static inline int drm_crtc_vblank_get(struct drm_crtc *c) {{
    (void)c;
    if (vblank_get_rc != 0) return vblank_get_rc;
    vblank_refcount++;
    return 0;
}}
static inline void drm_crtc_vblank_put(struct drm_crtc *c) {{ (void)c; vblank_refcount--; }}
static inline void drm_crtc_arm_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e) {{
    (void)c;
    /* Linux drm_crtc_arm_vblank_event consumes the caller's vblank reference on delivery. */
    vblank_refcount--;
    event_arm_calls++;
    mock_complete_delivered_event(e);
}}
static inline void drm_crtc_send_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e) {{
    (void)c;
    mock_complete_delivered_event(e);
}}
static bool modeset = true;
static bool readonly_probe = false;
#define NV_RS_DRM_MAX_ACTIVE_RETRIES 6U
static int active_retry_schedule_calls = 0;
static void nv_rs_drm_schedule_retained_retry_impl(struct nv_rs_drm_device *d, bool made_progress, bool reset_attempts) {{
    (void)d; (void)made_progress; (void)reset_attempts;
    active_retry_schedule_calls++;
}}
static int commit_rc = -EBUSY;
static bool mock_reject_tearing_einval = false;
static u8 last_commit_tearing = 0;
static int quiesce_rc = 0;
static int wait_latch_rc = 0;
static int wait_latch_calls = 0;
static int wait_latch_commit_seq = -1;
static int poll_latch_rc = 0;
static int poll_latch_calls = 0;
static struct nv_rs_kms_memory *poll_latch_latched_mem = NULL;
static int poll_latch_commit_seq[16];
static int poll_latch_log_n = 0;
static int commit_calls = 0;
static u8 commit_log_tearing[16];
static int commit_log_rc[16];
static int commit_log_n = 0;
static struct nv_rs_kms_memory *last_commit_primary_mem = NULL;
static int last_commit_rc = 0;
static int mock_commit_head(void *dev, const struct nv_rs_kms_head_commit *c) {{
    int rc;
    (void)dev;
    commit_calls++;
    last_commit_primary_mem = c ? c->primary_mem : NULL;
    last_commit_tearing = c ? c->tearing : 0;
    if (mock_reject_tearing_einval && c && c->tearing != 0)
        rc = -EINVAL;
    else
        rc = commit_rc;
    if (commit_log_n < 16) {{
        commit_log_tearing[commit_log_n] = last_commit_tearing;
        commit_log_rc[commit_log_n] = rc;
        commit_log_n++;
    }}
    last_commit_rc = rc;
    return rc;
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
    wait_latch_calls++;
    wait_latch_commit_seq = commit_calls;
    return wait_latch_rc;
}}
static int mock_poll_head_latched(void *dev, u32 head) {{
    (void)dev; (void)head;
    poll_latch_calls++;
    if (poll_latch_log_n < 16)
        poll_latch_commit_seq[poll_latch_log_n++] = commit_calls;
    if (poll_latch_latched_mem != NULL)
        return (last_commit_primary_mem == poll_latch_latched_mem) ? 0 : -EAGAIN;
    return poll_latch_rc;
}}
static int mock_free_mem_rc = 0;
static int mock_free_mem_calls = 0;
static int mock_free_memory(void *dev, struct nv_rs_kms_memory *m) {{
    (void)dev; (void)m;
    mock_free_mem_calls++;
    return mock_free_mem_rc;
}}
static struct {{
    int (*commit_head)(void *, const struct nv_rs_kms_head_commit *);
    int (*validate_mode)(void *, u32, u32, u32, const struct nv_rs_kms_mode_timings *, u32);
    int (*quiesce_device)(void *);
    int (*wait_head_latched)(void *, u32);
    int (*poll_head_latched)(void *, u32);
    int (*free_memory)(void *, struct nv_rs_kms_memory *);
}} nv_kms = {{
    .commit_head = mock_commit_head,
    .quiesce_device = mock_quiesce_device,
    .wait_head_latched = mock_wait_head_latched,
    .poll_head_latched = mock_poll_head_latched,
    .free_memory = mock_free_memory,
}};
static bool drain_primes_set_poll = false;
static int drain_primes_flip_poll_rc = 0;
static bool nv_rs_drain_retained_primes_locked(struct nv_rs_drm_device *d, struct list_head *to_put) {{
    (void)d; (void)to_put;
    if (drain_primes_set_poll) {{
        poll_latch_rc = drain_primes_flip_poll_rc;
        drain_primes_set_poll = false;
    }}
    return true;
}}
static void nv_rs_put_drained_primes(struct list_head *to_put) {{
    (void)to_put;
    if (tracked_td_lock && *tracked_td_lock > 0) put_while_td_locked++;
}}
static bool last_retry_made_progress = false;
static int retry_while_prime_locked = 0;
static int *tracked_prime_drain_lock = NULL;
static int *tracked_prime_lock = NULL;
static void nv_rs_drm_schedule_retained_retry(struct nv_rs_drm_device *d, bool made_progress) {{
    (void)d;
    if (tracked_td_lock && *tracked_td_lock > 0) put_while_td_locked++;
    if ((tracked_prime_drain_lock && *tracked_prime_drain_lock > 0) ||
        (tracked_prime_lock && *tracked_prime_lock > 0))
        retry_while_prime_locked++;
    last_retry_made_progress = made_progress;
    retry_schedule_calls++;
}}
{fp16_fn}
{async_prog_fn}
{crtc_chk_fn}
{put_ret_fn}
{has_pin_fn}
{has_ret_fn}
{drain_ret_fn}
{try_ret_ex_fn}
{try_ret_fn}
{ret_flush_fn}
{swap_fn}
{dis_col_fn}
{retry_dis_fn}
{ev_client_fn}
{ev_deliver_fn}
{ev_deliver_vbl_fn}
{take_pend_fn}
{detach_comp_fn}
{complete_det_fn}
{cancel_ev_fn}
{retry_ev_fn}
{atomic_dis_fn}
static void nv_rs_fill_commit_audio_eld(struct nv_rs_drm_connector *c, struct nv_rs_kms_head_commit *cm) {{ (void)c; (void)cm; }}
{flush_fn}
{rel_prime_fn}
{td_fn}
{retry_act_fn}
static void mock_comp_release(struct completion *c) {{ c->released++; }}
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
    struct nv_rs_kms_memory mem_a = {{ .rm_ctxdma_handle = 1U }}, mem_b = {{ .rm_ctxdma_handle = 2U }}, mem_c = {{ .rm_ctxdma_handle = 3U }};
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
    /* 2. Failed disable (-EBUSY) MUST keep both FBs pinned even after userspace drops refs
     * AND store disable_rc in the atomic CRTC state for atomic_flush out-fence propagation. */
    {{
        struct nv_rs_crtc_state dis_cs = {{ .base = {{ .enable = false, .active = false }} }};
        mock_new_crtc_state = &dis_cs.base;
        commit_rc = -EBUSY;
        nv_rs_crtc_atomic_disable(&dev.crtcs[0].base, &atomic_state);
        if (dis_cs.disable_rc != -EBUSY) return 2;
    }}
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
     * A remains pinned while B acquires no scanout pin, AND the flip event is CANCELED with
     * -EBUSY on its out-fence (NEVER falsely reported as a completed flip!). */
    {{
        struct completion fail_comp = {{ 0 }};
        struct dma_fence fail_fence = {{ .refs = 1 }};
        struct drm_pending_vblank_event fail_ev = {{
            .base = {{
                .completion = &fail_comp,
                .completion_release = mock_comp_release,
                .fence = &fail_fence,
            }},
        }};
        event_send_calls = 0;
        event_cancel_calls = 0;
        cs.base.event = &fail_ev;
        commit_rc = -EBUSY;
        ps.fb = &fb_b.base;
        if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != 0) return 21;
        nv_rs_crtc_atomic_flush(&dev2.crtcs[0].base, &atomic_state);
        if (commit_calls != 4 || last_commit_primary_mem != &mem_b || last_commit_rc != -EBUSY)
            return 16;
        if (cs.base.event != NULL || event_send_calls != 0 || event_cancel_calls != 1 ||
            fail_fence.err != -EBUSY || fail_fence.signaled != 1 || fail_fence.refs != 0 ||
            fail_comp.done != 1 || fail_comp.released != 1)
            return 28;
    }}
    if (fb_a.base.refs != 1 || fb_b.base.refs != 1 ||
        dev2.crtcs[0].pinned_primary_fb != &fb_a.base ||
        !list_empty(&dev2.crtcs[0].retiring_fbs))
        return 14;
    /* C succeeds in atomic_flush: delivers flip event normally and moves A to retiring_fbs */
    {{
        struct drm_pending_vblank_event ok_ev = {{ 0 }};
        event_send_calls = 0;
        event_cancel_calls = 0;
        cs.base.event = &ok_ev;
        commit_rc = 0;
        ps.fb = &fb_c2.base;
        if (nv_rs_crtc_atomic_check(&dev2.crtcs[0].base, &atomic_state) != 0) return 22;
        nv_rs_crtc_atomic_flush(&dev2.crtcs[0].base, &atomic_state);
        if (cs.base.event != NULL || event_send_calls != 1 || event_cancel_calls != 0)
            return 29;
    }}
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

    /* 6. Active retry worker retries pending disable even when retiring_fbs and
     * retained_prime_list are BOTH empty, and NEVER disables a head re-enabled by
     * another atomic commit! */
    {{
        struct nv_rs_drm_device dev3;
        struct drm_device drm_dev3;
        struct drm_crtc_state st3 = {{ .active = false }};
        struct drm_framebuffer fb_d = {{ .refs = 1 }};
        memset(&dev3, 0, sizeof(dev3));
        memset(&drm_dev3, 0, sizeof(drm_dev3));
        drm_dev3.dev_private = &dev3;
        dev3.kms_dev = &dummy_kms2;
        dev3.num_heads = 1;
        dev3.mode_config_inited = true;
        dev3.crtcs[0].base.dev = &drm_dev3;
        dev3.crtcs[0].base.state = &st3;
        INIT_LIST_HEAD(&dev3.retained_prime_list);
        INIT_LIST_HEAD(&dev3.crtcs[0].retiring_fbs);
        tracked_td_lock = &dev3.teardown_retained_lock;
        nv_rs_crtc_retire_on_flush(&dev3.crtcs[0], &fb_d, NULL, NULL, NULL);
        drm_framebuffer_put(&fb_d); /* only scanout pin remains */
        dev3.crtcs[0].disable_pending = true;
        active_retry_schedule_calls = 0;

        /* 6a. Re-enabled CRTC (state->active == true) must NOT be disabled by retry worker! */
        st3.active = true;
        commit_calls = 0;
        commit_rc = 0;
        nv_rs_drm_retry_active_retained(&dev3);
        if (commit_calls != 0 || !dev3.crtcs[0].disable_pending || fb_d.refs != 1)
            return 30;

        /* 6b. Inactive CRTC with -EBUSY retries hardware disable and reschedules active worker! */
        st3.active = false;
        commit_calls = 0;
        commit_rc = -EBUSY;
        active_retry_schedule_calls = 0;
        nv_rs_drm_retry_active_retained(&dev3);
        if (commit_calls != 3 || !dev3.crtcs[0].disable_pending || fb_d.refs != 1 ||
            active_retry_schedule_calls != 1)
            return 31;

        /* 6c. Inactive CRTC when KMS recovers clears disable_pending, drops FB pin, stops retry! */
        commit_calls = 0;
        commit_rc = 0;
        active_retry_schedule_calls = 0;
        nv_rs_drm_retry_active_retained(&dev3);
        if (commit_calls != 1 || dev3.crtcs[0].disable_pending || fb_d.refs != 0 ||
            active_retry_schedule_calls != 0)
            return 32;

        /* 7. Failed active->inactive atomic_disable MUST propagate disable_rc to the
         * inactive CRTC's OUT_FENCE in atomic_flush (never falsely reporting success),
         * while a confirmed disable completes normally even if disable_pending differs. */
        {{
            struct nv_rs_crtc_state dis_cs = {{ .base = {{ .enable = false, .active = false }} }};
            struct completion dis_comp = {{ 0 }};
            struct dma_fence dis_fence = {{ .refs = 1 }};
            struct drm_pending_vblank_event dis_ev = {{
                .base = {{
                    .completion = &dis_comp,
                    .completion_release = mock_comp_release,
                    .fence = &dis_fence,
                }},
            }};
            mock_new_crtc_state = &dis_cs.base;
            commit_calls = 0;
            commit_rc = -EBUSY;
            event_send_calls = 0;
            event_cancel_calls = 0;
            nv_rs_crtc_atomic_disable(&dev3.crtcs[0].base, &atomic_state);
            if (commit_calls != 3 || dis_cs.disable_rc != -EBUSY)
                return 33;
            dis_cs.base.event = &dis_ev;
            nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
            if (dis_cs.base.event != NULL || event_send_calls != 0 || event_cancel_calls != 1 ||
                dis_fence.err != -EBUSY || dis_fence.signaled != 1 || dis_fence.refs != 0 ||
                dis_comp.done != 1 || dis_comp.released != 1)
                return 34;

            /* Confirmed disable (disable_rc == 0) delivers event normally. */
            struct nv_rs_crtc_state ok_dis_cs = {{ .base = {{ .enable = false, .active = false }} }};
            struct drm_pending_vblank_event ok_dis_ev = {{ 0 }};
            mock_new_crtc_state = &ok_dis_cs.base;
            commit_rc = 0;
            event_send_calls = 0;
            event_cancel_calls = 0;
            nv_rs_crtc_atomic_disable(&dev3.crtcs[0].base, &atomic_state);
            ok_dis_cs.base.event = &ok_dis_ev;
            nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
            if (ok_dis_cs.disable_rc != 0 || ok_dis_cs.base.event != NULL ||
                event_send_calls != 1 || event_cancel_calls != 0)
                return 35;
        }}

        /* 8. Event-only accepted active flip (file_priv != NULL, fence == NULL):
         * - on commit_head failure, retain commit/FB/event AND settle internal flip_done
         *   completion immediately so a replacement nonblocking flip never gets -EBUSY;
         * - when commit_head succeeds while Window latch is still pending, keep the event
         *   pending and poll latch state without resubmitting commit_head, delivering
         *   DRM_EVENT_FLIP_COMPLETE only after latch is confirmed;
         * - event-only disable retention also settles internal flip_done immediately;
         * - if client closes fd (file_priv == NULL), cancel & drop ref! */
        {{
            int fake_file = 1;
            struct nv_rs_crtc_state ev_cs = {{
                .base = {{
                    .enable = true,
                    .active = true,
                    .adjusted_mode = {{ .clock = 148500, .hdisplay = 1920, .vdisplay = 1080 }},
                }},
            }};
            struct completion ev_comp = {{ 0 }};
            struct drm_pending_vblank_event ev_only = {{
                .base = {{
                    .completion = &ev_comp,
                    .completion_release = mock_comp_release,
                    .file_priv = &fake_file,
                }},
            }};
            struct nv_rs_drm_fb fb_e = {{
                .base = {{ .refs = 1, .width = 64, .height = 64, .pitches = {{ 256 }}, .format = &fmt }},
                .prime_kms_mem = &mem_b,
            }};
            dev3.crtcs[0].base.primary = &primary_plane;
            ps.fb = &fb_e.base;
            mock_new_crtc_state = &ev_cs.base;
            commit_rc = -EBUSY;
            poll_latch_rc = -EAGAIN;
            wait_latch_rc = 0;
            vblank_refcount = 0;
            vblank_get_rc = 0;
            commit_calls = 0;
            poll_latch_calls = 0;
            wait_latch_calls = 0;
            event_arm_calls = 0;
            event_send_calls = 0;
            event_cancel_calls = 0;
            retry_schedule_calls = 0;
            ev_cs.base.event = &ev_only;
            if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                return 36;
            nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
            if (ev_cs.base.event != NULL || event_send_calls != 0 || event_cancel_calls != 0 ||
                !dev3.crtcs[0].pending_flip_valid || dev3.crtcs[0].pending_flip_awaiting_latch ||
                dev3.crtcs[0].pending_event != &ev_only || ev_only.base.completion != NULL ||
                ev_comp.done != 1 || ev_comp.released != 1 || vblank_refcount != 0 ||
                fb_e.base.refs != 2 || retry_schedule_calls != 1)
                return 37;

            /* While hardware still returns -EBUSY and client is open, retry keeps rescheduling
             * even after active_retry_attempts reaches NV_RS_DRM_MAX_ACTIVE_RETRIES. */
            dev3.active_retry_attempts = NV_RS_DRM_MAX_ACTIVE_RETRIES;
            active_retry_schedule_calls = 0;
            nv_rs_drm_retry_active_retained(&dev3);
            if (!dev3.crtcs[0].pending_flip_valid || event_send_calls != 0 ||
                event_cancel_calls != 0 || active_retry_schedule_calls != 1)
                return 38;

            /* Hardware accepts commit_head, but Window latch is still pending (-EAGAIN):
             * MUST use single-sample poll_head_latched (never sleeping wait_head_latched!),
             * take 1 vblank ref so counter stays live, pin fb_e, and hold event until latch! */
            commit_rc = 0;
            commit_calls = 0;
            poll_latch_calls = 0;
            wait_latch_calls = 0;
            active_retry_schedule_calls = 0;
            nv_rs_drm_retry_active_retained(&dev3);
            if (commit_calls != 1 || poll_latch_calls != 1 || wait_latch_calls != 0 ||
                dev3.crtcs[0].pending_flip_valid || !dev3.crtcs[0].pending_flip_awaiting_latch ||
                !dev3.crtcs[0].pending_flip_vblank_ref || vblank_refcount != 1 ||
                dev3.crtcs[0].pending_event != &ev_only ||
                event_send_calls != 0 || event_cancel_calls != 0 ||
                dev3.crtcs[0].pinned_primary_fb != &fb_e.base || fb_e.base.refs != 2 ||
                active_retry_schedule_calls != 1)
                return 39;

            /* While latch is still pending, retry polls poll_head_latched WITHOUT resubmitting! */
            commit_calls = 0;
            poll_latch_calls = 0;
            wait_latch_calls = 0;
            active_retry_schedule_calls = 0;
            nv_rs_drm_retry_active_retained(&dev3);
            if (commit_calls != 0 || poll_latch_calls != 1 || wait_latch_calls != 0 ||
                !dev3.crtcs[0].pending_flip_awaiting_latch || vblank_refcount != 1 ||
                event_send_calls != 0 || active_retry_schedule_calls != 1)
                return 44;

            /* Once latch completes (poll_latch_rc == 0), arm vblank event once using the
             * held vblank ref (no extra get, refcount returns to 0 after delivery)! */
            poll_latch_rc = 0;
            commit_calls = 0;
            poll_latch_calls = 0;
            nv_rs_drm_retry_active_retained(&dev3);
            if (commit_calls != 0 || poll_latch_calls != 1 || dev3.crtcs[0].pending_flip_valid ||
                dev3.crtcs[0].pending_flip_awaiting_latch || dev3.crtcs[0].pending_flip_vblank_ref ||
                dev3.crtcs[0].pending_event != NULL || event_arm_calls != 1 ||
                event_send_calls != 1 || event_cancel_calls != 0 || vblank_refcount != 0 ||
                dev3.crtcs[0].pinned_primary_fb != &fb_e.base || fb_e.base.refs != 2)
                return 45;

            /* Concurrent drm_crtc_vblank_off() (drm_crtc_vblank_get -> -EINVAL) while
             * delivering latch-confirmed event MUST send immediately (not arm) and still
             * drop the previously retained vblank reference (vblank_refcount -> 0)! */
            {{
                struct drm_pending_vblank_event off_ev = {{
                    .base = {{ .file_priv = &fake_file }},
                }};
                commit_rc = -EBUSY;
                poll_latch_rc = -EAGAIN;
                vblank_get_rc = 0;
                event_arm_calls = 0;
                event_send_calls = 0;
                ev_cs.base.event = &off_ev;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                    return 59;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                commit_rc = 0;
                nv_rs_drm_retry_active_retained(&dev3);
                if (!dev3.crtcs[0].pending_flip_awaiting_latch || vblank_refcount != 1)
                    return 60;
                /* Now simulate concurrent drm_crtc_vblank_off() right as latch confirms! */
                poll_latch_rc = 0;
                vblank_get_rc = -EINVAL;
                nv_rs_drm_retry_active_retained(&dev3);
                vblank_get_rc = 0;
                if (dev3.crtcs[0].pending_event != NULL || dev3.crtcs[0].pending_flip_vblank_ref ||
                    event_arm_calls != 0 || event_send_calls != 1 || vblank_refcount != 0)
                    return 61;
            }}

            /* Client close while awaiting latch MUST release held vblank ref (vblank_refcount -> 0)! */
            {{
                struct drm_pending_vblank_event close_ev = {{
                    .base = {{ .file_priv = &fake_file }},
                }};
                commit_rc = -EBUSY;
                poll_latch_rc = -EAGAIN;
                event_arm_calls = 0;
                event_send_calls = 0;
                event_cancel_calls = 0;
                ev_cs.base.event = &close_ev;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                    return 49;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                commit_rc = 0;
                nv_rs_drm_retry_active_retained(&dev3);
                if (!dev3.crtcs[0].pending_flip_awaiting_latch || vblank_refcount != 1)
                    return 50;
                close_ev.base.file_priv = NULL;
                nv_rs_drm_retry_active_retained(&dev3);
                if (dev3.crtcs[0].pending_event != NULL || dev3.crtcs[0].pending_flip_vblank_ref ||
                    event_cancel_calls != 1 || vblank_refcount != 0)
                    return 51;
            }}

            /* Superseding active flip while awaiting latch MUST release held vblank ref! */
            {{
                struct drm_pending_vblank_event sup_ev = {{
                    .base = {{ .file_priv = &fake_file }},
                }};
                commit_rc = -EBUSY;
                poll_latch_rc = -EAGAIN;
                event_cancel_calls = 0;
                ev_cs.base.event = &sup_ev;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                    return 52;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                commit_rc = 0;
                nv_rs_drm_retry_active_retained(&dev3);
                if (!dev3.crtcs[0].pending_flip_awaiting_latch || vblank_refcount != 1)
                    return 53;
                ev_cs.base.event = NULL;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                    return 54;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                if (dev3.crtcs[0].pending_event != NULL || dev3.crtcs[0].pending_flip_vblank_ref ||
                    event_cancel_calls != 1 || vblank_refcount != 0)
                    return 55;
            }}

            /* Teardown while awaiting latch MUST cancel event and release held vblank ref! */
            {{
                struct drm_pending_vblank_event td_ev = {{
                    .base = {{ .file_priv = &fake_file }},
                }};
                commit_rc = -EBUSY;
                poll_latch_rc = -EAGAIN;
                event_cancel_calls = 0;
                ev_cs.base.event = &td_ev;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                    return 56;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                commit_rc = 0;
                nv_rs_drm_retry_active_retained(&dev3);
                if (!dev3.crtcs[0].pending_flip_awaiting_latch || vblank_refcount != 1)
                    return 57;
                nv_rs_drm_teardown_retained(&dev3);
                if (dev3.crtcs[0].pending_event != NULL || dev3.crtcs[0].pending_flip_vblank_ref ||
                    event_cancel_calls != 1 || vblank_refcount != 0 || fb_e.base.refs != 1)
                    return 58;
                /* Re-pin fb_e so the following disable retention test exercises ref drop. */
                nv_rs_crtc_retire_on_flush(&dev3.crtcs[0], &fb_e.base, NULL, NULL, NULL);
                /* Verify retry worker retires retiring_fbs using non-sleeping poll_head_latched
                 * (wait_latch_calls == 0), retaining FB while pending and retiring once latched! */
                {{
                    struct drm_framebuffer fb_old_r = {{ .refs = 1 }};
                    struct nv_rs_retiring_fb *rnode = kzalloc(sizeof(*rnode), GFP_KERNEL);
                    if (!rnode)
                        return 62;
                    INIT_LIST_HEAD(&rnode->link);
                    rnode->fb = &fb_old_r;
                    rnode->seq = ++dev3.crtcs[0].retire_seq;
                    list_add_tail(&rnode->link, &dev3.crtcs[0].retiring_fbs);
                    poll_latch_rc = -EAGAIN;
                    poll_latch_calls = 0;
                    wait_latch_calls = 0;
                    nv_rs_drm_retry_active_retained(&dev3);
                    if (poll_latch_calls != 1 || wait_latch_calls != 0 || fb_old_r.refs != 1)
                        return 63;
                    poll_latch_rc = 0;
                    poll_latch_calls = 0;
                    wait_latch_calls = 0;
                    nv_rs_drm_retry_active_retained(&dev3);
                    if (poll_latch_calls != 1 || wait_latch_calls != 0 || fb_old_r.refs != 0)
                        return 64;
                }}
                /* Async flip succeeding (commit_rc == 0) while HW latch is still pending
                 * MUST park pending_event (pending_flip_awaiting_latch=true,
                 * pending_flip_valid=false) with a held vblank ref and deliver it once
                 * poll_head_latched succeeds — without resubmitting commit_head!
                 * Also verify an OUT_FENCE-only event (file_priv == NULL, fence != NULL)
                 * is delivered rather than canceled. */
                {{
                    struct completion async_comp = {{ 0 }};
                    struct dma_fence async_fence = {{ .refs = 1 }};
                    struct drm_pending_vblank_event async_ev = {{
                        .base = {{
                            .completion = &async_comp,
                            .completion_release = mock_comp_release,
                            .fence = &async_fence,
                            .file_priv = NULL,
                        }},
                    }};
                    commit_rc = 0;
                    commit_calls = 0;
                    poll_latch_rc = -EAGAIN;
                    poll_latch_calls = 0;
                    event_send_calls = 0;
                    delivered_event_count = 0;
                    event_cancel_calls = 0;
                    ev_cs.base.async_flip = true;
                    ev_cs.base.event = &async_ev;
                    if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                        return 65;
                    nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                    if (commit_calls != 1 || ev_cs.base.event != NULL ||
                        !dev3.crtcs[0].pending_flip_awaiting_latch ||
                        dev3.crtcs[0].pending_flip_valid ||
                        !dev3.crtcs[0].pending_flip_vblank_ref ||
                        vblank_refcount != 1 ||
                        async_ev.base.completion != NULL ||
                        async_comp.done != 1 || async_comp.released != 1 ||
                        async_ev.base.fence != &async_fence ||
                        async_fence.signaled != 0 || async_fence.refs != 1 ||
                        event_send_calls != 0 || event_cancel_calls != 0)
                        return 66;
                    /* While still pending, retry polls latch without re-calling commit_head. */
                    nv_rs_drm_retry_active_retained(&dev3);
                    if (commit_calls != 1 || !dev3.crtcs[0].pending_flip_awaiting_latch ||
                        async_ev.base.fence != &async_fence ||
                        async_fence.signaled != 0 || async_fence.refs != 1 ||
                        event_send_calls != 0 || event_cancel_calls != 0)
                        return 67;
                    /* Once latched, retry delivers the OUT_FENCE-only event with its fence
                     * still attached, signaling & releasing async_fence cleanly, and drops vblank ref. */
                    poll_latch_rc = 0;
                    nv_rs_drm_retry_active_retained(&dev3);
                    if (commit_calls != 1 || dev3.crtcs[0].pending_flip_awaiting_latch ||
                        dev3.crtcs[0].pending_event != NULL ||
                        dev3.crtcs[0].pending_flip_vblank_ref ||
                        vblank_refcount != 0 ||
                        event_send_calls != 1 || delivered_event_count != 1 ||
                        delivered_events[0] != &async_ev ||
                        delivered_event_fences[0] != &async_fence ||
                        async_ev.base.fence != NULL ||
                        async_fence.signaled != 1 || async_fence.err != 0 || async_fence.refs != 0 ||
                        event_cancel_calls != 0)
                        return 68;
                    /* PR #1241 PRRT_kwDOV-kH5s7EqSa3: if parked flip B latches BEFORE the
                     * next nonblocking flip C arrives, superseding B must deliver B's OUT_FENCE
                     * normally (event_send_calls++) instead of cancelling it with -EAGAIN. */
                    {{
                        struct nv_rs_kms_memory mem_b2 = {{ .is_vidmem = 1, .rm_ctxdma_handle = 0xb001U }};
                        struct nv_rs_kms_memory mem_c2 = {{ .is_vidmem = 1, .rm_ctxdma_handle = 0xc001U }};
                        struct nv_rs_drm_fb fb_b = {{ .base = *ps.fb, .prime_kms_mem = &mem_b2 }};
                        struct nv_rs_drm_fb fb_c = {{ .base = *ps.fb, .prime_kms_mem = &mem_c2 }};
                        fb_b.base.refs = 1;
                        fb_c.base.refs = 1;
                        struct drm_framebuffer *saved_ps_fb = ps.fb;
                        struct completion async_comp_b = {{ 0 }}, async_comp_c = {{ 0 }};
                        struct dma_fence async_fence_b = {{ .refs = 1 }}, async_fence_c = {{ .refs = 1 }};
                        struct drm_pending_vblank_event async_ev_b = {{
                            .base = {{
                                .completion = &async_comp_b,
                                .completion_release = mock_comp_release,
                                .file_priv = NULL,
                                .fence = &async_fence_b,
                            }},
                        }};
                        struct drm_pending_vblank_event async_ev_c = {{
                            .base = {{
                                .completion = &async_comp_c,
                                .completion_release = mock_comp_release,
                                .file_priv = NULL,
                                .fence = &async_fence_c,
                            }},
                        }};
                        int commits_after_b;
                        poll_latch_latched_mem = NULL;
                        poll_latch_rc = -EAGAIN;
                        event_send_calls = 0;
                        delivered_event_count = 0;
                        event_cancel_calls = 0;
                        ps.fb = &fb_b.base;
                        ev_cs.base.event = &async_ev_b;
                        if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                            return 69;
                        nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                        if (!dev3.crtcs[0].pending_flip_awaiting_latch ||
                            dev3.crtcs[0].pending_event != &async_ev_b ||
                            async_comp_b.done != 1 || async_comp_b.released != 1)
                            return 70;
                        commits_after_b = commit_calls;
                        /* B latches before retry worker runs, then flip C (distinct backing) arrives.
                         * Make the latch mock return 0 only while B is still the latest submission so
                         * polling after C's commit_head would return -EAGAIN and fail the test! */
                        poll_latch_log_n = 0;
                        poll_latch_latched_mem = &mem_b2;
                        ps.fb = &fb_c.base;
                        ev_cs.base.event = &async_ev_c;
                        if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                            return 71;
                        nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                        poll_latch_latched_mem = NULL;
                        poll_latch_rc = 0;
                        /* C itself stays awaiting latch (since mock only matched mem_b); now C latches. */
                        if (poll_latch_log_n < 1 || poll_latch_commit_seq[0] != commits_after_b ||
                            commit_calls != commits_after_b + 1 ||
                            event_send_calls != 1 || delivered_event_count != 1 ||
                            delivered_events[0] != &async_ev_b ||
                            event_cancel_calls != 0 ||
                            dev3.crtcs[0].pending_event != &async_ev_c)
                            return 72;
                        nv_rs_drm_retry_active_retained(&dev3);
                        if (event_send_calls != 2 || delivered_event_count != 2 ||
                            delivered_events[0] != &async_ev_b ||
                            delivered_events[1] != &async_ev_c ||
                            event_cancel_calls != 0 ||
                            dev3.crtcs[0].pending_event != NULL ||
                            vblank_refcount != 0)
                            return 72;
                        /* Restore saved_ps_fb cleanly and release C's pinned ref. */
                        {{
                            struct drm_framebuffer *dp = NULL, *dc = NULL;
                            nv_rs_crtc_swap_pinned_fbs(&dev3.crtcs[0], saved_ps_fb, NULL, &dp, &dc);
                            if (dp) drm_framebuffer_put(dp);
                            if (dc) drm_framebuffer_put(dc);
                        }}
                        ps.fb = saved_ps_fb;
                    }}
                    /* Lock contention (-ENOLCK) on poll_head_latched during supersession MUST
                     * fall back to blocking wait_head_latched() rather than falsely cancelling
                     * an already-latched flip B! */
                    {{
                        struct completion cont_comp_b = {{ 0 }}, cont_comp_c = {{ 0 }};
                        struct dma_fence cont_fence_b = {{ .refs = 1 }}, cont_fence_c = {{ .refs = 1 }};
                        struct drm_pending_vblank_event cont_ev_b = {{
                            .base = {{
                                .completion = &cont_comp_b,
                                .completion_release = mock_comp_release,
                                .file_priv = NULL,
                                .fence = &cont_fence_b,
                            }},
                        }};
                        struct drm_pending_vblank_event cont_ev_c = {{
                            .base = {{
                                .completion = &cont_comp_c,
                                .completion_release = mock_comp_release,
                                .file_priv = NULL,
                                .fence = &cont_fence_c,
                            }},
                        }};
                        poll_latch_rc = -EAGAIN;
                        event_send_calls = 0;
                        delivered_event_count = 0;
                        event_cancel_calls = 0;
                        ev_cs.base.event = &cont_ev_b;
                        if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                            return 73;
                        nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                        /* Simulate nv_rs_kms_lock contention (-ENOLCK) while B has already latched
                         * (wait_head_latched == 0): superseding flush C MUST run the blocking
                         * fallback wait on B BEFORE submitting C, then leave C pending. */
                        int cont_commits_after_b = commit_calls;
                        poll_latch_rc = -ENOLCK;
                        wait_latch_rc = 0;
                        wait_latch_calls = 0;
                        wait_latch_commit_seq = -1;
                        ev_cs.base.event = &cont_ev_c;
                        if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                            return 74;
                        nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                        if (wait_latch_calls != 1 ||
                            wait_latch_commit_seq != cont_commits_after_b ||
                            commit_calls != cont_commits_after_b + 1 ||
                            event_send_calls != 1 || delivered_event_count != 1 ||
                            delivered_events[0] != &cont_ev_b ||
                            delivered_event_fences[0] != &cont_fence_b ||
                            cont_fence_b.signaled != 1 || cont_fence_b.err != 0 || cont_fence_b.refs != 0 ||
                            event_cancel_calls != 0 ||
                            dev3.crtcs[0].pending_event != &cont_ev_c ||
                            cont_comp_c.done != 1 || cont_comp_c.released != 1)
                            return 75;
                        /* Exhaust bounded retries for clientless fence-only cont_ev_c while
                         * latch never confirms: must terminate with fence error, stop
                         * rescheduling, drop vblank ref, and keep scanout FB pinned! */
                        poll_latch_rc = -EAGAIN;
                        dev3.active_retry_attempts = NV_RS_DRM_MAX_ACTIVE_RETRIES;
                        active_retry_schedule_calls = 0;
                        nv_rs_drm_retry_active_retained(&dev3);
                        if (dev3.crtcs[0].pending_event != NULL ||
                            event_cancel_calls != 1 ||
                            cont_fence_c.signaled != 1 ||
                            cont_fence_c.err != -ETIMEDOUT ||
                            vblank_refcount != 0 ||
                            active_retry_schedule_calls != 0 ||
                            dev3.crtcs[0].pinned_primary_fb != &fb_e.base)
                            return 76;

                        /* PRRT_kwDOV-kH5s7GW-qW: with retry budget exhausted, if an
                         * accepted async flip latches DURING the retained-PRIME drain
                         * (poll_head_latched was -EAGAIN before drain, 0 after drain),
                         * rechecking under teardown_retained_lock at the timeout decision
                         * must complete the parked OUT_FENCE normally (err == 0) instead
                         * of signaling -ETIMEDOUT. */
                        {{
                            struct dma_fence latch_fence_d = {{ .refs = 1, .signaled = 0, .err = 0 }};
                            struct completion latch_comp_d = {{ 0 }};
                            struct drm_pending_vblank_event latch_ev_d = {{
                                .base = {{
                                    .completion = &latch_comp_d,
                                    .completion_release = mock_comp_release,
                                    .fence = &latch_fence_d,
                                    .file_priv = NULL,
                                }},
                            }};
                            struct dma_fence latch_fence_e = {{ .refs = 1, .signaled = 0, .err = 0 }};
                            struct completion latch_comp_e = {{ 0 }};
                            struct drm_pending_vblank_event latch_ev_e = {{
                                .base = {{
                                    .completion = &latch_comp_e,
                                    .completion_release = mock_comp_release,
                                    .fence = &latch_fence_e,
                                    .file_priv = NULL,
                                }},
                            }};

                            poll_latch_rc = -EAGAIN;
                            event_send_calls = 0;
                            event_arm_calls = 0;
                            event_cancel_calls = 0;
                            delivered_event_count = 0;
                            ev_cs.base.event = &latch_ev_d;
                            if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                                return 77;
                            nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                            if (dev3.crtcs[0].pending_event != &latch_ev_d ||
                                !dev3.crtcs[0].pending_flip_awaiting_latch ||
                                vblank_refcount != 1)
                                return 78;
                            dev3.active_retry_attempts = NV_RS_DRM_MAX_ACTIVE_RETRIES;
                            active_retry_schedule_calls = 0;
                            drain_primes_set_poll = true;
                            drain_primes_flip_poll_rc = 0;
                            nv_rs_drm_retry_active_retained(&dev3);
                            if (dev3.crtcs[0].pending_event != NULL ||
                                event_cancel_calls != 0 ||
                                event_send_calls != 1 ||
                                delivered_event_count != 1 ||
                                delivered_events[0] != &latch_ev_d ||
                                delivered_event_fences[0] != &latch_fence_d ||
                                latch_fence_d.signaled != 1 ||
                                latch_fence_d.err != 0 ||
                                latch_fence_d.refs != 0 ||
                                vblank_refcount != 0 ||
                                active_retry_schedule_calls != 0)
                                return 79;

                            /* Also verify -ENOLCK contention at timeout recheck falls back to
                             * wait_head_latched() and completes normally when latched (0). */
                            poll_latch_rc = -EAGAIN;
                            wait_latch_rc = 0;
                            wait_latch_calls = 0;
                            event_send_calls = 0;
                            event_cancel_calls = 0;
                            delivered_event_count = 0;
                            ev_cs.base.event = &latch_ev_e;
                            if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                                return 80;
                            nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                            dev3.active_retry_attempts = NV_RS_DRM_MAX_ACTIVE_RETRIES;
                            active_retry_schedule_calls = 0;
                            drain_primes_set_poll = true;
                            drain_primes_flip_poll_rc = -ENOLCK;
                            nv_rs_drm_retry_active_retained(&dev3);
                            if (dev3.crtcs[0].pending_event != NULL ||
                                wait_latch_calls != 1 ||
                                event_cancel_calls != 0 ||
                                event_send_calls != 1 ||
                                latch_fence_e.signaled != 1 ||
                                latch_fence_e.err != 0 ||
                                latch_fence_e.refs != 0 ||
                                vblank_refcount != 0 ||
                                active_retry_schedule_calls != 0)
                                return 81;
                        }}
                    }}
                    ev_cs.base.async_flip = false;
                }}
                poll_latch_rc = 0;
            }}

            /* Event-only disable retention settles internal flip_done immediately and
             * delivers the userspace event once HW disable succeeds. */
            {{
                struct nv_rs_crtc_state dis_ev_cs = {{ .base = {{ .enable = false, .active = false }} }};
                struct completion dis_ev_comp = {{ 0 }};
                struct drm_pending_vblank_event dis_ev_only = {{
                    .base = {{
                        .completion = &dis_ev_comp,
                        .completion_release = mock_comp_release,
                        .file_priv = &fake_file,
                    }},
                }};
                mock_new_crtc_state = &dis_ev_cs.base;
                commit_rc = -EBUSY;
                event_send_calls = 0;
                event_cancel_calls = 0;
                nv_rs_crtc_atomic_disable(&dev3.crtcs[0].base, &atomic_state);
                dis_ev_cs.base.event = &dis_ev_only;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                if (dis_ev_cs.base.event != NULL || !dev3.crtcs[0].pending_event_is_disable ||
                    dev3.crtcs[0].pending_event != &dis_ev_only ||
                    dis_ev_only.base.completion != NULL ||
                    dis_ev_comp.done != 1 || dis_ev_comp.released != 1 ||
                    event_send_calls != 0 || event_cancel_calls != 0)
                    return 46;
                commit_rc = 0;
                nv_rs_drm_retry_active_retained(&dev3);
                if (dev3.crtcs[0].pending_event != NULL || dev3.crtcs[0].pending_event_is_disable ||
                    event_send_calls != 1 || event_cancel_calls != 0 || fb_e.base.refs != 1)
                    return 47;
                mock_new_crtc_state = &ev_cs.base;
            }}

            /* Orphaned event-only flip whose client closes fd (file_priv -> NULL) is canceled
             * immediately on retry and releases its retained FB ref! */
            struct completion orph_comp = {{ 0 }};
            struct drm_pending_vblank_event orph_ev = {{
                .base = {{
                    .completion = &orph_comp,
                    .completion_release = mock_comp_release,
                    .file_priv = &fake_file,
                }},
            }};
            struct nv_rs_drm_fb fb_f = {{
                .base = {{ .refs = 1, .width = 64, .height = 64, .pitches = {{ 256 }}, .format = &fmt }},
                .prime_kms_mem = &mem_c,
            }};
            ps.fb = &fb_f.base;
            commit_rc = -EBUSY;
            event_send_calls = 0;
            event_cancel_calls = 0;
            ev_cs.base.event = &orph_ev;
            if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                return 40;
            nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
            if (!dev3.crtcs[0].pending_flip_valid || fb_f.base.refs != 2 ||
                orph_comp.done != 1 || orph_comp.released != 1)
                return 41;
            orph_ev.base.file_priv = NULL; /* client closed DRM fd */
            nv_rs_drm_retry_active_retained(&dev3);
            if (dev3.crtcs[0].pending_flip_valid || dev3.crtcs[0].pending_event != NULL ||
                event_send_calls != 0 || event_cancel_calls != 1 ||
                orph_comp.done != 1 || orph_comp.released != 1 || fb_f.base.refs != 1)
                return 42;
            /* 8g. PRRT_kwDOV-kH5s7EyHS0: failed primary blank sets ilut_dirty on FP16-pipe
             * heads so subsequent async_flip is rejected at atomic_check (-EINVAL); and if
             * an already-accepted async flip races with dirty ILUT (-EINVAL from commit_head),
             * atomic_flush recovers via synchronous NON_TEARING (tearing=0) so the client
             * event completes and ilut_dirty clears instead of looping forever on -EINVAL. */
            {{
                struct drm_pending_vblank_event async_ev = {{
                    .base = {{ .file_priv = &fake_file }},
                }};
                dev3.caps.display_present = 1;
                dev3.caps.core_channel_class = 0xc77dU;
                dev3.crtcs[0].disable_pending = false;
                dev3.crtcs[0].ilut_dirty = false;
                /* Step 1: primary-only blank times out (-EBUSY) -> sets ilut_dirty! */
                ps.fb = NULL;
                ev_cs.base.async_flip = false;
                ev_cs.base.event = NULL;
                commit_rc = -EBUSY;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                if (!dev3.crtcs[0].ilut_dirty)
                    return 49;
                /* Step 2: same-format async_flip is rejected upfront at atomic_check! */
                ps.fb = &fb_f.base;
                ev_cs.base.async_flip = true;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != -EINVAL)
                    return 50;
                /* Step 3: simulate race where async_flip passed atomic_check while ilut_dirty
                 * was false, then commit_head rejects tearing with -EINVAL: atomic_flush must
                 * recover via NON_TEARING (tearing=0), deliver the client event, and clear
                 * ilut_dirty without retaining an infinite -EINVAL retry. */
                dev3.crtcs[0].ilut_dirty = false;
                if (nv_rs_crtc_atomic_check(&dev3.crtcs[0].base, &atomic_state) != 0)
                    return 51;
                commit_rc = 0;
                commit_log_n = 0;
                mock_reject_tearing_einval = true;
                event_send_calls = 0;
                event_cancel_calls = 0;
                ev_cs.base.event = &async_ev;
                nv_rs_crtc_atomic_flush(&dev3.crtcs[0].base, &atomic_state);
                mock_reject_tearing_einval = false;
                ev_cs.base.async_flip = false;
                if (commit_log_n != 2 ||
                    commit_log_tearing[0] != 1 || commit_log_rc[0] != -EINVAL ||
                    commit_log_tearing[1] != 0 || commit_log_rc[1] != 0 ||
                    last_commit_tearing != 0 || dev3.crtcs[0].pending_flip_valid ||
                    dev3.crtcs[0].pending_event != NULL || dev3.crtcs[0].ilut_dirty ||
                    event_send_calls != 1 || event_cancel_calls != 0)
                    return 52;
            }}
            {{
                struct drm_framebuffer *displaced_p = NULL, *displaced_c = NULL;
                nv_rs_crtc_swap_pinned_fbs(&dev3.crtcs[0], NULL, NULL,
                                           &displaced_p, &displaced_c);
                if (displaced_p)
                    drm_framebuffer_put(displaced_p);
                if (displaced_c)
                    drm_framebuffer_put(displaced_c);
                if (fb_e.base.refs != 1)
                    return 48;
            }}
        }}

        /* 9. Successful nv_rs_release_prime_fb MUST re-arm retained retry worker after
         * releasing locks when earlier PRIME entries remain retained! */
        {{
            struct nv_rs_prime_retain retained_a = {{ 0 }};
            struct nv_rs_kms_memory prime_b_mem = {{ 0 }};
            struct nv_rs_drm_fb prime_fb_b = {{ .prime_kms_mem = &prime_b_mem }};
            struct drm_gem_object gem_b = {{ 0 }};
            struct drm_gem_object *obj0 = &gem_b;
            INIT_LIST_HEAD(&retained_a.link);
            list_add_tail(&retained_a.link, &dev3.retained_prime_list);
            tracked_prime_drain_lock = &dev3.retained_prime_drain_lock;
            tracked_prime_lock = &dev3.retained_prime_lock;
            retry_while_prime_locked = 0;
            retry_schedule_calls = 0;
            last_retry_made_progress = false;
            mock_free_mem_rc = 0;
            mock_free_mem_calls = 0;
            nv_rs_release_prime_fb(&dev3, &prime_fb_b, &obj0);
            if (mock_free_mem_calls != 1 || retry_schedule_calls != 1 ||
                !last_retry_made_progress || retry_while_prime_locked != 0 ||
                dev3.retained_prime_drain_lock != 0 || dev3.retained_prime_lock != 0)
                return 43;
            list_del_init(&retained_a.link);
        }}
    }}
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
        confirmed_fn = (
            extract_function(ms, "static inline bool kms_rm_free_status_confirmed(")
            + "\n"
            + extract_function(ms, "static bool kms_rm_free_confirmed(")
        )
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
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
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
    int bar1_lock;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    struct page **pages; void *kmap_addr; u32 refcount;
}};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u64 export_token;
    u32 fb_slot;
    u32 unconfirmed_ctxdma_handle;
    bool exported;
    bool deferred_free;
}};
struct ida {{ u64 bits[1024]; }};
static inline int ida_alloc_range(struct ida *ida, unsigned int min, unsigned int max, int gfp) {{
    unsigned int s;
    (void)gfp;
    for (s = min; s <= max && s < 65536U; s++) {{
        u64 mask = 1ULL << (s & 63U);
        if ((ida->bits[s >> 6] & mask) == 0ULL) {{
            ida->bits[s >> 6] |= mask;
            return (int)s;
        }}
    }}
    return -28;
}}
static inline void ida_free(struct ida *ida, unsigned int id) {{
    if (id < 65536U)
        ida->bits[id >> 6] &= ~(1ULL << (id & 63U));
}}
/* #1272 dynamic BAR1 / sysmem-pin hooks used by kms_free_memory_entry. */
static inline void put_page(struct page *p) {{ (void)p; }}
static inline void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) {{ (void)m; }}
static inline void nv_rs_modeset_bar1_unmap(u32 g, u64 c) {{ (void)g; (void)c; }}
static inline void nv_rs_rmapi_os_release_kms_pages(u64 t) {{ (void)t; }}
static inline void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) {{ (void)e; }}
static inline void kms_release_sysmem_dma(struct nv_rs_kms_mem_entry *e) {{ (void)e; }}
static inline void kms_release_sysmem_pages(struct nv_rs_kms_mem_entry *e) {{
    u32 i;
    if (e->mem.pages) {{
        for (i = 0; i < e->mem.page_count; i++)
            if (e->mem.pages[i]) put_page(e->mem.pages[i]);
        kvfree(e->mem.pages);
        e->mem.pages = NULL;
    }}
    if (e->mem.sysmem_pin_token) {{
        nv_rs_rmapi_os_release_kms_pages(e->mem.sysmem_pin_token);
        e->mem.sysmem_pin_token = 0;
    }}
}}
struct nv_rs_kms_head_state {{
    bool hw_active; bool hw_modeset_retry; bool hw_win_owned; bool hw_win_blanked;
    bool hw_disable_pending; bool hw_detach_pending; bool hw_ilut_armed; bool hw_ilut_dirty; bool hw_crc_disarm_pending;
    bool hw_win_latch_pending; bool hw_cur_latch_pending;
    bool crc_notifier_ready; u32 crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_device {{
    u32 gpu_id; u32 h_client;
    int commit_lock;
    bool rm_disp_ready; bool hw_channels_ready; bool core_ch_ready;
    bool notify_ready; bool hw_quiescing; bool pci_removed;
    bool hw_teardown_unconfirmed;
    void *disp_bar0;
    void *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf notify_pb;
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
    struct ida fb_slot_ida;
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
static int tmp_free_attempts = 0;
static u32 export_ctrl_st = 0;
static u32 free_tmp_st = 0;
static u32 free_root_st = 0;
static int dma_free_calls = 0;
static int iounmap_calls = 0;
static void iounmap(void *p) {{ (void)p; iounmap_calls++; }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{ (void)b; dma_free_calls++; }}
static void nv_rs_modeset_dma_release_client(u32 g, u32 c) {{ (void)g; (void)c; }}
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
static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {{
    (void)p;
    if (o == r)
        return free_root_st;
    tmp_free_attempts++;
    if (free_tmp_st == 0x57U) {{
        live_tmp_handles--;
        return 0x57U; /* NV_ERR_OBJECT_NOT_FOUND */
    }}
    if (free_tmp_st != 0)
        return free_tmp_st;
    live_tmp_handles--;
    return 0;
}}
static u32 kms_rm_free(u32 r, u32 p, u32 o) {{ return kms_rm_free_status(r, p, o); }}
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
        (dev.fb_slot_ida.bits[0] & (1ULL << 1)) == 0)
        return 2;
    /* Foreground retry while initial 50 ms deadline has NOT elapsed skips earlier entries (0 RM frees) */
    {{
        int tries_before = tmp_free_attempts;
        kms_retry_deferred_entries(&dev);
        if (tmp_free_attempts != tries_before ||
            live_tmp_handles != 1 || !defer_work_pending || defer_queue_calls != 1 ||
            dev.deferred_free_backoff_ms != 50U || last_defer_delay != 50UL ||
            (dev.fb_slot_ida.bits[0] & (1ULL << 1)) == 0)
            return 11;
    }}
    /* Dispatching the pending 50 ms worker item while still busy doubles backoff 50 -> 100 ms */
    defer_work_pending = false;
    kms_retry_deferred_entries_impl(&dev, true, true);
    if (live_tmp_handles != 1 || !defer_work_pending || defer_queue_calls != 2 ||
        dev.deferred_free_backoff_ms != 100U || last_defer_delay != 100UL)
        return 12;
    /* Subsequent foreground export before deadline tries ONLY its own handle (1 RM free, not backlog!) */
    {{
        int tries_before = tmp_free_attempts;
        export_ctrl_st = 0x33U;
        if (kms_export_dmabuf_sgt_fd(&dev, &sgt, 4096, 11, NULL, NULL, NULL) != -EINVAL) return 3;
        if (tmp_free_attempts != tries_before + 1 ||
            live_tmp_handles != 2 || !list_empty(&dev.mem_list) ||
            !defer_work_pending || dev.deferred_free_backoff_ms != 50U || last_defer_delay != 50UL ||
            (dev.fb_slot_ida.bits[0] & ((1ULL << 1) | (1ULL << 2))) != ((1ULL << 1) | (1ULL << 2)))
            return 4;
    }}
    /* Once jiffies reaches deadline and RM_FREE returns OBJECT_NOT_FOUND (0x57), retry clears deferred entries */
    jiffies = dev.deferred_free_deadline;
    free_tmp_st = 0x57U;
    export_ctrl_st = 0;
    if (kms_export_dmabuf_sgt_fd(&dev, &sgt, 4096, 12, NULL, NULL, NULL) != 0) return 5;
    if (live_tmp_handles != 0 || !list_empty(&dev.deferred_free_list) ||
        dev.deferred_free_backoff_ms != 50U ||
        (dev.fb_slot_ida.bits[0] & ((1ULL << 1) | (1ULL << 2) | (1ULL << 3))) != 0)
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
        confirmed_fn = (
            extract_function(ms, "static inline bool kms_rm_free_status_confirmed(")
            + "\n"
            + extract_function(ms, "static bool kms_rm_free_confirmed(")
        )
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
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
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
static u32 kms_rm_free_status(u32 c, u32 p, u32 o) {{
    (void)c; (void)p; (void)o;
    if (rm_free_status != 0U) return rm_free_status;
    live_handles--;
    return 0U;
}}
struct ida {{ u64 bits[1024]; }};
static inline void ida_free(struct ida *ida, unsigned int id) {{
    if (id < 65536U)
        ida->bits[id >> 6] &= ~(1ULL << (id & 63U));
}}

struct nv_rs_kms_memory {{
    u64 handle_id; u64 size; u32 page_count;
    u8 block_linear; u8 compressible; u8 is_vidmem; u8 no_scanout;
    u64 vram_offset; u64 vram_token; u64 bar1_phys;
    u64 bar1_cookie; u64 sysmem_pin_token;
    int bar1_lock;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    void **pages; void *kmap_addr; u32 refcount;
}};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct nv_rs_kms_memory mem;
    u32 fb_slot;
    u32 unconfirmed_ctxdma_handle;
    bool exported;
    bool deferred_free;
}};
/* #1272 dynamic BAR1 / sysmem-pin hooks used by kms_free_memory_entry. */
static inline void put_page(void *p) {{ (void)p; }}
static inline void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) {{ (void)m; }}
static inline void nv_rs_modeset_bar1_unmap(u32 g, u64 c) {{ (void)g; (void)c; }}
static inline void nv_rs_rmapi_os_release_kms_pages(u64 t) {{ (void)t; }}
static inline void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) {{ (void)e; }}
static inline void kms_release_sysmem_dma(struct nv_rs_kms_mem_entry *e) {{ (void)e; }}
static inline void kms_release_sysmem_pages(struct nv_rs_kms_mem_entry *e) {{
    u32 i;
    if (e->mem.pages) {{
        for (i = 0; i < e->mem.page_count; i++)
            if (e->mem.pages[i]) put_page(e->mem.pages[i]);
        kvfree(e->mem.pages);
        e->mem.pages = NULL;
    }}
    if (e->mem.sysmem_pin_token) {{
        nv_rs_rmapi_os_release_kms_pages(e->mem.sysmem_pin_token);
        e->mem.sysmem_pin_token = 0;
    }}
}}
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
    struct ida fb_slot_ida;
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
    dev.fb_slot_ida.bits[0] = (1ULL << 1) | (1ULL << 2);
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
        dev.deferred_free_list.next != &nat->link || (dev.fb_slot_ida.bits[0] & (1ULL << 1)) == 0)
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
    kms_retry_deferred_entries_impl(&dev, true, true);
    if (live_handles != 1 || !list_empty(&dev.deferred_free_list) ||
        (dev.fb_slot_ida.bits[0] & (1ULL << 1)) != 0 ||
        dev.mem_list.next != &pri->link)
        return 4;
    if (kms_free_memory(&dev, &pri->mem) != 0 || live_handles != 0 ||
        !list_empty(&dev.mem_list) || (dev.fb_slot_ida.bits[0] & (1ULL << 2)) != 0)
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
    /* 4b2. GET == PUT and ContextDma matches, but ARMED offset is still stale -> -EAGAIN */
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_CTX_DMA_ISO0, 0xaa0001U);
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_OFFSET_ISO0, 0x08U);
    if (kms_poll_head_latched_locked(&dev, 0) != -EAGAIN || !dev.heads[0].hw_win_latch_pending)
        return 13;
    /* 4c. Restore expected ARMED offset with GET == PUT -> Window latch clears, Core still pending */
    writel_fake(NVDISP_WIN_ARMED_BAR0_BASE + NVDISP_WIN_SET_OFFSET_ISO0, 0x10U);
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

    def test_pr1241_finding1_default_lut_retained_without_hw_channels_ready_compiled_c(self):
        """PR #1241 Finding 1: kms_close_device must retain default_lut in still_busy
        whenever any head has hw_active, hw_disable_pending, or hw_detach_pending set
        regardless of hw_channels_ready, and when a head detach fails."""
        ms = MODESET_C.read_text(encoding="utf-8")
        needs_q_fn = extract_function(ms, "static bool kms_head_needs_quiesce(")
        detach_fn = extract_function(ms, "static bool kms_hw_detach_head_core(")
        close_fn = extract_function(ms, "static void kms_close_device(")
        defines = "\n".join(
            line for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_CHANNEL_STRIDE")
            or line.startswith("#define NV_KMS_H_")
        )

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
#define __iomem
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define NV_RS_KMS_MAX_HEADS 4
#define pr_info(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn_ratelimited(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define READ_ONCE(x) (x)

{defines}

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD_INIT(name) {{ &(name), &(name) }}
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}}
static inline void list_splice_init(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->next;
        f->prev = h; h->next = f; la->next = at; at->prev = la; INIT_LIST_HEAD(l);
    }}
}}
static inline void list_splice_tail(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->prev;
        f->prev = at; at->next = f; la->next = h; h->prev = la;
    }}
}}
static inline void list_splice_tail_init(struct list_head *l, struct list_head *h) {{
    list_splice_tail(l, h); INIT_LIST_HEAD(l);
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

typedef struct {{ int v; }} atomic_t;
typedef struct {{ s64 v; }} atomic64_t;
static inline int atomic_read(const atomic_t *a) {{ return a->v; }}
static inline s64 atomic64_read(const atomic64_t *a) {{ return a->v; }}
static inline s64 atomic64_inc_return(atomic64_t *a) {{ return ++a->v; }}

static int nv_rs_kms_open_lock, nv_rs_kms_lock, nv_rs_kms_closing_lock, nv_rs_kms_close_wq;
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0; }} while (0)
static inline void spin_unlock_irqrestore(int *l, unsigned long f) {{ (void)l; (void)f; }}
static inline void wake_up_all(int *w) {{ (void)w; }}
static inline void cancel_delayed_work_sync(int *w) {{ (void)w; }}
static inline void usleep_range(unsigned long a, unsigned long b) {{ (void)a; (void)b; }}
static inline void udelay(unsigned long a) {{ (void)a; }}
static inline u32 readl(const volatile void *p) {{ (void)p; return 0; }}
static inline void writel(u32 v, volatile void *p) {{ (void)v; (void)p; }}
static inline void iounmap(void *p) {{ (void)p; }}
static inline void kfree(void *p) {{ free(p); }}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; void *os_handle; }};
struct nv_rs_kms_memory {{ u32 tag; }};
struct nv_rs_kms_mem_entry {{ struct list_head link; struct nv_rs_kms_memory mem; }};
struct nv_rs_kms_head_state {{
    atomic_t vblank_enabled;
    atomic64_t hw_vblank_seq;
    u32 vblank_seq, flip_seq;
    bool hw_active, hw_win_owned, hw_disable_pending, hw_detach_pending, hw_dsc_enabled;
    u32 hw_dpy_id, hw_sor;
    bool crc_notifier_ready; u32 crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_retained_session {{
    struct list_head link, retiring_link;
    u64 seq; u32 gpu_id, h_client;
    u32 unconfirmed_scanout_mask;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    void *exit_park;
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_device {{
    struct list_head link, closing_link;
    u64 retire_seq;
    u32 refcount, gpu_id, h_client;
    bool rm_open, rm_disp_ready, hw_channels_ready, core_ch_ready;
    bool hw_quiescing, hw_teardown_unconfirmed, pci_removed;
    int teardown_lock;
    bool deferred_free_closing;
    int deferred_free_work;
    struct nv_rs_kms_memory *default_lut;
    struct {{ u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class; }} caps;
    void *disp_bar0; void *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, notify_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_pending_power_off_mask, unquiesced_dpy_mask, unconfirmed_scanout_mask;
    struct nv_rs_kms_retained_session *session_retention;
    void *exit_park;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list, deferred_free_list;
    int retained_mem_lock;
    struct list_head retained_mem_list;
    int fb_slot_ida, scanout_bind_lock, commit_lock;
}};
static inline void kms_release_retained_mem_list(struct list_head *list) {{ (void)list; }}
static inline void ida_destroy(int *ida) {{ (void)ida; }}
static inline void mutex_destroy(int *m) {{ (void)m; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {{
    (void)d; (void)hs; (void)pre;
}}

static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_kms_retained_devices);
static LIST_HEAD(nv_rs_retained_session_list);
static atomic64_t nv_rs_retire_seq_gen = {{ 0 }};
static bool detach_pushbuf = false;
static bool readonly_probe = false;

static int lut_free_calls;
static bool mock_detach_idle_ok = false;

static void kms_stop_vblanks_and_irqs(struct nv_rs_kms_device *d) {{ (void)d; }}
static void nv_rs_irq_stats_dump(void) {{}}
static u32 nv_rs_modeset_gsp_detach_pushbuf(u32 g, u32 c, u32 cls, u32 inst) {{ (void)g;(void)c;(void)cls;(void)inst; return 0; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{
    return d->dsc_teardown_sink_mask | d->dsc_teardown_fec_mask | d->dsc_teardown_fec_ready_mask;
}}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{
    d->dsc_teardown_sink_mask |= a; d->dsc_teardown_fec_mask |= b; d->dsc_teardown_fec_ready_mask |= c;
}}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 bit) {{ (void)d; (void)bit; return true; }}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 bit, bool on) {{ (void)d;(void)bit;(void)on; return 0; }}
static void kms_dp_retain_pending_cleanups(struct nv_rs_kms_device *d, u32 m) {{ (void)d; (void)m; }}
static void kms_retire_retained_sessions(u32 g, bool f) {{ (void)g; (void)f; }}
static void kms_retire_retained_devices(u32 g, bool f) {{ (void)g; (void)f; }}
static void nv_rs_modeset_close_gpu(u32 g, void *sp) {{ (void)g; (void)sp; }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{ memset(b, 0, sizeof(*b)); }}
static void kms_dma_release(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c, bool f) {{ (void)g;(void)c;(void)f; memset(b, 0, sizeof(*b)); }}
static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {{ (void)r; (void)p; (void)o; return 0x65U; /* NV_ERR_TIMEOUT */ }}
static bool kms_rm_free_status_confirmed(u32 st) {{ return st == 0U || st == 0x57U || st == 0x23U; }}
static u32 nvdisp_cursor_ctrl_disabled(const struct nv_rs_kms_device *d) {{ (void)d; return 0; }}
static bool nvdisp_pb_make_room(void *ctrl, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 need) {{ (void)ctrl;(void)pb;(void)put;(void)need; return true; }}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{ (void)pb;(void)m;(void)d; *put += 8U; }}
static void nvdisp_pb_kickoff(void *ctrl, u32 put) {{ (void)ctrl; (void)put; }}
static bool nvdisp_pb_wait_idle(void *ctrl, u32 put) {{ (void)ctrl; (void)put; return mock_detach_idle_ok; }}
static int kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{
    (void)d;
    if (e->mem.tag == 0x107U)
        lut_free_calls++;
    free(e);
    return 0;
}}

{needs_q_fn}
static void ca_independent_core_update(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; }}
{detach_fn}
{close_fn}

static struct nv_rs_kms_device *alloc_dev_with_lut(void) {{
    struct nv_rs_kms_device *dev = (struct nv_rs_kms_device *)calloc(1, sizeof(*dev));
    struct nv_rs_kms_mem_entry *lut = (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(*lut));
    INIT_LIST_HEAD(&dev->link);
    INIT_LIST_HEAD(&dev->closing_link);
    INIT_LIST_HEAD(&dev->mem_list);
    INIT_LIST_HEAD(&dev->retained_mem_list);
    INIT_LIST_HEAD(&dev->deferred_free_list);
    INIT_LIST_HEAD(&lut->link);
    lut->mem.tag = 0x107U;
    list_add_tail(&lut->link, &dev->mem_list);
    dev->default_lut = &lut->mem;
    dev->refcount = 1;
    dev->gpu_id = 0x42U;
    dev->h_client = 0xc1e00001U;
    return dev;
}}

static void cleanup_retained(void) {{
    struct nv_rs_kms_device *d, *dt;
    list_for_each_entry_safe(d, dt, &nv_rs_kms_retained_devices, link) {{
        struct nv_rs_kms_mem_entry *e, *et;
        list_del_init(&d->link);
        list_for_each_entry_safe(e, et, &d->mem_list, link) {{
            list_del_init(&e->link);
            free(e);
        }}
        free(d);
    }}
}}

int run_tests(void) {{
    struct nv_rs_kms_device *dev;
    int pb_dummy = 0, bar0_dummy = 0;

    /* 1a. hw_channels_ready == false (emergency quiesce cleared it) + non-DSC hw_active == true:
     * default_lut MUST NOT be freed; dev + LUT stay on nv_rs_kms_retained_devices. */
    lut_free_calls = 0;
    dev = alloc_dev_with_lut();
    dev->hw_channels_ready = false;
    dev->heads[0].hw_active = true;
    kms_close_device(dev);
    if (lut_free_calls != 0 || list_empty(&nv_rs_kms_retained_devices) || list_empty(&dev->mem_list))
        return 1;
    cleanup_retained();

    /* 1b. hw_channels_ready == false + hw_disable_pending == true -> LUT retained. */
    lut_free_calls = 0;
    dev = alloc_dev_with_lut();
    dev->hw_channels_ready = false;
    dev->heads[1].hw_disable_pending = true;
    kms_close_device(dev);
    if (lut_free_calls != 0 || list_empty(&nv_rs_kms_retained_devices) || list_empty(&dev->mem_list))
        return 2;
    cleanup_retained();

    /* 1c. DSC head with hw_dpy_id == 0 whose detach fails (Core timeout) -> hw_detach_pending set,
     * LUT MUST NOT be freed even though unquiesced_mask == 0. */
    lut_free_calls = 0;
    mock_detach_idle_ok = false;
    dev = alloc_dev_with_lut();
    dev->hw_channels_ready = true;
    dev->disp_bar0 = &bar0_dummy;
    dev->core_pb.cpu_va = &pb_dummy;
    dev->heads[0].hw_dsc_enabled = true;
    dev->heads[0].hw_dpy_id = 0U;
    kms_close_device(dev);
    if (lut_free_calls != 0 || !dev->heads[0].hw_detach_pending ||
        list_empty(&nv_rs_kms_retained_devices) || list_empty(&dev->mem_list))
        return 3;
    cleanup_retained();

    /* 1d. All heads confirmed stopped (hw_active/disable_pending/detach_pending all false,
     * unquiesced_mask == 0) -> default_lut IS released cleanly. */
    lut_free_calls = 0;
    dev = alloc_dev_with_lut();
    dev->hw_channels_ready = false;
    kms_close_device(dev);
    if (lut_free_calls != 1 || !list_empty(&nv_rs_kms_retained_devices))
        return 4;

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "finding1_lut.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

    def test_pr1241_finding2_dsc_detach_invalidates_win_owned_and_reattaches_compiled_c(self):
        """PR #1241 Finding 2: OWNER_NONE detach invalidates hw_win_owned (including on timeout),
        requiring a confirmed ownership attach before the next FP16 Window blank while preserving
        hw_win_owned in the sequential disable path."""
        ms = MODESET_C.read_text(encoding="utf-8")
        defines = "\n".join(
            line for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_CHANNEL_STRIDE")
            or line.startswith("#define NV_DRM_FMT_")
            or line.startswith("#define NV_RS_KMS_CONN_")
        )
        needs_q_fn = extract_function(ms, "static bool kms_head_needs_quiesce(")
        detach_fn = extract_function(ms, "static bool kms_hw_detach_head_core(")
        quiesce_fn = extract_function(ms, "static bool kms_hw_quiesce_heads_for_enable(")
        attach_fn = extract_function(ms, "static bool kms_hw_attach_window_owner(")
        blank_fn = extract_function(ms, "static bool kms_hw_blank_window_sync(")
        disable_fn = extract_function(ms, "static int kms_hw_disable_head_commit(")
        src_rect_fn = extract_function(ms, "static int nvdisp_win_resolve_src_rect(")
        commit_fn = extract_function(ms, "static int kms_hw_commit_head(")
        core_upd_fn = extract_function(ms, "static void kms_hw_push_core_update(")
        win_upd_fn = extract_function(ms, "static void kms_hw_push_win_update(")
        pctl_fn = extract_function(ms, "static inline u32 nvdisp_win_present_control(")
        fp16_pipe_fn = extract_function(ms, "static inline bool kms_uses_fp16_pipe(")
        cur_latch_fn = extract_function(ms, "static void kms_record_cur_latch_locked(")

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
#define __iomem
#define EPERM 1
#define EIO 5
#define EBUSY 16
#define ENODEV 19
#define EINVAL 22
#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_CONN_DP 1U
#define NV_RS_KMS_CONN_HDMI 2U
#define NV_RS_KMS_CONN_EDP 3U
#define pr_warn(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn_ratelimited(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
static inline u64 div_u64(u64 a, u32 b) {{ return a / b; }}

{defines}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
struct nv_rs_kms_memory {{ u64 handle_id; u8 is_vidmem; u8 block_linear; u64 vram_offset; u32 rm_ctxdma_handle; }};
struct nv_rs_kms_mode_timings {{
    u32 pixel_clock_khz; u32 hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal; u32 flags;
}};
#define NV_RS_KMS_ELD_MAX_BYTES 96U
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
struct nv_rs_dp_dsc_plan {{ u8 dsc_enabled; }};
struct nv_rs_kms_head_commit {{
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem; u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format, fb_offset; u64 fb_modifier;
    u32 src_x, src_y, src_w, src_h;
    struct nv_rs_kms_memory *cursor_mem; s32 cursor_x, cursor_y; u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES], audio_eld_len, audio_max_freq;
}};
struct nv_rs_kms_head_state {{
    bool hw_active, hw_modeset_retry, hw_win_owned, hw_win_blanked, hw_disable_pending;
    bool hw_ilut_armed, hw_ilut_dirty, hw_crc_disarm_pending, hw_win_latch_pending, hw_cur_latch_pending;
    bool hw_detach_pending, hw_disable_cleanup_pending, hw_dsc_enabled, crc_notifier_ready, hw_audio_active;
    u32 hw_pending_cleanup_dpy_mask, hw_dpy_id, hw_sor, hw_sor_proto, hw_fb_format, hw_cursor_w;
    u32 hw_latch_win_hi, hw_latch_win_lo, hw_latch_win_ctx, hw_latch_win_off;
    u32 hw_latch_cur_hi, hw_latch_cur_lo, hw_latch_cur_ctx;
    u32 hw_audio_dpy_id, hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES], hw_audio_eld_len, hw_audio_max_freq;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings hw_mode;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
}};
struct nv_rs_kms_device;
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {{
    (void)d; (void)hs; (void)pre;
}}
static void kms_audio_enable_head(struct nv_rs_kms_device *d, u32 head, struct nv_rs_kms_head_state *hs, const struct nv_rs_kms_head_commit *c) {{
    (void)d; (void)head; (void)hs; (void)c;
}}
struct nv_rs_kms_device {{
    bool rm_disp_ready, connector_probe_ok, has_physical_connectors, hw_channels_ready;
    bool hw_teardown_unconfirmed, hw_quiescing, pci_removed;
    struct nv_rs_kms_memory *default_lut;
    struct {{ u32 core_channel_class, window_channel_class, cursor_channel_class, max_sors; }} caps;
    void *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb; u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS]; u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    bool cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_disconnected_mask, dsc_pending_power_off_mask;
    u64 dsc_teardown_gen;
    bool dp_manual_enabled;
    u32 ca_boot_dpy, ca_boot_head, ca_boot_sor, num_heads;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};
#define BIT(n) (1U << (n))
#define msleep(ms) ((void)(ms))
static bool ca_multi = false;
static inline u32 readl(const void *p) {{ (void)p; return 0U; }}
struct ca_boot_state {{ u32 sor, window, display, cursor; }};
static bool ca_dp_route_matches(u32 c, u32 h) {{ (void)c; (void)h; return false; }}
static int ca_check_route(const struct nv_rs_kms_device *d, u32 dpy, u32 h) {{ (void)d; (void)dpy; (void)h; return 0; }}
static bool ca_use_rgb8(const struct nv_rs_kms_device *d, u32 dpy, u32 ct) {{ (void)d; (void)dpy; (void)ct; return false; }}
static int ca_secondary_tile(void *b, u32 h, u32 w) {{ (void)b; (void)h; (void)w; return 0; }}
static void ca_restore_boot(struct nv_rs_kms_device *d, u32 h, const struct ca_boot_state *b) {{ (void)d; (void)h; (void)b; }}
static bool readonly_probe = false;
static inline bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *d) {{ return d->caps.core_channel_class >= 0xc97dU; }}

enum ev_kind {{ EV_OWNER_NONE = 1, EV_OWNER_ATTACH = 2, EV_WIN_BLANK = 3, EV_CORE_MODESET_OWNER = 4, EV_CORE_DETACH = 5, EV_WIN_ILUT_ARM = 6 }};
static int events[64];
static int ev_len;
static int idle_fail_at = -1;
static int win_idle_fail = 0;
static int core_idle_seq;
static u32 last_core_win_owner_val = 0xffffffffU;
static u32 core_detach_put = 0U;
static int core_detach_kicked = 0;
static int core_detach_idled = 0;
static int fail_core_make_room_min = 0;
static int core_pb_buf, win_pb_buf;
static u8 fake_bar0[0x20000];

static void reset_trace(void) {{
    ev_len = 0; idle_fail_at = -1; win_idle_fail = 0; core_idle_seq = 0;
    fail_core_make_room_min = 0;
    last_core_win_owner_val = 0xffffffffU;
    core_detach_put = 0U; core_detach_kicked = 0; core_detach_idled = 0;
}}
static bool nvdisp_pb_make_room(void *ctrl, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 need) {{
    (void)ctrl;(void)put;
    if (fail_core_make_room_min > 0 && pb->cpu_va == &core_pb_buf && need >= (u32)fail_core_make_room_min)
        return false;
    return true;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    *put += 8U;
    if (pb->cpu_va == &core_pb_buf && m == NVDISP_CORE_WIN_SET_CTRL_BASE) {{
        last_core_win_owner_val = d;
        if (d == 0x0fU && ev_len < 64) events[ev_len++] = EV_OWNER_NONE;
    }}
    if (pb->cpu_va == &core_pb_buf && m == NVDISP_CORE_UPDATE && last_core_win_owner_val == 0U) {{
        if (ev_len < 64) events[ev_len++] = EV_OWNER_ATTACH;
        last_core_win_owner_val = 0xffffffffU;
    }}
    if (pb->cpu_va == &core_pb_buf && m == (NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_DISPLAY_ID0) && d == 0U) {{
        core_detach_put = *put;
        if (ev_len < 64) events[ev_len++] = EV_CORE_DETACH;
    }}
    if (pb->cpu_va == &win_pb_buf && m == NVDISP_WIN_SET_CTX_ILUT && d != 0U) {{
        if (ev_len < 64) events[ev_len++] = EV_WIN_ILUT_ARM;
    }}
    if (pb->cpu_va == &win_pb_buf && m == NVDISP_WIN_UPDATE) {{
        if (ev_len < 64) events[ev_len++] = EV_WIN_BLANK;
    }}
}}
static void nvdisp_pb_kickoff(void *ctrl, u32 put) {{
    if (ctrl == fake_bar0 && core_detach_put != 0U && put >= core_detach_put)
        core_detach_kicked = 1;
}}
static bool nvdisp_pb_wait_idle(void *ctrl, u32 put) {{
    if (ctrl == fake_bar0) {{
        int seq = core_idle_seq++;
        if (idle_fail_at == seq) return false;
        if (core_detach_kicked && core_detach_put != 0U && put >= core_detach_put)
            core_detach_idled = 1;
    }} else if (win_idle_fail) {{
        return false;
    }}
    return true;
}}
/* Nonzero: the ARMED poll for this value (the OLUT ContextDma) times out. */
static u32 armed_fail_exp = 0U;
static bool nvdisp_poll_armed_eq(void *reg, u32 mask, u32 exp) {{
    (void)reg;(void)mask;
    return armed_fail_exp == 0U || exp != armed_fail_exp;
}}
static u32 nvdisp_cursor_ctrl_disabled(const struct nv_rs_kms_device *d) {{ (void)d; return 0; }}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_kms_head_commit *c) {{ (void)d;(void)hb;(void)c; }}
static void kms_hw_cursor_imm_move(struct nv_rs_kms_device *d, u32 h, s32 x, s32 y) {{ (void)d;(void)h;(void)x;(void)y; }}
static bool kms_hw_disarm_crc_sync(struct nv_rs_kms_device *d, u32 h, u32 hb, void *c) {{ (void)d;(void)h;(void)hb;(void)c; return true; }}
static int kms_hw_disable_head(struct nv_rs_kms_device *d, u32 h, u32 hb, void *c, void *w) {{ (void)d;(void)h;(void)hb;(void)c;(void)w; return 0; }}
{cur_latch_fn}
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_dp_dsc_plan *p) {{ (void)d;(void)hb;(void)p; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{ return d->dsc_teardown_sink_mask; }}
static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *d, u32 dpy) {{ return (d->dsc_disconnected_mask & dpy) != 0U; }}
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy) {{ d->dsc_disconnected_mask &= ~dpy; }}
static bool kms_dp_has_pending_power_off(const struct nv_rs_kms_device *d, u32 dpy) {{ return (d->dsc_pending_power_off_mask & dpy) != 0U; }}
static void kms_dp_set_pending_power_off(struct nv_rs_kms_device *d, u32 dpy, bool bump) {{
    if ((d->dsc_disconnected_mask & dpy) == 0U) {{
        d->dsc_pending_power_off_mask |= dpy;
        if (bump) d->dsc_teardown_gen++;
    }}
}}
static void kms_dp_clear_pending_power_off(struct nv_rs_kms_device *d, u32 dpy) {{ d->dsc_pending_power_off_mask &= ~dpy; }}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{ (void)b;(void)c; d->dsc_teardown_sink_mask |= a; }}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 bit) {{ d->dsc_teardown_sink_mask &= ~bit; return true; }}
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 skip) {{ (void)d;(void)hs;(void)skip; return true; }}
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 dpy) {{ (void)d;(void)hs;(void)dpy; }}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 dpy, bool on) {{ (void)d;(void)dpy;(void)on; return 0; }}
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 sor, u32 h, u32 proto,
    const struct nv_rs_kms_mode_timings *m, u64 pclk, bool is10, bool prev_dsc, struct nv_rs_dp_dsc_plan *out) {{
    (void)d;(void)dpy;(void)sor;(void)h;(void)proto;(void)m;(void)pclk;(void)is10;(void)prev_dsc;
    memset(out, 0, sizeof(*out));
    return true;
}}
static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *d, u32 dpy, u64 tmds) {{ (void)d;(void)dpy;(void)tmds; return true; }}
static int kms_validate_mode_locked(struct nv_rs_kms_device *d, u32 dpy, u32 conn, u32 sor,
    const struct nv_rs_kms_mode_timings *m, u32 fmt) {{ (void)d;(void)dpy;(void)conn;(void)sor;(void)m;(void)fmt; return 0; }}
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 fallback) {{ (void)d;(void)dpy; return fallback; }}
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 dpy, u32 conn, u64 tmds) {{ (void)d;(void)dpy;(void)conn;(void)tmds; return NVDISP_SOR_PROTO_DP_A; }}
static void kms_enable_hdmi_gsp(struct nv_rs_kms_device *d, u32 dpy, bool en) {{ (void)d;(void)dpy;(void)en; }}
static bool nvdisp_fourcc_is_10bpc(u32 f) {{ (void)f; return false; }}
static bool nvdisp_fourcc_is_fp16(u32 f) {{ (void)f; return false; }}
static u32 nvdisp_fourcc_to_hw_fmt(u32 cls, u32 f) {{ (void)cls;(void)f; return 0xcfU; }}

{pctl_fn}
{fp16_pipe_fn}
{core_upd_fn}
{win_upd_fn}
{needs_q_fn}
static void ca_independent_core_update(struct nv_rs_kms_device *d, u32 h) {{ (void)d; (void)h; }}
{detach_fn}
{quiesce_fn}
{attach_fn}
{blank_fn}
{disable_fn}
{src_rect_fn}
{commit_fn}
static int run_hw_commit_d1(struct nv_rs_kms_device *d, const struct nv_rs_kms_head_commit *c) {{
    void __iomem *wait_win_ctrl = NULL;
    u32 wait_win_put = 0;
    int rc = kms_hw_commit_head(d, c, &wait_win_ctrl, &wait_win_put);
    if (rc == 0 && wait_win_ctrl)
        (void)nvdisp_pb_wait_idle(wait_win_ctrl, wait_win_put);
    return rc;
}}
#define kms_hw_commit_head(d, c) run_hw_commit_d1((d), (c))

int run_tests(void) {{
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_memory lut = {{ .rm_ctxdma_handle = 0xaa0001U }};
    struct nv_rs_kms_head_commit c;
    int i, idx_none = -1, idx_attach = -1, idx_blank = -1;

    memset(&dev, 0, sizeof(dev));
    dev.has_physical_connectors = true;
    dev.hw_channels_ready = true;
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.caps.max_sors = 4U;
    dev.disp_bar0 = fake_bar0;
    dev.core_pb.cpu_va = &core_pb_buf;
    dev.win_pb[0].cpu_va = &win_pb_buf;
    dev.win_ready[0] = true;
    dev.default_lut = &lut;

    /* 2a. Active DSC head (hw_win_owned=true): FP16 modeset detaches with OWNER_NONE,
     * invalidates hw_win_owned, and MUST run confirmed attach BEFORE Window blank! */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_win_owned = true;
    dev.heads[0].hw_dpy_id = 0x2000U;
    memset(&c, 0, sizeof(c));
    c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.connector_type = NV_RS_KMS_CONN_DP;
    c.mode.pixel_clock_khz = 148500U; c.mode.hdisplay = 1920U; c.mode.htotal = 2200U;
    c.mode.vdisplay = 1080U; c.mode.vtotal = 1125U;
    reset_trace();
    if (kms_hw_commit_head(&dev, &c) != 0) return 1;
    for (i = 0; i < ev_len; i++) {{
        if (events[i] == EV_OWNER_NONE && idx_none < 0) idx_none = i;
        if (events[i] == EV_OWNER_ATTACH && idx_none >= 0 && idx_attach < 0) idx_attach = i;
        if (events[i] == EV_WIN_BLANK && idx_none >= 0 && idx_blank < 0) idx_blank = i;
    }}
    if (idx_none < 0 || idx_attach <= idx_none || idx_blank <= idx_attach) return 2;
    if (!dev.heads[0].hw_win_owned) return 3;

    /* 2b. Detach timeout on active DSC head MUST STILL invalidate hw_win_owned;
     * then if attach times out on retry, Window blank MUST NOT run and hw_win_owned stays false. */
    dev.heads[0].hw_active = true;
    dev.heads[0].hw_dsc_enabled = true;
    dev.heads[0].hw_win_owned = true;
    dev.heads[0].hw_win_blanked = false;
    dev.heads[0].hw_dpy_id = 0x2000U;
    c.mode.pixel_clock_khz = 297000U;
    c.mode.hdisplay = 3840U; c.mode.htotal = 4400U;
    c.mode.vdisplay = 2160U; c.mode.vtotal = 2250U;
    reset_trace();
    idle_fail_at = 0; /* fail detach wait_idle */
    if (kms_hw_commit_head(&dev, &c) != -EBUSY) return 4;
    if (dev.heads[0].hw_win_owned || !dev.heads[0].hw_detach_pending) return 5;

    /* Retry: detach succeeds (idle seq 0), attach times out (idle seq 1) -> NO Window blank! */
    reset_trace();
    idle_fail_at = 1;
    if (kms_hw_commit_head(&dev, &c) != -EBUSY) return 6;
    if (dev.heads[0].hw_win_owned) return 7;
    for (i = 0; i < ev_len; i++) {{
        if (events[i] == EV_WIN_BLANK) return 8;
    }}

    /* Final retry: attach succeeds -> Window blank runs after attach! */
    reset_trace();
    if (kms_hw_commit_head(&dev, &c) != 0) return 9;
    idx_attach = -1; idx_blank = -1;
    for (i = 0; i < ev_len; i++) {{
        if (events[i] == EV_OWNER_ATTACH && idx_attach < 0) idx_attach = i;
        if (events[i] == EV_WIN_BLANK && idx_blank < 0) idx_blank = i;
    }}
    if (idx_attach < 0 || idx_blank <= idx_attach || !dev.heads[0].hw_win_owned) return 10;

    /* 2c. Sequential disable path actually stops the head (hw_active == false + Core detach
     * emitted, kicked off, and confirmed idle) while preserving hw_win_owned == true and NOT
     * writing OWNER_NONE. */
    reset_trace();
    c.enable = 0U;
    if (kms_hw_commit_head(&dev, &c) != 0) return 11;
    if (dev.heads[0].hw_active) return 12;
    if (!dev.heads[0].hw_win_owned) return 13;
    {{
        int saw_detach = 0;
        for (i = 0; i < ev_len; i++) {{
            if (events[i] == EV_OWNER_NONE) return 14;
            if (events[i] == EV_CORE_DETACH) saw_detach = 1;
        }}
        if (!saw_detach || !core_detach_kicked || !core_detach_idled) return 15;
    }}

    /* 2d. Timed-out primary-only Window blank invalidates cached ILUT state:
     * hw_ilut_dirty is set, a subsequent tearing flip is rejected (-EINVAL),
     * and the next same-mode synchronous integer flip MUST reprogram ILUT. */
    {{
        struct nv_rs_kms_memory fb = {{ .rm_ctxdma_handle = 0xbb0001U }};
        int saw_ilut_arm = 0;

        dev.heads[0].hw_active = true;
        dev.heads[0].hw_win_owned = true;
        dev.heads[0].hw_win_blanked = false;
        dev.heads[0].hw_ilut_armed = true;
        dev.heads[0].hw_ilut_dirty = false;
        dev.heads[0].hw_dpy_id = 0x2000U;
        dev.heads[0].hw_mode = c.mode;
        memset(&c, 0, sizeof(c));
        c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.connector_type = NV_RS_KMS_CONN_DP;
        c.mode = dev.heads[0].hw_mode;
        c.fb_width = 0U; c.fb_height = 0U;
        reset_trace();
        win_idle_fail = 1;
        if (kms_hw_commit_head(&dev, &c) != -EBUSY) return 16;
        if (!dev.heads[0].hw_ilut_dirty) return 17;

        /* Tearing integer flip must be rejected while hw_ilut_dirty is set. */
        reset_trace();
        c.fb_width = 1920U; c.fb_height = 1080U; c.fb_pitch = 1920U * 4U;
        c.primary_mem = &fb;
        c.tearing = 1U;
        if (kms_hw_commit_head(&dev, &c) != -EINVAL) return 18;

        /* Same-mode synchronous integer flip must reprogram ILUT and clear hw_ilut_dirty. */
        reset_trace();
        c.tearing = 0U;
        if (kms_hw_commit_head(&dev, &c) != 0) return 19;
        for (i = 0; i < ev_len; i++) {{
            if (events[i] == EV_WIN_ILUT_ARM) saw_ilut_arm = 1;
        }}
        if (!saw_ilut_arm || !dev.heads[0].hw_ilut_armed || dev.heads[0].hw_ilut_dirty) return 20;
    }}

    /* 2e. Confirmed FP16 modeset Window blank clears superseded hw_win_latch_pending even if
     * Core reservation then fails (-EBUSY), while a timed-out blank leaves the latch pending. */
    {{
        struct nv_rs_kms_memory fb = {{ .rm_ctxdma_handle = 0xcc0001U }};

        dev.heads[0].hw_active = true;
        dev.heads[0].hw_win_owned = true;
        dev.heads[0].hw_win_blanked = false;
        dev.heads[0].hw_win_latch_pending = true;
        dev.heads[0].hw_dpy_id = 0x2000U;
        memset(&c, 0, sizeof(c));
        c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.connector_type = NV_RS_KMS_CONN_DP;
        c.mode.pixel_clock_khz = 148500U;
        c.mode.hdisplay = 1920U; c.mode.htotal = 2200U;
        c.mode.vdisplay = 1080U; c.mode.vtotal = 1125U;
        c.fb_width = 1920U; c.fb_height = 1080U; c.fb_pitch = 1920U * 4U;
        c.primary_mem = &fb;

        /* Blank timeout -> -EBUSY and hw_win_latch_pending stays true. */
        reset_trace();
        win_idle_fail = 1;
        if (kms_hw_commit_head(&dev, &c) != -EBUSY) return 21;
        if (!dev.heads[0].hw_win_latch_pending || dev.heads[0].hw_win_blanked) return 22;

        /* Blank succeeds, Core reservation fails -> -EBUSY, blanked=true, latch cleared! */
        reset_trace();
        fail_core_make_room_min = 480;
        if (kms_hw_commit_head(&dev, &c) != -EBUSY) return 23;
        if (!dev.heads[0].hw_win_blanked || !dev.heads[0].hw_modeset_retry ||
            dev.heads[0].hw_win_latch_pending) return 24;
        fail_core_make_room_min = 0;
    }}

    /* 2f. PRRT_kwDOV-kH5s7GVpCi: the FP16 modeset records the cursor-off latch at the
     * first Core kickoff, before the OLUT wait. An OLUT timeout keeps -EBUSY and leaves
     * the latch tracking the disabled cursor (not the stale ContextDma from an earlier
     * cursor update); the second kickoff replaces it with the submitted cursor. */
    {{
        struct nv_rs_kms_memory cur = {{ .handle_id = 5U, .rm_ctxdma_handle = 0xdd0001U }};

        memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
        dev.heads[0].hw_cur_latch_pending = true;
        dev.heads[0].hw_latch_cur_ctx = 0x770001U;
        memset(&c, 0, sizeof(c));
        c.head = 0U; c.enable = 1U; c.dpy_id = 0x2000U; c.connector_type = NV_RS_KMS_CONN_DP;
        c.mode.pixel_clock_khz = 148500U;
        c.mode.hdisplay = 1920U; c.mode.htotal = 2200U;
        c.mode.vdisplay = 1080U; c.mode.vtotal = 1125U;
        c.cursor_mem = &cur; c.cursor_w = 64U; c.cursor_h = 64U;

        reset_trace();
        armed_fail_exp = lut.rm_ctxdma_handle;
        if (kms_hw_commit_head(&dev, &c) != -EBUSY) return 25;
        armed_fail_exp = 0U;
        if (!dev.heads[0].hw_modeset_retry || !dev.heads[0].hw_cur_latch_pending ||
            dev.heads[0].hw_latch_cur_ctx != 0U || dev.heads[0].hw_latch_cur_hi != 0U ||
            dev.heads[0].hw_latch_cur_lo != 0U) return 26;

        /* OLUT armed: the second kickoff submits the cursor, so its latch replaces it. */
        reset_trace();
        if (kms_hw_commit_head(&dev, &c) != 0) return 27;
        if (!dev.heads[0].hw_cur_latch_pending || dev.heads[0].hw_latch_cur_ctx != 0xdd0001U)
            return 28;

        /* FP16 modeset with no cursor: no second kickoff, latch stays cursor-off. */
        memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
        dev.heads[0].hw_cur_latch_pending = true;
        dev.heads[0].hw_latch_cur_ctx = 0x770001U;
        c.cursor_mem = NULL; c.cursor_w = 0U; c.cursor_h = 0U;
        reset_trace();
        if (kms_hw_commit_head(&dev, &c) != 0) return 29;
        if (!dev.heads[0].hw_cur_latch_pending || dev.heads[0].hw_latch_cur_ctx != 0U) return 30;

        /* Non-FP16 modeset (no default LUT): one kickoff records the submitted cursor. */
        memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
        dev.default_lut = NULL;
        c.cursor_mem = &cur; c.cursor_w = 64U; c.cursor_h = 64U;
        reset_trace();
        if (kms_hw_commit_head(&dev, &c) != 0) return 31;
        dev.default_lut = &lut;
        if (!dev.heads[0].hw_cur_latch_pending || dev.heads[0].hw_latch_cur_ctx != 0xdd0001U)
            return 32;
    }}

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "finding2_win_owner.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

    def test_pr1241_finding3_exit_transfers_retained_devices_to_core_module_compiled_c(self):
        """PR #1241 Finding 3: When exit retry on nv_rs_kms_retained_devices fails,
        nv_rs_modeset_exit transfers every retained device's channel DMA buffers +
        LUT/cursor/FB VRAM/sysmem backing to nvidia_rs.ko, keeping backing pinned until
        confirmed RM_FREE or positive GPU stop evidence; successful exit retry is unchanged."""
        ms = MODESET_C.read_text(encoding="utf-8")
        exp = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text(encoding="utf-8")
        abi = (ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h").read_text(encoding="utf-8")

        park_dev_fn = extract_function(ms, "static void kms_park_retained_device(")
        exit_fn = extract_function(ms, "static void __exit nv_rs_modeset_exit(")

        note_q_fn = extract_function(exp, "void nv_rs_modeset_dma_note_gpu_quiescence(")
        is_q_fn = extract_function(exp, "static bool nv_rs_dma_gpu_quiesced(")
        take_q_fn = extract_function(exp, "static bool nv_rs_dma_gpu_take_quiesced(")
        rec_settled_pub_fn = extract_function(exp, "void nv_rs_modeset_record_settled_cleanups(")
        rec_settled_fn = extract_function(exp, "static void nv_rs_retained_mem_record_settled(")
        has_unq_fn = extract_function(exp, "bool nv_rs_modeset_has_unquiesced_parked(")
        take_settled_fn = extract_function(exp, "void nv_rs_modeset_take_settled_cleanups(")
        rel_mem_fn = extract_function(exp, "static void nv_rs_retained_mem_release(")
        mem_park_fn = extract_function(exp, "void nv_rs_modeset_mem_park(")
        dma_park_fn = extract_function(exp, "void nv_rs_modeset_dma_park(")
        reclaim_fn = extract_function(exp, "u32 nv_rs_modeset_dma_reclaim(")
        rel_client_fn = extract_function(exp, "void nv_rs_modeset_dma_release_client(")
        drain_fn = extract_function(exp, "void nv_rs_modeset_dma_drain(")

        rm_free_start = abi.index("#define NV_RS_RM_OP_FREE")
        rm_free_cmd_def = abi[rm_free_start:abi.index("#ifdef __KERNEL__", rm_free_start)]
        ret_mem_start = abi.index("struct nv_rs_modeset_retained_mem {")
        ret_mem_def = abi[ret_mem_start:abi.index("#endif", ret_mem_start)]

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define __exit
#define __iomem
#define __force
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_GPUS 32
#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_RETAINED_DSC 8
#define NV_RS_MODESET_QUIESCED_GPUS 8U
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define pr_info(...) do {{}} while (0)
#define pr_warn(...) do {{}} while (0)
#define pr_err(...) do {{}} while (0)

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD_INIT(name) {{ &(name), &(name) }}
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del(struct list_head *e) {{ e->prev->next = e->next; e->next->prev = e->prev; }}
static inline void list_del_init(struct list_head *e) {{ list_del(e); INIT_LIST_HEAD(e); }}
static inline void list_splice_init(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->next;
        f->prev = h; h->next = f; la->next = at; at->prev = la; INIT_LIST_HEAD(l);
    }}
}}
static inline void list_splice_tail_init(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->prev;
        f->prev = at; at->next = f; la->next = h; h->prev = la; INIT_LIST_HEAD(l);
    }}
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

static int nv_rs_kms_lock, nv_rs_retained_dma_lock, nv_rs_dma_gpu_lock;
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
static inline void *kzalloc(size_t sz, int g) {{ (void)g; return calloc(1, sz); }}
static inline void kfree(void *p) {{ free(p); }}
static inline void kvfree(void *p) {{ free(p); }}
static inline void iounmap(void *p) {{ (void)p; }}
static inline void vunmap(void *p) {{ (void)p; }}

struct page {{ int ref; }};
struct sg_table {{ int mapped; }};
struct device {{ int ref; }};
#define DMA_TO_DEVICE 1
struct nv_rs_modeset_dma_buf {{ void *cpu_va; u64 dma_addr; u64 size; void *os_handle; bool retained; }};
struct nv_rs_retained_dma {{ struct nv_rs_modeset_dma_buf buf; u32 gpu_id; u32 h_client; struct list_head link; }};
struct nv_rs_modeset_dma_handle {{ u32 id; struct nv_rs_retained_dma *park; }};
{rm_free_cmd_def}
{ret_mem_def}

enum nv_rs_dma_gpu_state {{ NV_RS_DMA_GPU_SLOT_FREE = 0, NV_RS_DMA_GPU_QUIESCED, NV_RS_DMA_GPU_MAY_WRITE }};
struct nv_rs_dma_gpu_verdict {{ u32 gpu_id; enum nv_rs_dma_gpu_state state; }};
static struct nv_rs_dma_gpu_verdict nv_rs_dma_gpu[NV_RS_MODESET_QUIESCED_GPUS];
static LIST_HEAD(nv_rs_retained_dma_list);
static LIST_HEAD(nv_rs_retained_mem_list);
struct nv_rs_settled_dsc_cleanup {{
    bool active; u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
}};
static struct nv_rs_settled_dsc_cleanup nv_rs_settled_dsc_cleanups[NV_RS_KMS_MAX_GPUS];

static int dma_freed_cnt, vram_freed_cnt, page_put_cnt, pin_rel_cnt, rm_free_calls;
static int dma_unmap_cnt, sg_free_cnt, dev_put_cnt;
static int page_put_before_pin_rel_ok = 1;
static int dma_unmap_before_page_put_ok = 1;
static void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs) {{
    (void)dir; (void)attrs;
    if (page_put_cnt != 0 || pin_rel_cnt != 0) dma_unmap_before_page_put_ok = 0;
    if (dev && sgt) {{ sgt->mapped = 0; dma_unmap_cnt++; }}
}}
static void sg_free_table(struct sg_table *sgt) {{ if (sgt) sg_free_cnt++; }}
static void put_device(struct device *dev) {{
    if (page_put_cnt != 0 || pin_rel_cnt != 0) dma_unmap_before_page_put_ok = 0;
    if (dev) {{
        dev->ref--;
        dev_put_cnt++;
        if (dev->ref == 0)
            free(dev);
    }}
}}
static u32 mock_rm_free_st = 0x65U;
struct mock_pin_entry {{
    u64 tok;
    struct page *pages[2];
    u32 page_count;
    bool active;
}};
static struct mock_pin_entry mock_pins[8];
static u64 next_pin_tok = 0x201ULL;

static void mock_pin_register(u64 tok, struct page *p0, struct page *p1) {{
    for (int i = 0; i < 8; i++) {{
        if (!mock_pins[i].active) {{
            mock_pins[i].tok = tok;
            mock_pins[i].pages[0] = p0;
            mock_pins[i].pages[1] = p1;
            mock_pins[i].page_count = 2U;
            mock_pins[i].active = true;
            return;
        }}
    }}
}}
static void mock_pin_forget(u64 tok) {{
    for (int i = 0; i < 8; i++) {{
        if (mock_pins[i].active && mock_pins[i].tok == tok) {{
            mock_pins[i].active = false;
            return;
        }}
    }}
}}

static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{
    if (b && b->os_handle) {{
        struct nv_rs_modeset_dma_handle *h = (struct nv_rs_modeset_dma_handle *)b->os_handle;
        free(h->park);
        free(h);
        memset(b, 0, sizeof(*b));
        dma_freed_cnt++;
    }}
}}
static void nv_rs_modeset_vram_free(u32 g, u64 tok) {{ (void)g; if (tok) vram_freed_cnt++; }}
static void put_page(struct page *p) {{ if (p) {{ p->ref--; page_put_cnt++; }} }}
static void nv_rs_rmapi_os_release_kms_pages(u64 tok) {{
    if (tok) {{
        bool found = false;
        for (int i = 0; i < 8; i++) {{
            if (mock_pins[i].active && mock_pins[i].tok == tok) {{
                found = true;
                if (page_put_cnt < (int)mock_pins[i].page_count)
                    page_put_before_pin_rel_ok = 0;
                for (u32 j = 0; j < mock_pins[i].page_count; j++) {{
                    if (mock_pins[i].pages[j]->ref != 0)
                        page_put_before_pin_rel_ok = 0;
                }}
                mock_pins[i].active = false;
                break;
            }}
        }}
        if (!found)
            page_put_before_pin_rel_ok = 0;
        pin_rel_cnt++;
    }}
}}
static void nv_rs_modeset_op(void *sp, void *cmd_p) {{
    struct nv_rs_rm_free_cmd *c = (struct nv_rs_rm_free_cmd *)cmd_p;
    (void)sp;
    rm_free_calls++;
    c->status = mock_rm_free_st;
}}

{note_q_fn}
{is_q_fn}
{take_q_fn}
{rec_settled_pub_fn}
{rec_settled_fn}
{has_unq_fn}
{take_settled_fn}
{rel_mem_fn}
{mem_park_fn}
{dma_park_fn}
{reclaim_fn}
{rel_client_fn}
{drain_fn}

struct nv_rs_kms_memory {{
    u8 is_vidmem; u64 vram_token; u64 bar1_cookie; u64 bar1_phys;
    u64 sysmem_pin_token; struct page **pages; u32 page_count; void *kmap_addr;
}};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct nv_rs_kms_memory mem;
    struct nv_rs_modeset_retained_mem *park;
    struct sg_table *sysmem_dma_sgt;
    struct device *sysmem_dma_dev;
}};
struct nv_rs_kms_head_state {{ struct nv_rs_modeset_dma_buf crc_notifier_buf; }};
struct nv_rs_kms_retained_session {{
    struct list_head link; u32 gpu_id, h_client;
    u32 unconfirmed_scanout_mask;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_retained_mem *exit_park;
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_device {{
    struct list_head link;
    u32 gpu_id, h_client;
    u32 unquiesced_dpy_mask, unconfirmed_scanout_mask;
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask, dsc_pending_power_off_mask;
    bool rm_open, pci_removed;
    void *disp_bar0; void *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, notify_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list, deferred_free_list, retained_mem_list;
    struct nv_rs_kms_retained_session *session_retention;
    struct nv_rs_modeset_retained_mem *exit_park;
    int fb_slot_ida;
}};

static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_kms_retained_devices);
struct nv_rs_kms_retained_dsc_cleanup {{
    bool active; u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
}};
static struct nv_rs_kms_retained_dsc_cleanup
    nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];
static bool nv_rs_sysfs_nvidia_modeset_linked = false;
static bool nv_rs_modeset_compat_registered = false;
static int nv_rs_modeset_misc, nv_rs_modeset_compat_misc;
static void *nv_rs_kms_wq = NULL;
struct {{ struct {{ struct {{ void *parent; }} kobj; }} mkobj; }} this_mod;
#define THIS_MODULE (&this_mod)
static bool mock_exit_retry_succeeds = false;
static int exit_retry_freed_cnt = 0;

static void nv_rs_modeset_register_bar1_revoke(void *p) {{ (void)p; }}
static void nv_rs_modeset_set_callbacks(void *p) {{ (void)p; }}
static void sysfs_remove_link(void *p, const char *n) {{ (void)p; (void)n; }}
static void misc_deregister(int *m) {{ (void)m; }}
static void destroy_workqueue(void *w) {{ (void)w; }}
static void kms_retire_retained_sessions(u32 g, bool f) {{ (void)g; (void)f; }}
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) {{ (void)m; }}
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) {{ (void)g; (void)c; }}
static void nv_rs_modeset_close_gpu(u32 g, void *sp) {{ (void)g; (void)sp; }}
static int ida_destroy_calls = 0;
static void ida_destroy(int *ida) {{ (void)ida; ida_destroy_calls++; }}
static void kms_free_mem_entry_shell(struct nv_rs_kms_mem_entry *e) {{ free(e->park); free(e); }}

static void kms_retire_retained_devices(u32 g, bool f) {{
    (void)g; (void)f;
    if (!mock_exit_retry_succeeds) return;
    while (!list_empty(&nv_rs_kms_retained_devices)) {{
        struct nv_rs_kms_device *d = list_first_entry(&nv_rs_kms_retained_devices,
                                                      struct nv_rs_kms_device, link);
        list_del_init(&d->link);
        nv_rs_modeset_dma_free(&d->core_pb);
        free(d);
        exit_retry_freed_cnt++;
    }}
}}

{park_dev_fn}
{exit_fn}

static struct nv_rs_modeset_dma_buf make_dma_buf(u32 id) {{
    struct nv_rs_modeset_dma_buf b;
    struct nv_rs_modeset_dma_handle *h = (struct nv_rs_modeset_dma_handle *)calloc(1, sizeof(*h));
    h->id = id;
    h->park = (struct nv_rs_retained_dma *)calloc(1, sizeof(*h->park));
    memset(&b, 0, sizeof(b));
    b.os_handle = h;
    return b;
}}

static struct nv_rs_kms_device *make_retained_dev(u32 gpu_id, u32 h_client, struct page *p0, struct page *p1) {{
    struct nv_rs_kms_device *d = (struct nv_rs_kms_device *)calloc(1, sizeof(*d));
    struct nv_rs_kms_mem_entry *lut = (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(*lut));
    struct nv_rs_kms_mem_entry *sys = (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(*sys));
    INIT_LIST_HEAD(&d->link);
    INIT_LIST_HEAD(&d->mem_list);
    INIT_LIST_HEAD(&d->retained_mem_list);
    INIT_LIST_HEAD(&d->deferred_free_list);
    d->gpu_id = gpu_id;
    d->h_client = h_client;
    d->core_pb = make_dma_buf(1);
    d->notify_pb = make_dma_buf(2);
    d->win_pb[0] = make_dma_buf(3);
    d->heads[0].crc_notifier_buf = make_dma_buf(4);

    lut->park = (struct nv_rs_modeset_retained_mem *)calloc(1, sizeof(*lut->park));
    lut->mem.is_vidmem = 1;
    lut->mem.vram_token = 0x101ULL;
    INIT_LIST_HEAD(&lut->link);
    list_add_tail(&lut->link, &d->mem_list);

    sys->park = (struct nv_rs_modeset_retained_mem *)calloc(1, sizeof(*sys->park));
    sys->mem.is_vidmem = 0;
    sys->mem.pages = (struct page **)calloc(2, sizeof(struct page *));
    sys->mem.pages[0] = p0; p0->ref = 1;
    sys->mem.pages[1] = p1; p1->ref = 1;
    sys->mem.page_count = 2;
    sys->mem.sysmem_pin_token = next_pin_tok++;
    mock_pin_register(sys->mem.sysmem_pin_token, p0, p1);
    sys->sysmem_dma_sgt = (struct sg_table *)calloc(1, sizeof(*sys->sysmem_dma_sgt));
    sys->sysmem_dma_sgt->mapped = 1;
    sys->sysmem_dma_dev = (struct device *)calloc(1, sizeof(*sys->sysmem_dma_dev));
    sys->sysmem_dma_dev->ref = 1;
    INIT_LIST_HEAD(&sys->link);
    list_add_tail(&sys->link, &d->deferred_free_list);
    return d;
}}

int run_tests(void) {{
    struct page p0 = {{0}}, p1 = {{0}}, p2 = {{0}}, p3 = {{0}}, p4 = {{0}}, p5 = {{0}};
    struct nv_rs_kms_device *d;

    /* 3a. Failed exit retry transfers complete retained device + unquiesced DSC/power-off
     * masks to nvidia_rs.ko; refused RM_FREE keeps backing pinned AND keeps the reopen gate
     * armed; confirmed RM_FREE releases backing, clears the gate, and transfers the 4 DSC/FEC/
     * power-off masks to the successor via nv_rs_modeset_take_settled_cleanups(). */
    mock_exit_retry_succeeds = false;
    d = make_retained_dev(0x10U, 0xc1e00010U, &p0, &p1);
    d->unquiesced_dpy_mask = 0x100U;
    d->dsc_teardown_sink_mask = 0x100U;
    d->dsc_teardown_fec_mask = 0x200U;
    d->dsc_teardown_fec_ready_mask = 0x400U;
    d->dsc_pending_power_off_mask = 0x800U;
    list_add_tail(&d->link, &nv_rs_kms_retained_devices);
    nv_rs_modeset_exit();
    if (!list_empty(&nv_rs_kms_retained_devices) || ida_destroy_calls != 1) return 1;
    if (list_empty(&nv_rs_retained_dma_list) || list_empty(&nv_rs_retained_mem_list)) return 2;
    if (!nv_rs_modeset_has_unquiesced_parked(0x10U)) return 21;
    if (dma_freed_cnt != 0 || vram_freed_cnt != 0 || page_put_cnt != 0 || pin_rel_cnt != 0) return 3;

    mock_rm_free_st = 0x65U; /* refused */
    if (nv_rs_modeset_dma_reclaim(0x10U) != 0U) return 4;
    if (!nv_rs_modeset_has_unquiesced_parked(0x10U)) return 22;
    if (dma_freed_cnt != 0 || vram_freed_cnt != 0 || page_put_cnt != 0 || pin_rel_cnt != 0) return 5;
    if (p0.ref != 1 || p1.ref != 1) return 6;

    mock_rm_free_st = 0x23U; /* NV_ERR_INVALID_CLIENT confirms gone */
    if (nv_rs_modeset_dma_reclaim(0x10U) != 6U) return 7; /* 4 dma + 2 mem */
    if (nv_rs_modeset_has_unquiesced_parked(0x10U)) return 23;
    {{
        u32 cs = 0U, cf = 0U, cfr = 0U, cpo = 0U;
        nv_rs_modeset_take_settled_cleanups(0x10U, &cs, &cf, &cfr, &cpo);
        if (cs != 0x100U || cf != 0x200U || cfr != 0x400U || cpo != 0x800U) return 24;
        nv_rs_modeset_take_settled_cleanups(0x10U, &cs, &cf, &cfr, &cpo);
        if ((cs | cf | cfr | cpo) != 0U) return 25;
    }}
    if (dma_freed_cnt != 4 || vram_freed_cnt != 1 || page_put_cnt != 2 || pin_rel_cnt != 1) return 8;
    if (dma_unmap_cnt != 1 || sg_free_cnt != 1 || dev_put_cnt != 1 || !dma_unmap_before_page_put_ok) return 26;
    if (!page_put_before_pin_rel_ok || p0.ref != 0 || p1.ref != 0) return 9;
    if (!list_empty(&nv_rs_retained_dma_list) || !list_empty(&nv_rs_retained_mem_list)) return 10;

    /* 3b. Module-exit drain without positive GPU stop evidence keeps backing pinned;
     * with positive stop evidence releases all backing via nv_rs_modeset_dma_drain()
     * without touching RM. */
    dma_freed_cnt = vram_freed_cnt = page_put_cnt = pin_rel_cnt = rm_free_calls = 0;
    dma_unmap_cnt = sg_free_cnt = dev_put_cnt = 0;
    page_put_before_pin_rel_ok = 1;
    dma_unmap_before_page_put_ok = 1;
    d = make_retained_dev(0x20U, 0xc1e00020U, &p2, &p3);
    list_add_tail(&d->link, &nv_rs_kms_retained_devices);
    nv_rs_modeset_exit();
    {{
        struct nv_rs_retained_dma *unconf_dmas[4] = {{NULL, NULL, NULL, NULL}};
        struct nv_rs_modeset_retained_mem *unconf_mems[2] = {{NULL, NULL}};
        int unconf_dma_cnt = 0, unconf_mem_cnt = 0;
        struct nv_rs_retained_dma *r;
        struct nv_rs_modeset_retained_mem *m;
        list_for_each_entry(r, &nv_rs_retained_dma_list, link) {{
            if (unconf_dma_cnt < 4) unconf_dmas[unconf_dma_cnt++] = r;
        }}
        list_for_each_entry(m, &nv_rs_retained_mem_list, link) {{
            if (unconf_mem_cnt < 2) unconf_mems[unconf_mem_cnt++] = m;
        }}
        if (unconf_dma_cnt != 4 || unconf_mem_cnt != 2) return 16;

        nv_rs_modeset_dma_note_gpu_quiescence(0x20U, false);
        nv_rs_modeset_dma_drain();
        if (dma_freed_cnt != 0 || vram_freed_cnt != 0 || page_put_cnt != 0 || pin_rel_cnt != 0 ||
            dma_unmap_cnt != 0 || sg_free_cnt != 0 || dev_put_cnt != 0) return 11;
        if (p2.ref != 1 || p3.ref != 1) return 12;
        if (!list_empty(&nv_rs_retained_dma_list) || !list_empty(&nv_rs_retained_mem_list)) return 13;
        for (int i = 0; i < unconf_dma_cnt; i++) {{
            if (!unconf_dmas[i]->buf.os_handle) return 17;
        }}
        for (int i = 0; i < unconf_mem_cnt; i++) {{
            if (unconf_mems[i]->is_vidmem) {{
                if (!unconf_mems[i]->vram_token) return 18;
            }} else {{
                if (!unconf_mems[i]->pages || unconf_mems[i]->page_count != 2U ||
                    !unconf_mems[i]->sysmem_pin_token ||
                    !unconf_mems[i]->sysmem_dma_sgt || !unconf_mems[i]->sysmem_dma_dev) return 19;
            }}
        }}
        /* Test-only fixture disposal: preserve fail-closed driver behavior while
         * preventing the host harness from leaking the unlinked test allocations. */
        for (int i = 0; i < unconf_dma_cnt; i++) {{
            struct nv_rs_modeset_dma_handle *h =
                (struct nv_rs_modeset_dma_handle *)unconf_dmas[i]->buf.os_handle;
            free(h->park);
            free(h);
            free(unconf_dmas[i]);
        }}
        for (int i = 0; i < unconf_mem_cnt; i++) {{
            if (!unconf_mems[i]->is_vidmem) {{
                mock_pin_forget(unconf_mems[i]->sysmem_pin_token);
                free(unconf_mems[i]->sysmem_dma_sgt);
                free(unconf_mems[i]->sysmem_dma_dev);
                free(unconf_mems[i]->pages);
            }}
            free(unconf_mems[i]);
        }}
    }}

    page_put_before_pin_rel_ok = 1;
    dma_unmap_before_page_put_ok = 1;
    d = make_retained_dev(0x30U, 0xc1e00030U, &p4, &p5);
    list_add_tail(&d->link, &nv_rs_kms_retained_devices);
    nv_rs_modeset_exit();
    nv_rs_modeset_dma_note_gpu_quiescence(0x30U, true);
    nv_rs_modeset_dma_drain();
    if (rm_free_calls != 0 || dma_freed_cnt != 4 || vram_freed_cnt != 1 ||
        page_put_cnt != 2 || pin_rel_cnt != 1 || !page_put_before_pin_rel_ok ||
        dma_unmap_cnt != 1 || sg_free_cnt != 1 || dev_put_cnt != 1 ||
        !dma_unmap_before_page_put_ok ||
        p4.ref != 0 || p5.ref != 0) return 14;

    /* 3b2. Confirmed GPU stop in nv_rs_modeset_dma_reclaim() releases backing AND publishes
     * pending DSC/FEC/power-off masks for successor adoption. */
    dma_freed_cnt = vram_freed_cnt = page_put_cnt = pin_rel_cnt = rm_free_calls = 0;
    page_put_before_pin_rel_ok = 1;
    p0.ref = p1.ref = 0;
    d = make_retained_dev(0x35U, 0xc1e00035U, &p0, &p1);
    d->unquiesced_dpy_mask = 0x10U;
    d->dsc_teardown_sink_mask = 0x10U;
    d->dsc_teardown_fec_mask = 0x20U;
    d->dsc_teardown_fec_ready_mask = 0x40U;
    d->dsc_pending_power_off_mask = 0x80U;
    list_add_tail(&d->link, &nv_rs_kms_retained_devices);
    nv_rs_modeset_exit();
    nv_rs_modeset_dma_note_gpu_quiescence(0x35U, true);
    if (nv_rs_modeset_dma_reclaim(0x35U) != 6U) return 26;
    if (rm_free_calls != 0 || nv_rs_modeset_has_unquiesced_parked(0x35U) ||
        !page_put_before_pin_rel_ok || p0.ref != 0 || p1.ref != 0) return 27;
    {{
        u32 cs = 0U, cf = 0U, cfr = 0U, cpo = 0U;
        nv_rs_modeset_take_settled_cleanups(0x35U, &cs, &cf, &cfr, &cpo);
        if (cs != 0x10U || cf != 0x20U || cfr != 0x40U || cpo != 0x80U) return 28;
    }}

    /* 3b3. Module-local nv_rs_retained_dsc_cleanups[] (e.g. from connector-only close or
     * successful exit-time retirement) is transferred to core before unload. */
    memset(nv_rs_retained_dsc_cleanups, 0, sizeof(nv_rs_retained_dsc_cleanups));
    nv_rs_retained_dsc_cleanups[0].active = true;
    nv_rs_retained_dsc_cleanups[0].gpu_id = 0x38U;
    nv_rs_retained_dsc_cleanups[0].sink_mask = 0x1000U;
    nv_rs_retained_dsc_cleanups[0].fec_mask = 0x2000U;
    nv_rs_retained_dsc_cleanups[0].fec_ready_mask = 0x4000U;
    nv_rs_retained_dsc_cleanups[0].power_off_mask = 0x8000U;
    nv_rs_modeset_exit();
    if (nv_rs_retained_dsc_cleanups[0].active) return 29;
    {{
        u32 cs = 0U, cf = 0U, cfr = 0U, cpo = 0U;
        nv_rs_modeset_take_settled_cleanups(0x38U, &cs, &cf, &cfr, &cpo);
        if (cs != 0x1000U || cf != 0x2000U || cfr != 0x4000U || cpo != 0x8000U) return 30;
    }}

    /* 3c. Successful exit retry is unchanged and parks ZERO items. */
    mock_exit_retry_succeeds = true;
    exit_retry_freed_cnt = 0;
    d = (struct nv_rs_kms_device *)calloc(1, sizeof(*d));
    INIT_LIST_HEAD(&d->link);
    INIT_LIST_HEAD(&d->mem_list);
    INIT_LIST_HEAD(&d->retained_mem_list);
    INIT_LIST_HEAD(&d->deferred_free_list);
    d->gpu_id = 0x40U;
    d->h_client = 0xc1e00040U;
    d->core_pb = make_dma_buf(9);
    list_add_tail(&d->link, &nv_rs_kms_retained_devices);
    nv_rs_modeset_exit();
    if (exit_retry_freed_cnt != 1 || !list_empty(&nv_rs_retained_dma_list) ||
        !list_empty(&nv_rs_retained_mem_list)) return 15;

    /* 3d. Handle-only retained session (no DMA buffers, no masks) with failed exit retry
     * parks its client handle via nv_rs_modeset_mem_park so core can retry RM_FREE later
     * without falsely flagging nv_rs_modeset_has_unquiesced_parked(). */
    mock_exit_retry_succeeds = false;
    rm_free_calls = 0;
    mock_rm_free_st = 0U;
    {{
        struct nv_rs_kms_retained_session *hs =
            (struct nv_rs_kms_retained_session *)calloc(1, sizeof(*hs));
        INIT_LIST_HEAD(&hs->link);
        hs->gpu_id = 0x45U;
        hs->h_client = 0xc1e00045U;
        hs->exit_park = (struct nv_rs_modeset_retained_mem *)calloc(1, sizeof(*hs->exit_park));
        list_add_tail(&hs->link, &nv_rs_retained_session_list);
    }}
    nv_rs_modeset_exit();
    if (list_empty(&nv_rs_retained_mem_list) || nv_rs_modeset_has_unquiesced_parked(0x45U))
        return 32;
    if (nv_rs_modeset_dma_reclaim(0x45U) != 1U || rm_free_calls != 1 ||
        !list_empty(&nv_rs_retained_mem_list))
        return 33;

    for (int i = 0; i < 8; i++) {{
        if (mock_pins[i].active) return 31;
    }}

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "finding3_exit_transfer.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

    def test_pr1241_r3_finding1_unconfirmed_non_dsc_head_blocks_reopen_compiled_c(self):
        """PR #1241 R3 Finding 1: A failed Window blank on a non-DSC head + failed root RM_FREE
        carries unconfirmed_scanout_mask into the same-GPU reopen gate (both retained device and
        retained session and cross-unload parked paths), blocking replacement kms_init_rm_display_session
        until confirmed retirement or positive GPU stop evidence, while leaving unrelated GPUs
        and confirmed-stopped sessions unaffected."""
        ms = MODESET_C.read_text(encoding="utf-8")
        exp = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text(encoding="utf-8")
        abi = (ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h").read_text(encoding="utf-8")

        ret_mem_start = abi.index("struct nv_rs_modeset_retained_mem {")
        ret_mem_def = abi[ret_mem_start:abi.index("#endif", ret_mem_start)]
        rm_free_start = abi.index("#define NV_RS_RM_OP_FREE")
        rm_free_cmd_def = abi[rm_free_start:abi.index("#ifdef __KERNEL__", rm_free_start)]

        defines = "\n".join(
            line for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_")
            or line.startswith("#define NV_KMS_H_")
        )

        # Extract real driver functions
        rm_conf_fn = extract_function(ms, "static inline bool kms_rm_free_status_confirmed(")
        retain_masks_fn = extract_function(ms, "static void kms_dp_retain_masks_locked(")
        retain_pend_fn = extract_function(ms, "static void kms_dp_retain_pending_cleanups(")
        rel_sess_fn = extract_function(ms, "static void kms_retained_session_release(")
        rel_stop_sess_fn = extract_function(ms, "static bool kms_release_stopped_retained_sessions(")
        retire_sess_fn = extract_function(ms, "static void kms_retire_retained_sessions(")
        has_retiring_locked_fn = extract_function(ms, "static bool kms_has_retiring_session_locked(")
        has_retiring_fn = extract_function(ms, "static bool kms_has_retiring_session(")
        has_unq_fn = extract_function(ms, "static bool kms_has_unquiesced_retained_session_locked(")
        adopt_fn = extract_function(ms, "static void kms_dp_adopt_retained_cleanups_locked(")
        open_fn = extract_function(ms, "static int kms_open_device(")
        td_hw_fn = extract_function(ms, "static int kms_teardown_hw_client(")
        fin_dev_fn = extract_function(ms, "static void kms_finish_retired_device(")
        rel_stop_dev_fn = extract_function(ms, "static bool kms_release_stopped_retained_devices(")
        settle_live_fn = extract_function(ms, "static void kms_settle_stopped_live_devices(")
        retire_dev_fn = extract_function(ms, "static void kms_retire_retained_devices(")
        close_fn = extract_function(ms, "static void kms_close_device(")
        needs_q_fn = extract_function(ms, "static bool kms_head_needs_quiesce(")
        disable_head_fn = extract_function(ms, "static int kms_hw_disable_head(")
        park_dev_fn = extract_function(ms, "static void kms_park_retained_device(")

        note_q_fn = extract_function(exp, "void nv_rs_modeset_dma_note_gpu_quiescence(")
        is_q_fn = extract_function(exp, "static bool nv_rs_dma_gpu_quiesced(")
        take_q_fn = extract_function(exp, "static bool nv_rs_dma_gpu_take_quiesced(")
        stop_conf_fn = extract_function(exp, "bool nv_rs_modeset_dma_gpu_stop_confirmed(")
        rec_settled_pub_fn = extract_function(exp, "void nv_rs_modeset_record_settled_cleanups(")
        rec_settled_fn = extract_function(exp, "static void nv_rs_retained_mem_record_settled(")
        has_unq_parked_fn = extract_function(exp, "bool nv_rs_modeset_has_unquiesced_parked(")
        take_settled_fn = extract_function(exp, "void nv_rs_modeset_take_settled_cleanups(")
        rel_mem_fn = extract_function(exp, "static void nv_rs_retained_mem_release(")
        mem_park_fn = extract_function(exp, "void nv_rs_modeset_mem_park(")
        reclaim_fn = extract_function(exp, "u32 nv_rs_modeset_dma_reclaim(")
        rel_client_fn = extract_function(exp, "void nv_rs_modeset_dma_release_client(")

        harness = f"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
#define __iomem
#define __force
#define GFP_KERNEL 0
#define U64_MAX (~0ULL)
#define NV_RS_KMS_MAX_GPUS 32
#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_RETAINED_DSC 8
#define NV_RS_MODESET_QUIESCED_GPUS 8U
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define pr_info(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_err(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn_ratelimited(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)

{defines}

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD_INIT(name) {{ &(name), &(name) }}
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del(struct list_head *e) {{ e->prev->next = e->next; e->next->prev = e->prev; }}
static inline void list_del_init(struct list_head *e) {{ list_del(e); INIT_LIST_HEAD(e); }}
static inline void list_splice_init(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->next;
        f->prev = h; h->next = f; la->next = at; at->prev = la; INIT_LIST_HEAD(l);
    }}
}}
static inline void list_splice_tail(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->prev;
        f->prev = at; at->next = f; la->next = h; h->prev = la;
    }}
}}
static inline void list_splice_tail_init(struct list_head *l, struct list_head *h) {{
    list_splice_tail(l, h); INIT_LIST_HEAD(l);
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

typedef struct {{ int v; }} atomic_t;
typedef struct {{ s64 v; }} atomic64_t;
static inline int atomic_read(const atomic_t *a) {{ return a->v; }}
static inline void atomic_set(atomic_t *a, int v) {{ a->v = v; }}
static inline s64 atomic64_read(const atomic64_t *a) {{ return a->v; }}
static inline void atomic64_set(atomic64_t *a, s64 v) {{ a->v = v; }}
static inline s64 atomic64_inc_return(atomic64_t *a) {{ return ++a->v; }}

static int nv_rs_kms_open_lock, nv_rs_kms_lock, nv_rs_kms_closing_lock, nv_rs_kms_close_wq;
static int nv_rs_retained_dma_lock, nv_rs_dma_gpu_lock;
static inline void mutex_init(int *m) {{ *m = 0; }}
static inline void spin_lock_init(int *l) {{ *l = 0; }}
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0; }} while (0)
static inline void spin_unlock_irqrestore(int *l, unsigned long f) {{ (void)l; (void)f; }}
static int wake_up_calls = 0;
static inline void wake_up_all(int *w) {{ (void)w; wake_up_calls++; }}
#define NV_RS_MODESET_IRQ_FLAG_PASSIVE (1U << 31)
#define wait_event(wq, cond) do {{ (void)(wq); (void)(cond); }} while (0)
#define INIT_DELAYED_WORK(w, fn) ((void)(w), (void)(fn))
#define kms_vblank_work_fn NULL
#define kms_deferred_free_work_fn NULL
#define kms_hotplug_irq_trampoline NULL
#define kms_vblank_irq_trampoline NULL
static inline void cancel_delayed_work_sync(int *w) {{ (void)w; }}
static inline void usleep_range(unsigned long a, unsigned long b) {{ (void)a; (void)b; }}
static inline void udelay(unsigned long a) {{ (void)a; }}
static inline u32 readl(const volatile void *p) {{ (void)p; return 0; }}
static inline void writel(u32 v, volatile void *p) {{ (void)v; (void)p; }}
static inline void iounmap(void *p) {{ (void)p; }}
static inline void vunmap(void *p) {{ (void)p; }}
static inline void *kzalloc(size_t sz, int g) {{ (void)g; return calloc(1, sz); }}
static inline void kfree(void *p) {{ free(p); }}
static inline void kvfree(void *p) {{ free(p); }}

struct page {{ int ref; }};
struct sg_table {{ int mapped; }};
struct device {{ int ref; }};
#define DMA_TO_DEVICE 1
struct nv_rs_modeset_dma_buf {{ void *cpu_va; u64 dma_addr; u64 size; void *os_handle; bool retained; }};
struct nv_rs_retained_dma {{ struct nv_rs_modeset_dma_buf buf; u32 gpu_id; u32 h_client; struct list_head link; }};
struct nv_rs_modeset_dma_handle {{ u32 id; struct nv_rs_retained_dma *park; }};
{rm_free_cmd_def}
{ret_mem_def}

enum nv_rs_dma_gpu_state {{ NV_RS_DMA_GPU_SLOT_FREE = 0, NV_RS_DMA_GPU_QUIESCED, NV_RS_DMA_GPU_MAY_WRITE }};
struct nv_rs_dma_gpu_verdict {{ u32 gpu_id; enum nv_rs_dma_gpu_state state; }};
static struct nv_rs_dma_gpu_verdict nv_rs_dma_gpu[NV_RS_MODESET_QUIESCED_GPUS];
static LIST_HEAD(nv_rs_retained_dma_list);
static LIST_HEAD(nv_rs_retained_mem_list);
struct nv_rs_settled_dsc_cleanup {{
    bool active; u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
}};
static struct nv_rs_settled_dsc_cleanup nv_rs_settled_dsc_cleanups[NV_RS_KMS_MAX_GPUS];

static u32 mock_rm_free_st = 0x65U;
static int init_session_calls = 0;
static int lut_freed_calls = 0;
static int vram_freed_cnt = 0;
static int irq_reg_calls = 0;
static int irq_reg_hotplug_calls = 0;
static int irq_reg_hotplug_passive_calls = 0;
static int irq_reg_hotplug_active_calls = 0;
static int irq_reg_vblank_calls = 0;
static int close_gpu_calls = 0;
static int closing_visible_at_mem_free = 0;
static int closing_visible_at_close_gpu = 0;
static int wake_calls_at_close_gpu = -1;
static u32 sim_pci_remove_on_mem_free_gpu = 0U;
static int sim_pci_remove_found = 0;
static int dma_free_calls = 0;
static int rm_free_calls = 0;
static int deferred_retry_calls = 0;
static bool mock_blank_ok = false;

static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{
    if (b->os_handle)
        dma_free_calls++;
    memset(b, 0, sizeof(*b));
}}
static void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c) {{ (void)g;(void)c; memset(b, 0, sizeof(*b)); }}
static void nv_rs_modeset_vram_free(u32 g, u64 tok) {{ (void)g; if (tok) vram_freed_cnt++; }}
static void put_page(struct page *p) {{ if (p) p->ref--; }}
static void nv_rs_rmapi_os_release_kms_pages(u64 tok) {{ (void)tok; }}
static void dma_unmap_sgtable(struct device *d, struct sg_table *s, int dir, unsigned long a) {{ (void)d;(void)s;(void)dir;(void)a; }}
static void sg_free_table(struct sg_table *s) {{ (void)s; }}
static void put_device(struct device *d) {{ (void)d; }}
static void nv_rs_modeset_op(void *sp, void *cmd_p) {{
    struct nv_rs_rm_free_cmd *c = (struct nv_rs_rm_free_cmd *)cmd_p;
    (void)sp;
    c->status = mock_rm_free_st;
}}

{note_q_fn}
{is_q_fn}
{take_q_fn}
{stop_conf_fn}
{rec_settled_pub_fn}
{rec_settled_fn}
{has_unq_parked_fn}
{take_settled_fn}
{rel_mem_fn}
{mem_park_fn}
{reclaim_fn}
{rel_client_fn}

struct nv_rs_kms_gpu_caps {{
    u32 gpu_id, max_heads, max_sors, max_windows, generic_page_kind, page_kind_generation, sector_layout;
    u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class;
    u8 display_present;
    u64 bar0_phys, bar0_size;
}};
struct nv_rs_kms_memory {{
    u32 tag; u8 is_vidmem; u64 vram_token; u64 bar1_cookie; u64 bar1_phys;
    u64 sysmem_pin_token; struct page **pages; u32 page_count; void *kmap_addr;
}};
struct nv_rs_kms_mem_entry {{
    struct list_head link;
    struct nv_rs_kms_memory mem;
    struct nv_rs_modeset_retained_mem *park;
    struct sg_table *sysmem_dma_sgt;
    struct device *sysmem_dma_dev;
}};
struct nv_rs_kms_mode_timings {{ u32 unused; }};
struct nv_rs_kms_head_commit {{ u32 unused; }};
struct nv_rs_kms_head_state {{
    struct nv_rs_kms_device *dev;
    u32 head;
    atomic_t vblank_enabled, vblank_waiters_count;
    atomic64_t hw_vblank_seq;
    int vblank_work_lock, vblank_deliver_lock, vblank_irq_slot, vblank_work;
    struct list_head vblank_waiters;
    u32 vblank_seq, flip_seq;
    bool hw_active, hw_modeset_retry, hw_win_owned, hw_win_blanked, hw_disable_pending, hw_detach_pending;
    bool hw_ilut_armed, hw_ilut_dirty, hw_crc_disarm_pending, hw_win_latch_pending, hw_cur_latch_pending, hw_dsc_enabled;
    struct {{ u32 unused; }} hw_dsc_plan;
    u32 hw_dpy_id, hw_sor, hw_sor_proto, hw_cursor_w, hw_fb_format, hw_pending_cleanup_dpy_mask;
    u64 hw_cursor_handle_id;
    struct nv_rs_kms_mode_timings hw_mode;
    bool crc_notifier_ready; u32 crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_retained_session {{
    struct list_head link, retiring_link;
    bool retiring;
    u64 seq; u32 gpu_id, h_client;
    u32 unconfirmed_scanout_mask;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_retained_mem *exit_park;
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_device {{
    struct list_head link, closing_link;
    u64 retire_seq;
    bool retiring;
    u32 refcount, gpu_id, h_client, num_heads, fb_slot_next;
    bool rm_open, is_placeholder, rm_disp_ready, hw_channels_ready, core_ch_ready, notify_ready;
    bool hw_quiescing, hw_retired, hw_teardown_unconfirmed, pci_removed;
    int teardown_lock, conn_probe_lock;
    bool deferred_free_closing;
    u32 deferred_free_backoff_ms;
    int deferred_free_work;
    struct nv_rs_kms_memory *default_lut;
    struct nv_rs_kms_gpu_caps caps;
    void *disp_bar0; void *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, notify_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_disconnected_mask;
    u32 dsc_pending_power_off_mask, unquiesced_dpy_mask, unconfirmed_scanout_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_retained_session *session_retention;
    struct nv_rs_modeset_retained_mem *exit_park;
    int hotplug_irq_slot;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list, deferred_free_list;
    int retained_mem_lock;
    struct list_head retained_mem_list;
    int fb_slot_ida, scanout_bind_lock, commit_lock;
}};
static inline void kms_release_retained_mem_list(struct list_head *list) {{ (void)list; }}
#define READ_ONCE(x) (x)
static inline void ida_init(int *ida) {{ (void)ida; }}
static inline void ida_destroy(int *ida) {{ (void)ida; }}
static inline void mutex_destroy(int *m) {{ (void)m; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {{
    (void)d; (void)hs; (void)pre;
}}

struct nv_rs_kms_retained_dsc_cleanup {{
    bool active; u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
}};
static struct nv_rs_kms_retained_dsc_cleanup
    nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];
static LIST_HEAD(nv_rs_kms_devices);
static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_kms_retained_devices);
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_kms_retiring_sessions);
static atomic64_t nv_rs_retire_seq_gen = {{ 0 }};
static bool detach_pushbuf = false;
static bool readonly_probe = false;
static u32 virtual_heads = 2U;

static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {{ (void)r;(void)p;(void)o; rm_free_calls++; return mock_rm_free_st; }}
static u32 kms_rm_free(u32 r, u32 p, u32 o) {{ return kms_rm_free_status(r, p, o); }}
static void nv_rs_irq_stats_dump(void) {{}}
static u32 nv_rs_modeset_gsp_detach_pushbuf(u32 g, u32 c, u32 cls, u32 inst) {{ (void)g;(void)c;(void)cls;(void)inst; return 0; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{
    return d->dsc_teardown_sink_mask | d->dsc_teardown_fec_mask | d->dsc_teardown_fec_ready_mask;
}}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{
    d->dsc_teardown_sink_mask |= a; d->dsc_teardown_fec_mask |= b; d->dsc_teardown_fec_ready_mask |= c;
}}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 bit) {{ (void)d; (void)bit; return true; }}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 bit, bool on) {{ (void)d;(void)bit;(void)on; return 0; }}
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) {{ (void)d;(void)h; return false; }}
static bool kms_hw_blank_window_sync(struct nv_rs_kms_device *d, u32 h, void *w, bool cb) {{
    (void)d;(void)h;(void)w;(void)cb; return mock_blank_ok;
}}
static bool kms_hw_disarm_crc_sync(struct nv_rs_kms_device *d, u32 h, u32 hb, void *c) {{ (void)d;(void)h;(void)hb;(void)c; return true; }}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_kms_head_commit *c) {{ (void)d;(void)hb;(void)c; }}
static void kms_hw_push_core_update(struct nv_rs_kms_device *d, u32 f, u32 w) {{ (void)d;(void)f;(void)w; }}
static bool nvdisp_pb_make_room(void *ctrl, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 need) {{ (void)ctrl;(void)pb;(void)put;(void)need; return true; }}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{ (void)pb;(void)m;(void)d; *put += 8U; }}
static void nvdisp_pb_kickoff(void *ctrl, u32 put) {{ (void)ctrl; (void)put; }}
static bool nvdisp_pb_wait_idle(void *ctrl, u32 put) {{ (void)ctrl; (void)put; return true; }}
static void kms_map_disp_bar0(struct nv_rs_kms_device *d) {{ (void)d; }}
static void kms_init_default_lut(struct nv_rs_kms_device *d) {{ (void)d; }}
static int nv_rs_modeset_query_gpu_caps(u32 g, struct nv_rs_kms_gpu_caps *c) {{
    memset(c, 0, sizeof(*c)); c->gpu_id = g; c->display_present = 1; c->max_heads = 2; return 0;
}}
static bool kms_has_closing_device(u32 gpu_id);
static int nv_rs_modeset_open_gpu(u32 g, void *sp) {{ (void)g;(void)sp; return 0; }}
static void nv_rs_modeset_close_gpu(u32 g, void *sp) {{
    (void)sp;
    close_gpu_calls++;
    if (kms_has_closing_device(g))
        closing_visible_at_close_gpu++;
    wake_calls_at_close_gpu = wake_up_calls;
}}
static int nv_rs_modeset_register_irq_callback(u32 t, u32 g, u32 h, int z, unsigned long f, unsigned long a) {{
    (void)g;(void)h;(void)z;(void)f;(void)a;
    irq_reg_calls++;
    if (t == (1U | NV_RS_MODESET_IRQ_FLAG_PASSIVE)) {{
        irq_reg_hotplug_calls++;
        irq_reg_hotplug_passive_calls++;
    }} else if (t == 1U) {{
        irq_reg_hotplug_calls++;
        irq_reg_hotplug_active_calls++;
    }} else if (t == 2U) {{
        irq_reg_vblank_calls++;
    }}
    return irq_reg_calls;
}}
static void kms_init_rm_display_session(struct nv_rs_kms_device *d) {{
    init_session_calls++;
    d->h_client = 0xc1f00000U | (u32)init_session_calls;
}}
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) {{ (void)m; }}
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) {{ (void)g;(void)c; }}
static void kms_free_mem_entry_shell(struct nv_rs_kms_mem_entry *e) {{ free(e->park); free(e); }}
static void kms_dma_release(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c, bool f) {{ (void)g;(void)c;(void)f; memset(b, 0, sizeof(*b)); }}
static int kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{
    if (d && kms_has_closing_device(d->gpu_id))
        closing_visible_at_mem_free++;
    if (d && sim_pci_remove_on_mem_free_gpu != 0U && d->gpu_id == sim_pci_remove_on_mem_free_gpu) {{
        /* Simulate nv_rs_ms_cb_remove() scanning all 3 device lists concurrently while
         * kms_finish_retired_device() is between list_del_init(&target->link) and close_gpu(). */
        struct nv_rs_kms_device *scan;
        list_for_each_entry(scan, &nv_rs_kms_devices, link) {{
            if (scan->gpu_id == sim_pci_remove_on_mem_free_gpu) {{
                scan->pci_removed = true;
                sim_pci_remove_found++;
            }}
        }}
        list_for_each_entry(scan, &nv_rs_kms_closing_devices, closing_link) {{
            if (scan->gpu_id == sim_pci_remove_on_mem_free_gpu) {{
                scan->pci_removed = true;
                sim_pci_remove_found++;
            }}
        }}
        list_for_each_entry(scan, &nv_rs_kms_retained_devices, link) {{
            if (scan->gpu_id == sim_pci_remove_on_mem_free_gpu) {{
                scan->pci_removed = true;
                sim_pci_remove_found++;
            }}
        }}
        sim_pci_remove_on_mem_free_gpu = 0U;
    }}
    if (d && d->h_client != 0U && e->mem.tag == 0x200U)
        return -EBUSY;
    if (e->mem.tag == 0x107U)
        lut_freed_calls++;
    free(e->park);
    free(e);
    return 0;
}}
static void kms_retry_deferred_entries_impl(struct nv_rs_kms_device *d, bool from_worker, bool force) {{
    struct nv_rs_kms_mem_entry *e, *tmp;
    (void)from_worker; (void)force;
    deferred_retry_calls++;
    list_for_each_entry_safe(e, tmp, &d->deferred_free_list, link) {{
        list_del_init(&e->link);
        (void)kms_free_memory_entry(d, e);
    }}
}}
static bool kms_has_closing_device(u32 gpu_id) {{
    struct nv_rs_kms_device *d;
    list_for_each_entry(d, &nv_rs_kms_closing_devices, closing_link) {{
        if (d->gpu_id == gpu_id)
            return true;
    }}
    return false;
}}
static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *d, u32 dpy_id) {{
    (void)d; (void)dpy_id;
    return false;
}}
static void kms_dp_set_pending_power_off(struct nv_rs_kms_device *d, u32 dpy_id, bool bump_gen) {{
    (void)bump_gen;
    d->dsc_pending_power_off_mask |= dpy_id;
}}

{rm_conf_fn}
{needs_q_fn}
{disable_head_fn}

static void kms_stop_vblanks_and_irqs(struct nv_rs_kms_device *dev) {{
    int i;
    if (!dev->pci_removed &&
        (dev->hw_channels_ready || dev->hw_teardown_unconfirmed) &&
        dev->disp_bar0 && dev->core_pb.cpu_va) {{
        for (i = 0; i < NV_RS_KMS_MAX_HEADS; i++) {{
            if (!kms_head_needs_quiesce(&dev->heads[i]) &&
                (dev->heads[i].hw_active || dev->heads[i].hw_disable_pending))
                (void)kms_hw_disable_head(dev, (u32)i, 0x2000U, dev->disp_bar0, dev->disp_bar0);
        }}
    }}
}}

{retain_masks_fn}
{retain_pend_fn}
{rel_sess_fn}
{rel_stop_sess_fn}
{retire_sess_fn}
{has_retiring_locked_fn}
{has_retiring_fn}
{has_unq_fn}
{adopt_fn}
static void kms_retire_retained_devices(u32, bool);
static bool kms_release_stopped_retained_devices(u32);
static void kms_settle_stopped_live_devices(u32);
{open_fn}
{td_hw_fn}
{fin_dev_fn}
{rel_stop_dev_fn}
{settle_live_fn}
{retire_dev_fn}
{close_fn}
{park_dev_fn}

static struct nv_rs_kms_device *make_active_non_dsc_dev(u32 gpu_id, u32 h_client, bool with_lut, u32 extra_mem_tag) {{
    static int dummy_bar0 = 0, dummy_pb = 0;
    struct nv_rs_kms_device *d = (struct nv_rs_kms_device *)calloc(1, sizeof(*d));
    INIT_LIST_HEAD(&d->link);
    INIT_LIST_HEAD(&d->closing_link);
    INIT_LIST_HEAD(&d->mem_list);
    INIT_LIST_HEAD(&d->retained_mem_list);
    INIT_LIST_HEAD(&d->deferred_free_list);
    d->session_retention = (struct nv_rs_kms_retained_session *)calloc(1, sizeof(*d->session_retention));
    d->exit_park = (struct nv_rs_modeset_retained_mem *)calloc(1, sizeof(*d->exit_park));
    d->refcount = 1U;
    d->gpu_id = gpu_id;
    d->h_client = h_client;
    d->hw_channels_ready = true;
    d->disp_bar0 = &dummy_bar0;
    d->core_pb.cpu_va = &dummy_pb;
    d->win_ready[0] = true;
    d->win_pb[0].cpu_va = &dummy_pb;
    d->heads[0].hw_active = true;
    d->heads[0].hw_dsc_enabled = false;
    if (with_lut) {{
        struct nv_rs_kms_mem_entry *lut = (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(*lut));
        INIT_LIST_HEAD(&lut->link);
        lut->park = (struct nv_rs_modeset_retained_mem *)calloc(1, sizeof(*lut->park));
        lut->mem.tag = 0x107U;
        lut->mem.is_vidmem = 1U;
        lut->mem.vram_token = 0x555ULL;
        list_add_tail(&lut->link, &d->mem_list);
        d->default_lut = &lut->mem;
    }}
    if (extra_mem_tag != 0U) {{
        struct nv_rs_kms_mem_entry *e = (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(*e));
        INIT_LIST_HEAD(&e->link);
        e->park = (struct nv_rs_modeset_retained_mem *)calloc(1, sizeof(*e->park));
        e->mem.tag = extra_mem_tag;
        e->mem.is_vidmem = 1U;
        e->mem.vram_token = 0x666ULL;
        list_add_tail(&e->link, &d->mem_list);
    }}
    return d;
}}

int run_tests(void) {{
    struct nv_rs_kms_device *d, *reopened = NULL, *other = NULL;

    /* 1a. Non-DSC head Window blank fails -> root RM_FREE fails -> LUT + dev retained with
     * unconfirmed_scanout_mask == 1 and ALL DSC masks == 0 -> same-GPU reopen blocked (-EBUSY)
     * BEFORE kms_init_rm_display_session; unrelated GPU succeeds; confirmed retirement clears gate! */
    mock_blank_ok = false;
    mock_rm_free_st = 0x65U;
    init_session_calls = 0;
    lut_freed_calls = 0;
    d = make_active_non_dsc_dev(0x10U, 0xc1e00010U, true, 0U);
    kms_close_device(d);
    if (list_empty(&nv_rs_kms_retained_devices)) return 1;
    if (d->unconfirmed_scanout_mask != 1U || d->unquiesced_dpy_mask != 0U) return 2;
    if (lut_freed_calls != 0) return 3;

    if (kms_open_device(0x10U, &reopened) != -EBUSY || reopened != NULL) return 4;
    if (init_session_calls != 0) return 5;

    /* Unrelated GPU 0x20 opens cleanly while GPU 0x10 is blocked. */
    if (kms_open_device(0x20U, &other) != 0 || other == NULL || init_session_calls != 1) return 6;
    mock_rm_free_st = 0U;
    kms_close_device(other);
    other = NULL;

    /* Confirmed retirement on retry unblocks GPU 0x10 and frees retained LUT. */
    mock_rm_free_st = 0U;
    if (kms_open_device(0x10U, &reopened) != 0 || reopened == NULL) return 7;
    if (lut_freed_calls != 1 || !list_empty(&nv_rs_kms_retained_devices)) return 8;
    if (init_session_calls != 2) return 9;
    kms_close_device(reopened);
    reopened = NULL;

    /* 1b. Positive stop evidence (nv_rs_modeset_dma_gpu_stop_confirmed) releases retained device
     * with unconfirmed_scanout_mask even when RM_FREE still refuses, unblocking same-GPU reopen! */
    mock_blank_ok = false;
    mock_rm_free_st = 0x65U;
    init_session_calls = 0;
    lut_freed_calls = 0;
    d = make_active_non_dsc_dev(0x11U, 0xc1e00011U, true, 0U);
    kms_close_device(d);
    if (kms_open_device(0x11U, &reopened) != -EBUSY) return 10;
    nv_rs_modeset_dma_note_gpu_quiescence(0x11U, true);
    if (kms_open_device(0x11U, &reopened) != 0 || reopened == NULL) return 11;
    if (lut_freed_calls != 1 || !list_empty(&nv_rs_kms_retained_devices)) return 12;
    mock_rm_free_st = 0U;
    kms_close_device(reopened);
    reopened = NULL;

    /* 1c. No default_lut (Blackwell-style empty still_busy) -> retained_session carries
     * unconfirmed_scanout_mask, blocks same-GPU reopen, unblocks on confirmed retirement. */
    mock_blank_ok = false;
    mock_rm_free_st = 0x65U;
    init_session_calls = 0;
    d = make_active_non_dsc_dev(0x12U, 0xc1e00012U, false, 0U);
    kms_close_device(d);
    if (!list_empty(&nv_rs_kms_retained_devices) || list_empty(&nv_rs_retained_session_list)) return 13;
    if (kms_open_device(0x12U, &reopened) != -EBUSY || init_session_calls != 0) return 14;
    mock_rm_free_st = 0x57U;
    if (kms_open_device(0x12U, &reopened) != 0 || reopened == NULL) return 15;
    if (!list_empty(&nv_rs_retained_session_list) || init_session_calls != 1) return 16;
    mock_rm_free_st = 0U;
    kms_close_device(reopened);
    reopened = NULL;

    /* 1d. Cross-unload parking: retained device with ONLY unconfirmed_scanout_mask keeps
     * nv_rs_modeset_has_unquiesced_parked() armed across unload, blocking reopen after reload
     * until reclaim confirms RM_FREE or positive GPU stop. */
    mock_blank_ok = false;
    mock_rm_free_st = 0x65U;
    init_session_calls = 0;
    vram_freed_cnt = 0;
    d = make_active_non_dsc_dev(0x13U, 0xc1e00013U, true, 0U);
    kms_close_device(d);
    if (list_empty(&nv_rs_kms_retained_devices)) return 17;
    list_del_init(&d->link);
    kms_park_retained_device(d);
    if (!nv_rs_modeset_has_unquiesced_parked(0x13U) || vram_freed_cnt != 0) return 18;
    if (kms_open_device(0x13U, &reopened) != -EBUSY || init_session_calls != 0 || vram_freed_cnt != 0) return 19;
    mock_rm_free_st = 0x23U;
    if (kms_open_device(0x13U, &reopened) != 0 || reopened == NULL) return 20;
    if (nv_rs_modeset_has_unquiesced_parked(0x13U) || init_session_calls != 1 || vram_freed_cnt != 1) return 21;
    mock_rm_free_st = 0U;
    kms_close_device(reopened);
    reopened = NULL;

    /* 1e. Confirmed stopped non-DSC head (blank succeeds, hw_active=false) + unrelated busy
     * mem entry -> unconfirmed_scanout_mask == 0 -> same-GPU reopen is NOT blocked. */
    mock_blank_ok = true;
    mock_rm_free_st = 0x65U;
    init_session_calls = 0;
    d = make_active_non_dsc_dev(0x14U, 0xc1e00014U, false, 0x200U);
    kms_close_device(d);
    if (list_empty(&nv_rs_kms_retained_devices)) return 22;
    if (d->unconfirmed_scanout_mask != 0U) return 23;
    if (kms_open_device(0x14U, &reopened) != 0 || reopened == NULL || init_session_calls != 1) return 24;
    mock_rm_free_st = 0U;
    kms_close_device(reopened);
    kms_retire_retained_devices(0x14U, true);
    if (!list_empty(&nv_rs_kms_retained_devices)) return 25;

    /* 1f. Live device remaining on nv_rs_kms_devices while retiring/quiescing with an active
     * RM client (h_client != 0, even before hw_teardown_unconfirmed is set) OR with
     * hw_teardown_unconfirmed=true blocks same-GPU kms_open_device with -EBUSY without starting
     * a second RM session; unrelated GPUs remain openable, and once teardown clears h_client and
     * hw_teardown_unconfirmed, same-GPU open succeeds. */
    mock_blank_ok = true;
    mock_rm_free_st = 0x65U;
    init_session_calls = 0;
    reopened = NULL;
    d = make_active_non_dsc_dev(0x15U, 0xc1e00015U, false, 0U);
    list_add_tail(&d->link, &nv_rs_kms_devices);
    d->hw_retired = true;
    /* Mid-quiesce window: hw_retired=true, h_client!=0, hw_teardown_unconfirmed=false. */
    if (d->hw_teardown_unconfirmed || d->h_client == 0U) return 26;
    if (kms_open_device(0x15U, &reopened) != -EBUSY || reopened != NULL || init_session_calls != 0)
        return 27;
    if (kms_teardown_hw_client(d) != -EBUSY || !d->hw_teardown_unconfirmed) return 28;
    if (kms_open_device(0x15U, &reopened) != -EBUSY || reopened != NULL || init_session_calls != 0)
        return 29;
    if (kms_open_device(0x16U, &reopened) != 0 || reopened == NULL || init_session_calls != 1)
        return 30;
    mock_rm_free_st = 0U;
    kms_close_device(reopened);
    reopened = NULL;
    if (kms_teardown_hw_client(d) != 0 || d->hw_teardown_unconfirmed || d->h_client != 0U)
        return 31;
    if (kms_open_device(0x15U, &reopened) != 0 || reopened == NULL || init_session_calls != 2)
        return 32;
    list_del_init(&d->link);
    free(d->session_retention);
    d->session_retention = NULL;
    free(d->exit_park);
    d->exit_park = NULL;
    free(d);
    kms_close_device(reopened);
    reopened = NULL;

    /* 1g. PRRT_kwDOV-kH5s7GW-qa: readonly_probe=1 registers hotplug passively
     * (1U | NV_RS_MODESET_IRQ_FLAG_PASSIVE) so software NVKMS DPY_CHANGED
     * listeners wake without calling ga10x_events::arm() or touching HW IRQ
     * registers, while keeping vblank IRQ registration disabled; writable
     * !readonly_probe opens keep active hotplug (1U) + per-head vblank (2U). */
    mock_rm_free_st = 0U;
    irq_reg_calls = 0;
    irq_reg_hotplug_calls = 0;
    irq_reg_hotplug_passive_calls = 0;
    irq_reg_hotplug_active_calls = 0;
    irq_reg_vblank_calls = 0;
    readonly_probe = true;
    if (kms_open_device(0x17U, &reopened) != 0 || reopened == NULL) return 33;
    if (!reopened->rm_open || irq_reg_calls != 1 || irq_reg_hotplug_calls != 1 ||
        irq_reg_hotplug_passive_calls != 1 || irq_reg_hotplug_active_calls != 0 ||
        irq_reg_vblank_calls != 0 || reopened->hotplug_irq_slot < 0 ||
        reopened->heads[0].vblank_irq_slot != -1 || reopened->heads[1].vblank_irq_slot != -1)
        return 34;
    kms_close_device(reopened);
    reopened = NULL;

    readonly_probe = false;
    irq_reg_calls = 0;
    irq_reg_hotplug_calls = 0;
    irq_reg_hotplug_passive_calls = 0;
    irq_reg_hotplug_active_calls = 0;
    irq_reg_vblank_calls = 0;
    if (kms_open_device(0x18U, &reopened) != 0 || reopened == NULL) return 35;
    if (!reopened->rm_open || irq_reg_hotplug_calls != 1 ||
        irq_reg_hotplug_active_calls != 1 || irq_reg_hotplug_passive_calls != 0 ||
        irq_reg_vblank_calls != 2 ||
        reopened->hotplug_irq_slot < 0 || reopened->heads[0].vblank_irq_slot < 0 ||
        reopened->heads[1].vblank_irq_slot < 0)
        return 36;
    kms_close_device(reopened);
    reopened = NULL;

    /* 1h. PRRT_kwDOV-kH5s7GWOLY + PRRT_kwDOV-kH5s7GW-qd: a stopped PCI generation with a
     * live KMS device still held open by an old unplugged DRM file must not block same-GPU
     * re-probe once PCI teardown confirms firmware stop.  Preserve d's refcount and mem_list
     * ownership, migrate DSC cleanup to Gen 2 while filtering sink/FEC_READY/power_off by
     * dsc_disconnected_mask (keeping source-side GPU FEC cleanup unfiltered), clear rm_open
     * so late close of d never closes Gen 2, and keep refusing re-probe while stop is
     * unconfirmed or d->pci_removed is false. */
    {{
        static int dummy_core_h = 0, dummy_win_h = 0;
        struct nv_rs_kms_mem_entry *def_e;

        mock_blank_ok = false;
        mock_rm_free_st = 0x65U;
        init_session_calls = 0;
        dma_free_calls = 0;
        close_gpu_calls = 0;
        deferred_retry_calls = 0;
        reopened = NULL;

        d = make_active_non_dsc_dev(0x19U, 0xc1e00019U, false, 0x200U);
        d->rm_open = true;
        d->core_pb.os_handle = &dummy_core_h;
        d->win_pb[0].os_handle = &dummy_win_h;
        d->heads[0].hw_dsc_enabled = true;
        d->heads[0].hw_dpy_id = 0x2000U;
        d->heads[1].hw_dsc_enabled = true;
        d->heads[1].hw_dpy_id = 0x4000U;
        d->dsc_disconnected_mask = 0x4000U;
        d->dsc_pending_power_off_mask = 0x6000U;
        def_e = (struct nv_rs_kms_mem_entry *)calloc(1, sizeof(*def_e));
        INIT_LIST_HEAD(&def_e->link);
        def_e->mem.tag = 0x300U;
        list_add_tail(&def_e->link, &d->deferred_free_list);
        list_add_tail(&d->link, &nv_rs_kms_devices);
        d->hw_retired = true;

        /* Emergency quiesce fails root RM_FREE during unplug -> hw_teardown_unconfirmed=true. */
        if (kms_teardown_hw_client(d) != -EBUSY || !d->hw_teardown_unconfirmed || d->h_client != 0xc1e00019U)
            return 37;

        /* Unconfirmed stop (clean_err != 0) + pci_removed=true STILL refuses re-probe with -EBUSY. */
        d->pci_removed = true;
        nv_rs_modeset_dma_note_gpu_quiescence(0x19U, false);
        if (kms_open_device(0x19U, &reopened) != -EBUSY || reopened != NULL || init_session_calls != 0)
            return 38;
        if (!d->hw_teardown_unconfirmed || d->h_client != 0xc1e00019U || d->refcount != 1U ||
            !d->rm_open || list_empty(&d->mem_list) || dma_free_calls != 0)
            return 39;

        /* Confirmed stop verdict does NOT touch a non-pci_removed live device. */
        d->pci_removed = false;
        nv_rs_modeset_dma_note_gpu_quiescence(0x19U, true);
        if (kms_open_device(0x19U, &reopened) != -EBUSY || reopened != NULL || init_session_calls != 0)
            return 40;
        if (!d->hw_teardown_unconfirmed || d->h_client != 0xc1e00019U || !d->rm_open)
            return 41;

        /* Confirmed stop + pci_removed=true settles the old generation's hardware state
         * without dropping d->refcount or d->mem_list, and allows Gen 2 re-probe! */
        d->pci_removed = true;
        if (kms_open_device(0x19U, &reopened) != 0 || reopened == NULL || reopened == d ||
            init_session_calls != 1)
            return 42;
        if (d->refcount != 1U || list_empty(&d->link) || list_empty(&d->mem_list))
            return 43;
        if (d->hw_teardown_unconfirmed || d->h_client != 0U || !d->hw_retired || d->rm_open ||
            d->disp_bar0 != NULL || d->core_pb.os_handle != NULL || d->win_pb[0].os_handle != NULL ||
            d->heads[0].hw_dpy_id != 0U || d->heads[0].hw_dsc_enabled ||
            d->heads[1].hw_dpy_id != 0U || d->heads[1].hw_dsc_enabled ||
            !list_empty(&d->deferred_free_list) || dma_free_calls != 2 || deferred_retry_calls < 1)
            return 44;
        /* PRRT_kwDOV-kH5s7GW-qd: Gen 2 adopts connected 0x2000 sink/FEC_READY/power_off,
         * filters disconnected 0x4000 out of sink/FEC_READY/power_off, and preserves
         * source-side GPU FEC cleanup for both 0x2000 and 0x4000. */
        if (reopened->dsc_teardown_sink_mask != 0x2000U ||
            reopened->dsc_teardown_fec_ready_mask != 0x2000U ||
            reopened->dsc_pending_power_off_mask != 0x2000U ||
            reopened->dsc_teardown_fec_mask != 0x6000U)
            return 45;

        /* Delayed close of the old unplugged DRM file while Gen 2 is open must neither send
         * RM_FREE nor call nv_rs_modeset_close_gpu() against Gen 2, and must free d cleanly. */
        rm_free_calls = 0;
        close_gpu_calls = 0;
        kms_close_device(d);
        if (rm_free_calls != 0 || close_gpu_calls != 0 ||
            !list_empty(&nv_rs_kms_retained_devices) || !list_empty(&nv_rs_retained_session_list))
            return 46;

        /* Closing Gen 2 cleanly closes Gen 2's GPU session once. */
        mock_rm_free_st = 0U;
        kms_close_device(reopened);
        reopened = NULL;
        if (close_gpu_calls != 1)
            return 47;
    }}

    /* 1i. PRRT_kwDOV-kH5s7GW-qY: a standalone NVKMS session (no DRM device, so neither
     * hw_retired, hw_quiescing, nor hw_teardown_unconfirmed is set on removal) holding a
     * live device handle with pci_removed=true and h_client!=0 MUST block re-probe with
     * -EBUSY while firmware stop is unconfirmed, and settle cleanly BEFORE the gate once
     * firmware stop is confirmed without dropping its refcount or mem_list. */
    {{
        mock_rm_free_st = 0x65U;
        init_session_calls = 0;
        close_gpu_calls = 0;
        reopened = NULL;

        d = make_active_non_dsc_dev(0x1aU, 0xc1e0001aU, false, 0x200U);
        d->rm_open = true;
        d->pci_removed = true;
        d->hw_retired = false;
        d->hw_quiescing = false;
        d->hw_teardown_unconfirmed = false;
        list_add_tail(&d->link, &nv_rs_kms_devices);

        /* Unconfirmed stop: standalone removed live client blocks re-probe with -EBUSY! */
        nv_rs_modeset_dma_note_gpu_quiescence(0x1aU, false);
        if (kms_open_device(0x1aU, &reopened) != -EBUSY || reopened != NULL || init_session_calls != 0)
            return 48;
        if (d->h_client != 0xc1e0001aU || !d->rm_open || d->refcount != 1U || list_empty(&d->mem_list))
            return 49;

        /* Confirmed stop: kms_settle_stopped_live_devices() runs BEFORE the gate, clears
         * h_client & rm_open while preserving refcount/mem_list, allowing re-probe! */
        nv_rs_modeset_dma_note_gpu_quiescence(0x1aU, true);
        if (kms_open_device(0x1aU, &reopened) != 0 || reopened == NULL || reopened == d ||
            init_session_calls != 1)
            return 50;
        if (d->h_client != 0U || d->rm_open || !d->hw_retired || d->refcount != 1U ||
            list_empty(&d->mem_list))
            return 51;

        rm_free_calls = 0;
        close_gpu_calls = 0;
        kms_close_device(d);
        if (rm_free_calls != 0 || close_gpu_calls != 0)
            return 52;
        mock_rm_free_st = 0U;
        kms_close_device(reopened);
        reopened = NULL;
        if (close_gpu_calls != 1)
            return 53;
    }}

    /* 1j. PRRT_kwDOV-kH5s7GW-qb (Major): kms_finish_retired_device() must keep closing_link
     * published on nv_rs_kms_closing_devices through kms_free_memory_entry() and
     * nv_rs_modeset_close_gpu(), waking nv_rs_kms_close_wq only AFTER close_gpu() finishes.
     * If PCI removal runs after list_del_init(&target->link) and before close_gpu(), it
     * discovers target via closing_link, marks pci_removed=true, and prevents close_gpu()
     * from decrementing a replacement GPU's open count. */
    {{
        /* Case A: normal retained-device retirement keeps closing_link visible during
         * memory free and close_gpu(), and only wakes waiters afterwards. */
        mock_rm_free_st = 0U;
        close_gpu_calls = 0;
        closing_visible_at_mem_free = 0;
        closing_visible_at_close_gpu = 0;
        wake_up_calls = 0;
        wake_calls_at_close_gpu = -1;
        sim_pci_remove_on_mem_free_gpu = 0U;

        d = make_active_non_dsc_dev(0x1bU, 0xc1e0001bU, false, 0x200U);
        d->rm_open = true;
        d->pci_removed = false;
        d->hw_teardown_unconfirmed = true;
        list_add_tail(&d->link, &nv_rs_kms_retained_devices);

        kms_retire_retained_devices(0x1bU, true);
        if (close_gpu_calls != 1 || closing_visible_at_mem_free != 1 ||
            closing_visible_at_close_gpu != 1 || wake_calls_at_close_gpu != 0 ||
            wake_up_calls != 1 || kms_has_closing_device(0x1bU) ||
            !list_empty(&nv_rs_kms_retained_devices))
            return 54;

        /* Case B: concurrent PCI removal during kms_finish_retired_device() after
         * list_del_init(&target->link) discovers target on closing_link, sets
         * pci_removed=true, and prevents close_gpu() from running against a successor. */
        mock_rm_free_st = 0U;
        close_gpu_calls = 0;
        closing_visible_at_mem_free = 0;
        closing_visible_at_close_gpu = 0;
        wake_up_calls = 0;
        wake_calls_at_close_gpu = -1;
        sim_pci_remove_on_mem_free_gpu = 0x1cU;
        sim_pci_remove_found = 0;

        d = make_active_non_dsc_dev(0x1cU, 0xc1e0001cU, false, 0x200U);
        d->rm_open = true;
        d->pci_removed = false;
        d->hw_teardown_unconfirmed = true;
        list_add_tail(&d->link, &nv_rs_kms_retained_devices);

        kms_retire_retained_devices(0x1cU, true);
        if (sim_pci_remove_found != 1 || closing_visible_at_mem_free != 1 ||
            close_gpu_calls != 0 || wake_up_calls != 1 ||
            kms_has_closing_device(0x1cU) || !list_empty(&nv_rs_kms_retained_devices))
            return 55;
    }}

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "r3_finding1_unconfirmed_scanout.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

        # PRRT_kwDOV-kH5s7GW-qa: verify the Rust FFI side honors DISP_IRQ_FLAG_PASSIVE
        # and skips hardware IRQ arming/programming when passive is set.
        ffi_src = (ROOT / "src/nvidia/kernel/modeset_ffi.rs").read_text(encoding="utf-8")
        reg_idx = ffi_src.index("pub unsafe extern \"C\" fn nv_rs_modeset_register_irq_callback(")
        reg_end = ffi_src.index("pub unsafe extern \"C\" fn nv_rs_modeset_unregister_irq_callback(", reg_idx)
        reg_fn = ffi_src[reg_idx:reg_end]
        self.assertIn("DispIrqEventKind::decode_register_kind(kind)", reg_fn)
        self.assertIn("if !passive && matches!(ev, DispIrqEventKind::Hotplug | DispIrqEventKind::Vblank)", reg_fn)

    def test_pr1241_r3_finding2_readonly_probe_skips_core_detach_compiled_c(self):
        """PR #1241 R3 Finding 2: Final close gates Core pushbuf detach on core_ch_ready so
        readonly_probe=1 (and failed Core alloc) never sends INTERNAL_DISPLAY_CHANNEL_PUSHBUFFER
        for an unallocated Core channel, while still detaching Core when alloc succeeded even if
        init did not complete, and preserving Window/Cursor per-channel checks."""
        ms = MODESET_C.read_text(encoding="utf-8")
        close_fn = extract_function(ms, "static void kms_close_device(")
        defines = "\n".join(
            line for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_CHANNEL_STRIDE")
            or line.startswith("#define NV_KMS_H_")
        )

        harness = f"""
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
#define __iomem
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define NV_RS_KMS_MAX_HEADS 4
#define pr_info(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn_ratelimited(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)

{defines}

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD_INIT(name) {{ &(name), &(name) }}
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}}
static inline void list_splice_init(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->next;
        f->prev = h; h->next = f; la->next = at; at->prev = la; INIT_LIST_HEAD(l);
    }}
}}
static inline void list_splice_tail(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->prev;
        f->prev = at; at->next = f; la->next = h; h->prev = la;
    }}
}}
static inline void list_splice_tail_init(struct list_head *l, struct list_head *h) {{
    list_splice_tail(l, h); INIT_LIST_HEAD(l);
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

typedef struct {{ int v; }} atomic_t;
typedef struct {{ s64 v; }} atomic64_t;
static inline int atomic_read(const atomic_t *a) {{ return a->v; }}
static inline s64 atomic64_read(const atomic64_t *a) {{ return a->v; }}
static inline s64 atomic64_inc_return(atomic64_t *a) {{ return ++a->v; }}

static int nv_rs_kms_open_lock, nv_rs_kms_lock, nv_rs_kms_closing_lock, nv_rs_kms_close_wq;
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0; }} while (0)
static inline void spin_unlock_irqrestore(int *l, unsigned long f) {{ (void)l; (void)f; }}
static inline void wake_up_all(int *w) {{ (void)w; }}
static inline void cancel_delayed_work_sync(int *w) {{ (void)w; }}
static inline void usleep_range(unsigned long a, unsigned long b) {{ (void)a; (void)b; }}
static inline void udelay(unsigned long a) {{ (void)a; }}
static inline u32 readl(const volatile void *p) {{ (void)p; return 0; }}
static inline void writel(u32 v, volatile void *p) {{ (void)v; (void)p; }}
static inline void iounmap(void *p) {{ (void)p; }}
static inline void kfree(void *p) {{ free(p); }}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; void *os_handle; }};
struct nv_rs_kms_memory {{ u32 tag; }};
struct nv_rs_kms_mem_entry {{ struct list_head link; struct nv_rs_kms_memory mem; }};
struct nv_rs_kms_head_state {{
    atomic_t vblank_enabled; atomic64_t hw_vblank_seq;
    u32 vblank_seq, flip_seq;
    bool hw_active, hw_disable_pending, hw_detach_pending, hw_dsc_enabled;
    u32 hw_dpy_id;
    bool crc_notifier_ready; u32 crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_retained_session {{
    struct list_head link, retiring_link;
    u64 seq; u32 gpu_id, h_client;
    u32 unconfirmed_scanout_mask;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    void *exit_park;
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_device {{
    struct list_head link, closing_link;
    u64 retire_seq;
    u32 refcount, gpu_id, h_client;
    bool rm_open, rm_disp_ready, hw_channels_ready, core_ch_ready;
    bool hw_quiescing, hw_teardown_unconfirmed, pci_removed;
    int teardown_lock;
    bool deferred_free_closing;
    int deferred_free_work;
    struct nv_rs_kms_memory *default_lut;
    struct {{ u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class; }} caps;
    void *disp_bar0; void *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, notify_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_pending_power_off_mask, unquiesced_dpy_mask, unconfirmed_scanout_mask;
    struct nv_rs_kms_retained_session *session_retention;
    void *exit_park;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list, deferred_free_list;
    int retained_mem_lock;
    struct list_head retained_mem_list;
    int fb_slot_ida, scanout_bind_lock, commit_lock;
}};
static inline void kms_release_retained_mem_list(struct list_head *list) {{ (void)list; }}
static inline void ida_destroy(int *ida) {{ (void)ida; }}
static inline void mutex_destroy(int *m) {{ (void)m; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {{
    (void)d; (void)hs; (void)pre;
}}

static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_kms_retained_devices);
static LIST_HEAD(nv_rs_retained_session_list);
static atomic64_t nv_rs_retire_seq_gen = {{ 0 }};
static bool detach_pushbuf = true;
static bool readonly_probe = false;

static int detach_core_calls, detach_win_mask, detach_cur_mask;
static int free_core_calls, free_win_mask, free_cur_mask;

static void kms_stop_vblanks_and_irqs(struct nv_rs_kms_device *d) {{ (void)d; }}
static void nv_rs_irq_stats_dump(void) {{}}
static u32 nv_rs_modeset_gsp_detach_pushbuf(u32 g, u32 c, u32 cls, u32 inst) {{
    (void)g; (void)c;
    if (cls == 0xc67dU) detach_core_calls++;
    else if (cls == 0xc67eU) detach_win_mask |= (1 << inst);
    else if (cls == 0xc67aU) detach_cur_mask |= (1 << inst);
    return 0U;
}}
static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {{
    (void)r; (void)p;
    if (o == NV_KMS_H_CORE_CH) free_core_calls++;
    else if (o >= NV_KMS_H_WIN_CH_BASE && o < NV_KMS_H_WIN_CH_BASE + NV_RS_KMS_MAX_HEADS)
        free_win_mask |= (1 << (o - NV_KMS_H_WIN_CH_BASE));
    else if (o >= NV_KMS_H_CURSOR_CH_BASE && o < NV_KMS_H_CURSOR_CH_BASE + NV_RS_KMS_MAX_HEADS)
        free_cur_mask |= (1 << (o - NV_KMS_H_CURSOR_CH_BASE));
    return 0U;
}}
static bool kms_rm_free_status_confirmed(u32 st) {{ return st == 0U || st == 0x57U || st == 0x23U; }}
static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *h) {{ (void)h; return false; }}
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) {{ (void)d;(void)h; return true; }}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {{ (void)d; return 0U; }}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{ (void)d;(void)a;(void)b;(void)c; }}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 bit) {{ (void)d;(void)bit; return true; }}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 bit, bool on) {{ (void)d;(void)bit;(void)on; return 0; }}
static void kms_dp_retain_pending_cleanups(struct nv_rs_kms_device *d, u32 m) {{ (void)d;(void)m; }}
static void kms_retire_retained_sessions(u32 g, bool f) {{ (void)g;(void)f; }}
static void kms_retire_retained_devices(u32 g, bool f) {{ (void)g;(void)f; }}
static void nv_rs_modeset_close_gpu(u32 g, void *sp) {{ (void)g;(void)sp; }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{ memset(b, 0, sizeof(*b)); }}
static void kms_dma_release(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c, bool f) {{ (void)g;(void)c;(void)f; memset(b, 0, sizeof(*b)); }}
static int kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{ (void)d; free(e); return 0; }}

{close_fn}

static struct nv_rs_kms_device *make_dev(bool core_ready, bool hw_ready, bool win0, bool cur1) {{
    struct nv_rs_kms_device *d = (struct nv_rs_kms_device *)calloc(1, sizeof(*d));
    INIT_LIST_HEAD(&d->link);
    INIT_LIST_HEAD(&d->closing_link);
    INIT_LIST_HEAD(&d->mem_list);
    INIT_LIST_HEAD(&d->retained_mem_list);
    INIT_LIST_HEAD(&d->deferred_free_list);
    d->refcount = 1U;
    d->gpu_id = 0x42U;
    d->h_client = 0xc1e00042U;
    d->rm_disp_ready = true;
    d->core_ch_ready = core_ready;
    d->hw_channels_ready = hw_ready;
    d->win_ready[0] = win0;
    d->cursor_ready[1] = cur1;
    d->caps.core_channel_class = 0xc67dU;
    d->caps.window_channel_class = 0xc67eU;
    d->caps.cursor_channel_class = 0xc67aU;
    return d;
}}

int run_tests(void) {{
    /* 2a. readonly_probe=1: rm_disp_ready=true, core_ch_ready=false -> ZERO Core/Win/Cursor detach! */
    readonly_probe = true;
    detach_core_calls = detach_win_mask = detach_cur_mask = 0;
    free_core_calls = free_win_mask = free_cur_mask = 0;
    kms_close_device(make_dev(false, false, false, false));
    if (detach_core_calls != 0 || detach_win_mask != 0 || detach_cur_mask != 0) return 1;
    if (free_core_calls != 0 || free_win_mask != 0 || free_cur_mask != 0) return 2;

    /* 2b. Core alloc succeeded (core_ch_ready=true) even though init failed (hw_channels_ready=false)
     * + Window 0 + Cursor 1 allocated -> Core, Window 0, Cursor 1 ALL detached and freed! */
    readonly_probe = false;
    detach_core_calls = detach_win_mask = detach_cur_mask = 0;
    free_core_calls = free_win_mask = free_cur_mask = 0;
    kms_close_device(make_dev(true, false, true, true));
    if (detach_core_calls != 1 || detach_win_mask != 1 || detach_cur_mask != 2) return 3;
    if (free_core_calls != 1 || free_win_mask != 1 || free_cur_mask != 2) return 4;

    /* 2c. Writable session where Core alloc failed (core_ch_ready=false) -> NO Core detach/free. */
    readonly_probe = false;
    detach_core_calls = detach_win_mask = detach_cur_mask = 0;
    free_core_calls = free_win_mask = free_cur_mask = 0;
    kms_close_device(make_dev(false, false, false, false));
    if (detach_core_calls != 0 || free_core_calls != 0) return 5;

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "r3_finding2_core_detach.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)

    def test_pr1241_r3_finding3_readonly_probe_preserves_inherited_dsc_cleanup_compiled_c(self):
        """PR #1241 R3 Finding 3: readonly_probe=1 skips all DPCD/FEC/DPMS-off hardware mutations
        for inherited DSC cleanup masks, does not mark skipped cleanup complete, and preserves all
        pending masks for a subsequent writable session."""
        ms = MODESET_C.read_text(encoding="utf-8")
        exp = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text(encoding="utf-8")

        retain_masks_fn = extract_function(ms, "static void kms_dp_retain_masks_locked(")
        retain_pend_fn = extract_function(ms, "static void kms_dp_retain_pending_cleanups(")
        adopt_fn = extract_function(ms, "static void kms_dp_adopt_retained_cleanups_locked(")
        pending_dsc_fn = "\n".join(
            [
                extract_function(ms, "static u32 kms_dp_pending_dsc_mask_locked(const struct nv_rs_kms_device *dev)\n{"),
                extract_function(ms, "static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev)\n{"),
            ]
        )
        teardown_dsc_fn = extract_function(ms, "static bool kms_dp_teardown_dsc_gsp(")
        set_pwr_fn = extract_function(ms, "static int kms_set_monitor_power_gsp(")
        close_fn = extract_function(ms, "static void kms_close_device(")
        rec_settled_pub_fn = extract_function(exp, "void nv_rs_modeset_record_settled_cleanups(")
        take_settled_fn = extract_function(exp, "void nv_rs_modeset_take_settled_cleanups(")

        defines = "\n".join(
            line for line in ms.splitlines()
            if line.startswith("#define NVDISP_")
            or line.startswith("#define NV_UDISP_CHANNEL_STRIDE")
            or line.startswith("#define NV_KMS_H_")
            or line.startswith("#define NV0073_CMD_SPECIFIC_SET_MONITOR_POWER")
        )

        harness = f"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int64_t s64;
#define __iomem
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define NV_RS_KMS_MAX_GPUS 32
#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_RETAINED_DSC 8
#define pr_info(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)
#define pr_warn_ratelimited(...) do {{ if (0) (void)printf(__VA_ARGS__); }} while (0)

{defines}

struct list_head {{ struct list_head *next, *prev; }};
#define LIST_HEAD_INIT(name) {{ &(name), &(name) }}
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) {{ l->next = l; l->prev = l; }}
static inline bool list_empty(const struct list_head *h) {{ return h->next == h; }}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {{
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}}
static inline void list_del_init(struct list_head *e) {{
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}}
static inline void list_splice_init(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->next;
        f->prev = h; h->next = f; la->next = at; at->prev = la; INIT_LIST_HEAD(l);
    }}
}}
static inline void list_splice_tail(struct list_head *l, struct list_head *h) {{
    if (!list_empty(l)) {{
        struct list_head *f = l->next, *la = l->prev, *at = h->prev;
        f->prev = at; at->next = f; la->next = h; h->prev = la;
    }}
}}
static inline void list_splice_tail_init(struct list_head *l, struct list_head *h) {{
    list_splice_tail(l, h); INIT_LIST_HEAD(l);
}}
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
#define list_next_entry(pos, member) list_entry((pos)->member.next, typeof(*(pos)), member)
#define list_for_each_entry(pos, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member); \\
         &pos->member != (head); \\
         pos = list_next_entry(pos, member))
#define list_for_each_entry_safe(pos, n, head, member) \\
    for (pos = list_first_entry(head, typeof(*(pos)), member), \\
         n = list_next_entry(pos, member); \\
         &pos->member != (head); \\
         pos = n, n = list_next_entry(n, member))

typedef struct {{ int v; }} atomic_t;
typedef struct {{ s64 v; }} atomic64_t;
static inline int atomic_read(const atomic_t *a) {{ return a->v; }}
static inline s64 atomic64_read(const atomic64_t *a) {{ return a->v; }}
static inline s64 atomic64_inc_return(atomic64_t *a) {{ return ++a->v; }}

static int nv_rs_kms_open_lock, nv_rs_kms_lock, nv_rs_kms_closing_lock, nv_rs_kms_close_wq;
static int nv_rs_retained_dma_lock;
static inline void mutex_lock(int *m) {{ (void)m; }}
static inline void mutex_unlock(int *m) {{ (void)m; }}
#define spin_lock_irqsave(l, f) do {{ (void)(l); (f) = 0; }} while (0)
static inline void spin_unlock_irqrestore(int *l, unsigned long f) {{ (void)l; (void)f; }}
static inline void wake_up_all(int *w) {{ (void)w; }}
static inline void cancel_delayed_work_sync(int *w) {{ (void)w; }}
static inline void usleep_range(unsigned long a, unsigned long b) {{ (void)a; (void)b; }}
static inline void udelay(unsigned long a) {{ (void)a; }}
static inline u32 readl(const volatile void *p) {{ (void)p; return 0; }}
static inline void writel(u32 v, volatile void *p) {{ (void)v; (void)p; }}
static inline void iounmap(void *p) {{ (void)p; }}
static inline void kfree(void *p) {{ free(p); }}

struct nv_rs_settled_dsc_cleanup {{
    bool active; u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
}};
static struct nv_rs_settled_dsc_cleanup nv_rs_settled_dsc_cleanups[NV_RS_KMS_MAX_GPUS];

{rec_settled_pub_fn}
{take_settled_fn}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; void *os_handle; }};
struct nv_rs_kms_memory {{ u32 tag; }};
struct nv_rs_kms_mem_entry {{ struct list_head link; struct nv_rs_kms_memory mem; }};
struct nv_rs_kms_head_state {{
    atomic_t vblank_enabled; atomic64_t hw_vblank_seq;
    u32 vblank_seq, flip_seq;
    bool hw_active, hw_disable_pending, hw_detach_pending, hw_dsc_enabled;
    u32 hw_dpy_id, hw_pending_cleanup_dpy_mask;
    bool crc_notifier_ready; u32 crc_notifier_ctxdma;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_retained_session {{
    struct list_head link, retiring_link;
    u64 seq; u32 gpu_id, h_client;
    u32 unconfirmed_scanout_mask;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    void *exit_park;
    struct list_head retained_mem_list;
}};
struct nv_rs_kms_device {{
    struct list_head link, closing_link;
    u64 retire_seq;
    u32 refcount, gpu_id, h_client;
    bool rm_open, rm_disp_ready, hw_channels_ready, core_ch_ready;
    bool hw_quiescing, hw_retired, hw_teardown_unconfirmed, pci_removed;
    int teardown_lock;
    bool deferred_free_closing;
    int deferred_free_work;
    struct nv_rs_kms_memory *default_lut;
    struct {{ u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class; }} caps;
    void *disp_bar0; void *disp_fe;
    struct nv_rs_modeset_dma_buf core_pb, notify_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS], cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_pending_power_off_mask, unquiesced_dpy_mask, unconfirmed_scanout_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_retained_session *session_retention;
    void *exit_park;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list, deferred_free_list;
    int retained_mem_lock;
    struct list_head retained_mem_list;
    int fb_slot_ida, scanout_bind_lock, commit_lock;
}};
static inline void kms_release_retained_mem_list(struct list_head *list) {{ (void)list; }}
static inline void ida_destroy(int *ida) {{ (void)ida; }}
static inline void mutex_destroy(int *m) {{ (void)m; }}
static void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool pre) {{
    (void)d; (void)hs; (void)pre;
}}

struct nv_rs_kms_retained_dsc_cleanup {{
    bool active; u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
}};
static struct nv_rs_kms_retained_dsc_cleanup
    nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];
static LIST_HEAD(nv_rs_kms_devices);
static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_kms_retained_devices);
static LIST_HEAD(nv_rs_retained_session_list);
static atomic64_t nv_rs_retire_seq_gen = {{ 0 }};
static bool detach_pushbuf = true;
static bool readonly_probe = false;

static int sink_dsc_calls, fec_cfg_calls, fec_ready_calls, dpms_rm_calls;

static bool kms_dp_set_sink_dsc_enable_gsp(struct nv_rs_kms_device *d, u32 dpy, bool en) {{
    (void)d; (void)dpy; (void)en; sink_dsc_calls++; return true;
}}
static bool kms_dp_configure_fec_gsp(struct nv_rs_kms_device *d, u32 dpy, bool en) {{
    (void)d; (void)dpy; (void)en; fec_cfg_calls++; return true;
}}
static bool kms_dp_clear_sink_fec_ready_gsp(struct nv_rs_kms_device *d, u32 dpy) {{
    (void)d; (void)dpy; fec_ready_calls++; return true;
}}
static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *p, u32 sz) {{
    (void)hc; (void)ho; (void)p; (void)sz;
    if (cmd == NV0073_CMD_SPECIFIC_SET_MONITOR_POWER) dpms_rm_calls++;
    return 0U;
}}
static void kms_stop_vblanks_and_irqs(struct nv_rs_kms_device *d) {{ (void)d; }}
static void nv_rs_irq_stats_dump(void) {{}}
static u32 nv_rs_modeset_gsp_detach_pushbuf(u32 g, u32 c, u32 cls, u32 inst) {{ (void)g;(void)c;(void)cls;(void)inst; return 0U; }}
static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {{ (void)r;(void)p;(void)o; return 0U; }}
static bool kms_rm_free_status_confirmed(u32 st) {{ return st == 0U || st == 0x57U || st == 0x23U; }}
static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *h) {{ (void)h; return false; }}
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) {{ (void)d;(void)h; return true; }}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {{
    d->dsc_teardown_sink_mask |= a; d->dsc_teardown_fec_mask |= b; d->dsc_teardown_fec_ready_mask |= c;
}}
static void kms_retire_retained_sessions(u32 g, bool f) {{ (void)g;(void)f; }}
static void kms_retire_retained_devices(u32 g, bool f) {{ (void)g;(void)f; }}
static void nv_rs_modeset_close_gpu(u32 g, void *sp) {{ (void)g;(void)sp; }}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {{ memset(b, 0, sizeof(*b)); }}
static void kms_dma_release(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c, bool f) {{ (void)g;(void)c;(void)f; memset(b, 0, sizeof(*b)); }}
static int kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {{ (void)d; free(e); return 0; }}

{retain_masks_fn}
{retain_pend_fn}
{adopt_fn}
{pending_dsc_fn}
{teardown_dsc_fn}
{set_pwr_fn}
{close_fn}

static struct nv_rs_kms_device *make_dev(u32 gpu_id) {{
    struct nv_rs_kms_device *d = (struct nv_rs_kms_device *)calloc(1, sizeof(*d));
    INIT_LIST_HEAD(&d->link);
    INIT_LIST_HEAD(&d->closing_link);
    INIT_LIST_HEAD(&d->mem_list);
    INIT_LIST_HEAD(&d->retained_mem_list);
    INIT_LIST_HEAD(&d->deferred_free_list);
    d->refcount = 1U;
    d->gpu_id = gpu_id;
    d->h_client = 0xc1e00099U;
    d->rm_disp_ready = true;
    return d;
}}

int run_tests(void) {{
    struct nv_rs_kms_device *d;

    /* 3a. Settled DSC/FEC/power-off masks survive a readonly_probe=1 open+close untouched
     * with ZERO DPCD/FEC/DPMS-off hardware mutations! */
    nv_rs_modeset_record_settled_cleanups(0x50U, 0x2000U, 0x2000U, 0x2000U, 0x2000U);
    readonly_probe = true;
    sink_dsc_calls = fec_cfg_calls = fec_ready_calls = dpms_rm_calls = 0;
    d = make_dev(0x50U);
    kms_dp_adopt_retained_cleanups_locked(d);
    if ((d->dsc_teardown_sink_mask | d->dsc_teardown_fec_mask |
         d->dsc_teardown_fec_ready_mask | d->dsc_pending_power_off_mask) != 0U)
        return 1;
    kms_close_device(d);
    if (sink_dsc_calls != 0 || fec_cfg_calls != 0 || fec_ready_calls != 0 || dpms_rm_calls != 0)
        return 2;

    /* 3b. Even if a readonly_probe device already holds pending DSC/FEC/power-off masks,
     * kms_dp_teardown_dsc_gsp returns false (not complete!), skips all mutations, preserves
     * all masks, and kms_close_device retains them into nv_rs_retained_dsc_cleanups[]! */
    readonly_probe = true;
    d = make_dev(0x51U);
    d->dsc_teardown_sink_mask = 0x1000U;
    d->dsc_teardown_fec_mask = 0x1000U;
    d->dsc_teardown_fec_ready_mask = 0x1000U;
    d->dsc_pending_power_off_mask = 0x1000U;
    if (kms_dp_teardown_dsc_gsp(d, 0x1000U)) return 3;
    if (sink_dsc_calls != 0 || fec_cfg_calls != 0 || fec_ready_calls != 0) return 4;
    if (d->dsc_teardown_sink_mask != 0x1000U || d->dsc_teardown_fec_mask != 0x1000U ||
        d->dsc_teardown_fec_ready_mask != 0x1000U)
        return 5;
    kms_close_device(d);
    if (sink_dsc_calls != 0 || fec_cfg_calls != 0 || fec_ready_calls != 0 || dpms_rm_calls != 0)
        return 6;
    if (!nv_rs_retained_dsc_cleanups[0].active ||
        nv_rs_retained_dsc_cleanups[0].gpu_id != 0x51U ||
        nv_rs_retained_dsc_cleanups[0].sink_mask != 0x1000U ||
        nv_rs_retained_dsc_cleanups[0].fec_mask != 0x1000U ||
        nv_rs_retained_dsc_cleanups[0].fec_ready_mask != 0x1000U ||
        nv_rs_retained_dsc_cleanups[0].power_off_mask != 0x1000U)
        return 7;

    /* 3c. Subsequent writable session (readonly_probe=false) adopts BOTH GPU 0x50 (still in core)
     * and GPU 0x51 (retained in module table) and runs full DSC/FEC/DPMS-off cleanup on close! */
    readonly_probe = false;
    d = make_dev(0x50U);
    kms_dp_adopt_retained_cleanups_locked(d);
    if (d->dsc_teardown_sink_mask != 0x2000U || d->dsc_teardown_fec_mask != 0x2000U ||
        d->dsc_teardown_fec_ready_mask != 0x2000U || d->dsc_pending_power_off_mask != 0x2000U)
        return 8;
    kms_close_device(d);
    if (sink_dsc_calls != 1 || fec_cfg_calls != 1 || fec_ready_calls != 1 || dpms_rm_calls != 1)
        return 9;

    d = make_dev(0x51U);
    kms_dp_adopt_retained_cleanups_locked(d);
    if (d->dsc_teardown_sink_mask != 0x1000U || d->dsc_teardown_fec_mask != 0x1000U ||
        d->dsc_teardown_fec_ready_mask != 0x1000U || d->dsc_pending_power_off_mask != 0x1000U)
        return 10;
    kms_close_device(d);
    if (sink_dsc_calls != 2 || fec_cfg_calls != 2 || fec_ready_calls != 2 || dpms_rm_calls != 2)
        return 11;

    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / "r3_finding3_readonly_dsc.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            self.assertEqual(lib.run_tests(), 0)


    def _build_and_run(self, harness: str, name: str) -> int:
        with tempfile.TemporaryDirectory() as tmp:
            so_path = Path(tmp) / f"{name}.so"
            subprocess.run(
                ["cc", "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(so_path)],
                input=harness,
                text=True,
                check=True,
            )
            lib = ctypes.CDLL(str(so_path))
            lib.run_tests.restype = ctypes.c_int
            return lib.run_tests()

    def test_pr1241_r4_readonly_probe_suppresses_channel_alloc_warnings_compiled_c(self):
        """PRRT_kwDOV-kH5s7GVpCW: readonly_probe=1 skips Core/Window allocation without logging
        "core push buffer DMA alloc failed" or per-Window "not allocated"; writable sessions keep
        both diagnostics. Compiles the real allocation gate and diagnostic tail of
        kms_init_rm_display_session with the allocation body elided."""
        ms = MODESET_C.read_text(encoding="utf-8")
        # The KMS_MARK macro inside the body ends a line with "}", so slice up to its #undef.
        init_start = ms.index("static void kms_init_rm_display_session(")
        init_fn = ms[init_start:ms.index("#undef KMS_MARK\n}", init_start)]
        gate_start = init_fn.index("\t/* Allocate DMA-coherent Core + per-head Window")
        gate_end = init_fn.index("&dev->core_pb) == 0) {\n", gate_start) + len("&dev->core_pb) == 0) {\n")
        core_warn = init_fn.index('pr_warn("nvidia_rs_modeset: core push buffer DMA alloc failed')
        tail_start = init_fn.rindex("\n\t} else if (", gate_end, core_warn) + 1
        tail_end = init_fn.index("\tdev->rm_disp_ready = true;", tail_start)
        gate = init_fn[gate_start:gate_end]
        tail = init_fn[tail_start:tail_end]

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

typedef uint32_t u32;
#define NV_RS_KMS_MAX_HEADS 4
#define NVDISP_PB_RING_BYTES 0x1000U
struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
struct nv_rs_kms_device {{
    u32 gpu_id;
    struct {{ bool display_present; u32 core_channel_class, window_channel_class; }} caps;
    struct nv_rs_modeset_dma_buf core_pb;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
}};
static bool readonly_probe;
static int dma_alloc_rc, dma_alloc_calls, body_runs, core_dma_warns, win_warns, other_warns;
static bool body_win_ready[NV_RS_KMS_MAX_HEADS];
static int nv_rs_modeset_dma_alloc(u32 gpu, u32 size, struct nv_rs_modeset_dma_buf *b) {{
    (void)gpu; (void)size; (void)b; dma_alloc_calls++; return dma_alloc_rc;
}}
static void record_warn(const char *fmt) {{
    if (strstr(fmt, "core push buffer DMA alloc failed")) core_dma_warns++;
    else if (strstr(fmt, "not allocated")) win_warns++;
    else other_warns++;
}}
#define pr_warn(fmt, ...) record_warn(fmt)

static void run_init_tail(struct nv_rs_kms_device *dev, u32 head_count) {{
    u32 h;

{gate}
\t\tbody_runs++;
\t\tfor (h = 0; h < NV_RS_KMS_MAX_HEADS; h++)
\t\t\tdev->win_ready[h] = body_win_ready[h];
{tail}}}

static void reset(struct nv_rs_kms_device *dev, bool ro, int rc) {{
    memset(dev, 0, sizeof(*dev));
    dev->caps.display_present = true;
    dev->caps.core_channel_class = 0xc77dU;
    dev->caps.window_channel_class = 0xc67eU;
    readonly_probe = ro;
    dma_alloc_rc = rc;
    dma_alloc_calls = body_runs = core_dma_warns = win_warns = other_warns = 0;
    memset(body_win_ready, 0, sizeof(body_win_ready));
}}

int run_tests(void) {{
    struct nv_rs_kms_device dev;

    /* 1. readonly_probe=1, valid classes: no DMA alloc, no channel body, no warnings. */
    reset(&dev, true, 0);
    run_init_tail(&dev, 4U);
    if (dma_alloc_calls != 0 || body_runs != 0) return 1;
    if (core_dma_warns != 0 || win_warns != 0 || other_warns != 0) return 2;

    /* 2. Writable session whose Core push buffer DMA alloc fails keeps both warnings. */
    reset(&dev, false, -12);
    run_init_tail(&dev, 4U);
    if (dma_alloc_calls != 1 || body_runs != 0) return 3;
    if (core_dma_warns != 1 || win_warns != 4 || other_warns != 0) return 4;

    /* 3. Writable session with every Window allocated logs nothing. */
    reset(&dev, false, 0);
    body_win_ready[0] = body_win_ready[1] = true;
    run_init_tail(&dev, 2U);
    if (body_runs != 1 || core_dma_warns != 0 || win_warns != 0) return 5;

    /* 4. Writable session with one Window missing still reports that Window. */
    reset(&dev, false, 0);
    body_win_ready[0] = true;
    run_init_tail(&dev, 2U);
    if (body_runs != 1 || core_dma_warns != 0 || win_warns != 1) return 6;

    /* 5. Writable session on a GPU without display classes: no Core DMA warning,
     * Window diagnostic unchanged from before. */
    reset(&dev, false, 0);
    dev.caps.window_channel_class = 0U;
    run_init_tail(&dev, 1U);
    if (dma_alloc_calls != 0 || core_dma_warns != 0 || win_warns != 1) return 7;
    return 0;
}}
"""
        self.assertEqual(self._build_and_run(harness, "r4_readonly_warn"), 0)

    def test_pr1241_r4_dmabuf_gem_free_abandons_kms_memory_compiled_c(self):
        """PRRT_kwDOV-kH5s7GVpCd: the imported DMA-BUF GEM destructor hands its kms_mem to
        abandon_memory (deferred retry on a refused RM_FREE) like the native-GEM branch, while
        the PRIME framebuffer release keeps the caller-owned free_memory."""
        drm = DRM_C.read_text(encoding="utf-8")
        kind_start = drm.index("enum nv_rs_gem_kind {")
        kind_enum = drm[kind_start:drm.index("};", kind_start) + 2]
        abandon_fn = extract_function(drm, "static void nv_rs_abandon_kms_mem(")
        free_fn = extract_function(drm, "static void nv_rs_gem_free_object(")
        prime_fn = extract_function(drm, "static void nv_rs_release_prime_fb(")
        self.assertIn("rc = nv_kms.free_memory(nv_dev->kms_dev, nv_fb->prime_kms_mem);", prime_fn)

        harness = f"""
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>

#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define DMA_TO_DEVICE 1
struct device {{ int d; }};
struct pci_dev {{ struct device dev; }};
struct drm_device {{ int refs; }};
struct drm_gem_object {{ struct drm_device *dev; }};
struct sg_table {{ int n; }};
struct page;
struct mm_struct {{ long pinned_vm; }};
struct mutex {{ int m; }};
struct nv_rs_kms_device {{ int d; }};
struct nv_rs_kms_memory {{ int id; }};
struct nv_rs_kms_semsurf {{ int s; }};
struct nv_rs_drm_device {{ struct nv_rs_kms_device *kms_dev; struct pci_dev *pdev; }};
{kind_enum}
struct nv_rs_gem_object {{
    struct drm_gem_object base;
    struct nv_rs_drm_device *nv_dev;
    int kind;
    struct nv_rs_kms_memory *kms_mem;
    struct page **user_pages;
    unsigned long user_pages_count;
    struct mm_struct *pinned_mm;
    struct sg_table *import_sgt;
    struct sg_table *fbdev_sgt;
    struct nv_rs_kms_semsurf *semsurf;
    struct mutex fence_signal_mutex;
    struct mutex fence_ctx_lifecycle_lock;
}};
static struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *o) {{
    return container_of(o, struct nv_rs_gem_object, base);
}}
static int free_calls, abandon_calls, prime_destroy_calls, released;
static struct nv_rs_kms_memory *last_mem;
static int kms_free(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{
    (void)d; free_calls++; last_mem = m; return -16; /* RM_FREE refused */
}}
static void kms_abandon(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) {{
    (void)d; abandon_calls++; last_mem = m;
}}
static void kms_semsurf_destroy(struct nv_rs_kms_device *d, struct nv_rs_kms_semsurf *s) {{ (void)d; (void)s; }}
static struct {{
    int (*free_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
    void (*abandon_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
    void (*semsurf_destroy)(struct nv_rs_kms_device *, struct nv_rs_kms_semsurf *);
}} nv_kms;
static void dma_unmap_sgtable(struct device *d, struct sg_table *s, int dir, int a) {{ (void)d; (void)s; (void)dir; (void)a; }}
static void sg_free_table(struct sg_table *s) {{ (void)s; }}
static void kfree(void *p) {{ free(p); }}
static void kvfree(void *p) {{ free(p); }}
static void unpin_user_pages(struct page **p, unsigned long n) {{ (void)p; (void)n; }}
static void atomic64_sub(unsigned long n, long *v) {{ *v -= (long)n; }}
static void mmdrop(struct mm_struct *mm) {{ (void)mm; }}
static void drm_prime_gem_destroy(struct drm_gem_object *o, struct sg_table *s) {{ (void)o; (void)s; prime_destroy_calls++; }}
static void mutex_destroy(struct mutex *m) {{ (void)m; }}
static void nv_rs_gem_detach_bar1_revoker(struct nv_rs_gem_object *g) {{ (void)g; }}
static void nv_rs_prime_fence_unmap_bar1(struct nv_rs_gem_object *g) {{ (void)g; }}
static void drm_gem_object_release(struct drm_gem_object *o) {{ (void)o; released++; }}
static void drm_dev_put(struct drm_device *d) {{ d->refs--; }}

{abandon_fn}

{free_fn}

static int free_one(struct nv_rs_drm_device *nv_dev, int kind, struct nv_rs_kms_memory *mem) {{
    static struct drm_device ddev;
    static struct sg_table sgt;
    struct nv_rs_gem_object *g = calloc(1, sizeof(*g));

    if (!g) return -1;
    g->base.dev = &ddev;
    g->nv_dev = nv_dev;
    g->kind = kind;
    g->kms_mem = mem;
    g->import_sgt = &sgt;
    free_calls = abandon_calls = prime_destroy_calls = released = 0;
    last_mem = NULL;
    nv_rs_gem_free_object(&g->base);
    return 0;
}}

int run_tests(void) {{
    struct nv_rs_kms_device kdev = {{ 0 }};
    struct nv_rs_drm_device nv_dev = {{ .kms_dev = &kdev }};
    struct nv_rs_kms_memory mem = {{ 1 }};

    nv_kms.free_memory = kms_free;
    nv_kms.abandon_memory = kms_abandon;
    nv_kms.semsurf_destroy = kms_semsurf_destroy;

    /* 1. Imported DMA-BUF: abandon (deferred retry owner), never caller-owned free. */
    if (free_one(&nv_dev, NV_RS_GEM_DMABUF, &mem)) return 1;
    if (abandon_calls != 1 || free_calls != 0 || last_mem != &mem) return 2;
    if (prime_destroy_calls != 1 || released != 1) return 3;

    /* 2. Native NVKMS GEM keeps its existing abandon routing. */
    if (free_one(&nv_dev, NV_RS_GEM_NVKMS, &mem)) return 4;
    if (abandon_calls != 1 || free_calls != 0 || prime_destroy_calls != 0) return 5;

    /* 3. Imported DMA-BUF without kms_mem only drops the import. */
    if (free_one(&nv_dev, NV_RS_GEM_DMABUF, NULL)) return 6;
    if (abandon_calls != 0 || free_calls != 0 || prime_destroy_calls != 1) return 7;

    /* 4. Imported DMA-BUF after the KMS device is gone touches no KMS op. */
    nv_dev.kms_dev = NULL;
    if (free_one(&nv_dev, NV_RS_GEM_DMABUF, &mem)) return 8;
    if (abandon_calls != 0 || free_calls != 0 || prime_destroy_calls != 1) return 9;
    nv_dev.kms_dev = &kdev;

    /* 5. Older modeset ops table without abandon_memory: shared helper falls back to free. */
    nv_kms.abandon_memory = NULL;
    if (free_one(&nv_dev, NV_RS_GEM_DMABUF, &mem)) return 10;
    if (abandon_calls != 0 || free_calls != 1 || prime_destroy_calls != 1) return 11;
    return 0;
}}
"""
        self.assertEqual(self._build_and_run(harness, "r4_dmabuf_abandon"), 0)

    def test_pr1241_r4_crc_capture_drops_global_kms_lock_across_waits_compiled_c(self):
        """PRRT_kwDOV-kH5s7GVpCn: kms_get_crc32 holds dev->commit_lock (not the global
        nv_rs_kms_lock) across the arm, disarm and notifier waits, and copies the notifier
        while commit_lock is still held. Compiles the real kms_get_crc32 and
        kms_hw_disarm_crc_sync with lock-tracking stubs."""
        ms = MODESET_C.read_text(encoding="utf-8")
        defines = "\n".join(
            line for line in ms.splitlines()
            if line.startswith("#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC")
            or line.startswith("#define NVDISP_HEAD_SET_CRC_CONTROL")
            or line.startswith("#define NVDISP_CORE_HEAD_BASE")
            or line.startswith("#define NVDISP_SOR_PROTO_DP_")
        )
        c9_fn = extract_function(ms, "static inline bool nvdisp_core_is_c9_plus(")
        crc_fn = extract_function(ms, "static int kms_get_crc32(")
        disarm_fn = extract_function(ms, "static bool kms_hw_disarm_crc_sync(")

        harness = f"""
#include <stdint.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
#define __iomem
#define EINVAL 22
#define ENODEV 19
#define EBUSY 16
#define ENOMEM 12
#define EOPNOTSUPP 95
#define GFP_KERNEL 0
#define PAGE_SIZE 4096U
#define NV_RS_KMS_MAX_HEADS 4
{defines}

static int nv_rs_kms_lock;
static int violations, waits, notifier_polls, copies, done_after_polls;
static int *commit_lock_p;
static void mutex_lock(int *m) {{ (*m)++; }}
static void mutex_unlock(int *m) {{ (*m)--; }}
/* Every wait must run with commit_lock held and the global nv_rs_kms_lock free. */
static void check_wait_locks(void) {{
    waits++;
    if (nv_rs_kms_lock != 0 || !commit_lock_p || *commit_lock_p != 1) violations++;
}}
static int read_once_check(void) {{
    if (!commit_lock_p || *commit_lock_p != 1) violations++;
    return 0;
}}
#define READ_ONCE(x) (read_once_check(), (x))
static void wmb(void) {{ }}
static void rmb(void) {{ }}
static void *kmalloc_array(size_t n, size_t sz, int g) {{ (void)g; return calloc(n, sz); }}
static void kfree(void *p) {{ free(p); }}

struct nv_rs_modeset_dma_buf {{ void *cpu_va; }};
struct nv_rs_kms_head_state {{
    bool hw_active, crc_notifier_ready, hw_crc_disarm_pending;
    u32 crc_notifier_ctxdma, hw_sor, hw_sor_proto;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
}};
struct nv_rs_kms_device {{
    int commit_lock;
    u32 num_heads;
    bool pci_removed, hw_channels_ready;
    void *disp_bar0;
    struct {{ u32 core_channel_class; }} caps;
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
}};
static bool readonly_probe;
static int wait_idle_fail;
static u32 notifier[1024];
static bool nvdisp_pb_make_room(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 n) {{
    (void)c; (void)pb; (void)put; (void)n; return true;
}}
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) {{
    (void)pb; (void)m; (void)d; *put += 8U;
}}
static void kms_hw_push_core_update(struct nv_rs_kms_device *d, u32 a, u32 b) {{ (void)a; (void)b; d->core_put += 8U; }}
static void nvdisp_pb_kickoff(void *c, u32 put) {{ (void)c; (void)put; }}
static bool nvdisp_pb_wait_idle(void *c, u32 put) {{
    (void)c; (void)put; check_wait_locks();
    if (wait_idle_fail > 0) {{ wait_idle_fail--; return false; }}
    return true;
}}
static void usleep_range(unsigned long a, unsigned long b) {{
    (void)a; (void)b; check_wait_locks();
    if (++notifier_polls == done_after_polls) {{
        notifier[0] |= 1U;
        notifier[5] = 0x1234U;
    }}
}}
static int nv_rs_nvkms_decode_crc32_notifier(const u32 *w, u32 *a, u32 *b, u32 *c) {{
    if (commit_lock_p && *commit_lock_p != 0) violations++;
    copies++;
    if (!(w[0] & 1U) || w[5] != 0x1234U) return -EINVAL;
    if (a) *a = w[5];
    if (b) *b = 0U;
    if (c) *c = 0U;
    return 0;
}}

{c9_fn}

{disarm_fn}

{crc_fn}

static void reset(struct nv_rs_kms_device *d) {{
    static int bar0;
    static int core_buf;

    memset(d, 0, sizeof(*d));
    memset(notifier, 0, sizeof(notifier));
    d->num_heads = 1U;
    d->hw_channels_ready = true;
    d->disp_bar0 = &bar0;
    d->caps.core_channel_class = 0xc77dU;
    d->core_pb.cpu_va = &core_buf;
    d->heads[0].hw_active = true;
    d->heads[0].crc_notifier_ready = true;
    d->heads[0].crc_notifier_ctxdma = 0xcc0001U;
    d->heads[0].crc_notifier_buf.cpu_va = notifier;
    d->heads[0].hw_sor_proto = NVDISP_SOR_PROTO_DP_A;
    commit_lock_p = &d->commit_lock;
    violations = waits = notifier_polls = copies = 0;
    wait_idle_fail = 0;
    done_after_polls = 3;
    nv_rs_kms_lock = 0;
}}

int run_tests(void) {{
    struct nv_rs_kms_device dev;
    u32 comp = 0, rg = 0, out = 0;

    /* 1. Successful capture: arm + disarm waits and notifier polls all run without the
     * global lock; notifier copied under commit_lock; both locks balanced afterwards. */
    reset(&dev);
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != 0) return 1;
    if (comp != 0x1234U || copies != 1) return 2;
    if (waits < 2 + 2 || violations != 0) return 3;
    if (dev.commit_lock != 0 || nv_rs_kms_lock != 0) return 4;
    if (dev.heads[0].hw_crc_disarm_pending) return 5;

    /* 2. Arm wait timeout: -EBUSY, disarm left pending, locks balanced, no global lock. */
    reset(&dev);
    wait_idle_fail = 2;
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != -EBUSY) return 6;
    if (!dev.heads[0].hw_crc_disarm_pending || violations != 0) return 7;
    if (dev.commit_lock != 0 || nv_rs_kms_lock != 0) return 8;

    /* 3. Notifier never completes: -EBUSY after the bounded poll, locks balanced. */
    reset(&dev);
    done_after_polls = -1;
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != -EBUSY) return 9;
    if (notifier_polls != 100 || violations != 0 || copies != 0) return 10;
    if (dev.commit_lock != 0 || nv_rs_kms_lock != 0) return 11;

    /* 4. PCI-removed / readonly gates still refuse before any MMIO. */
    reset(&dev);
    dev.pci_removed = true;
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != -ENODEV) return 12;
    if (waits != 0 || dev.commit_lock != 0 || nv_rs_kms_lock != 0) return 13;
    reset(&dev);
    readonly_probe = true;
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != -ENODEV) return 14;
    readonly_probe = false;
    if (waits != 0 || dev.commit_lock != 0) return 15;

    /* 5. C97D+ (Blackwell) returns -EOPNOTSUPP when active and -ENODEV when inactive. */
    reset(&dev);
    dev.caps.core_channel_class = 0xca7dU;
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != -EOPNOTSUPP) return 16;
    if (waits != 0 || dev.commit_lock != 0) return 17;
    dev.heads[0].hw_active = false;
    if (kms_get_crc32(&dev, 0U, &comp, &rg, &out) != -ENODEV) return 18;
    if (waits != 0 || dev.commit_lock != 0) return 19;
    return 0;
}}
"""
        self.assertEqual(self._build_and_run(harness, "r4_crc_locks"), 0)

if __name__ == "__main__":
    unittest.main()
