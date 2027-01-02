#!/usr/bin/env python3
"""Host test: nv_rs_kms_lut.h reproduces stock 580's LUT/CSC conversions bit for bit.

- nv_rs_lut_unorm16_to_fp16(c) must equal softfloat f32_to_f16(f32_div(c, 65535.0f)) with
  round-to-nearest-even (stock nvUnormToFp16, used by nvEvoFillLUTSurfaceC5 for DEGAMMA_LUT).
  The oracle is IEEE float32 division followed by a float16 cast, for all 65536 inputs.
- nv_rs_lut_unorm10_to_fp16(i) must equal float16(i / 1024) for i < 1024 (nvUnorm10ToFp16).
- nv_rs_lut_unorm16_to_evo14(v) must equal stock ColorToLUTEntry / GammaToEvo (written out below).
- nv_rs_lut_ctm_to_csc(v, bits) must equal stock nvidia-drm ctm_val_to_csc_val (written out below) where the
  result fits the window's coefficient of that many bits, and clamp to it where stock drops the high bits.

KmsLutMapping compiles the LUT allocation, fill and BAR1 revocation functions cut out of nvidia_rs_modeset.c, and
the DRM flush cut out of nvidia_rs_drm.c, against mocks: a LUT holds a CPU mapping only while it is filled, and a
failed fill delays the colours but never the flip.
"""
import array
import re
import struct
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HEADER = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_lut.h"
MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_SOURCE = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"

CTM_CASES = [
    0,
    1 << 32,                      # 1.0
    (1 << 63) | (1 << 32),        # -1.0
    (1 << 31),                    # 0.5
    (1 << 63) | (1 << 31),        # -0.5
    0x0000_0001_8000_ffff,        # 1.5 + low bits dropped
    0x7fff_ffff_ffff_ffff,        # huge positive
    0xffff_ffff_ffff_ffff,        # huge negative
    (4 << 32) - (1 << 16), 4 << 32, (1 << 63) | (4 << 32), (1 << 63) | (4 << 32) + (1 << 16),       # C37E edge
    (16 << 32) - (1 << 16), 16 << 32, (1 << 63) | (16 << 32), (1 << 63) | (16 << 32) + (1 << 16),   # C57E+ edge
    (1 << 63),                    # -0
    0x0000_0003_1234_5678,
]

C_MAIN = r"""
#include <stdint.h>
#include <stdio.h>
typedef uint16_t u16; typedef uint32_t u32; typedef uint64_t u64; typedef int32_t s32;
#include "%s"
int main(void) {
    static const u64 ctm[] = { %s };
    for (u32 c = 0; c < 65536; c++) printf("%%u\n", nv_rs_lut_unorm16_to_fp16((u16)c));
    for (u32 i = 0; i < 1024; i++) printf("%%u\n", nv_rs_lut_unorm10_to_fp16(i));
    for (u32 c = 0; c < 65536; c++) printf("%%u\n", nv_rs_lut_unorm16_to_evo14((u16)c));
    for (u32 i = 0; i < sizeof(ctm) / sizeof(ctm[0]); i++)
        printf("%%d\n%%d\n", nv_rs_lut_ctm_to_csc(ctm[i], 19), nv_rs_lut_ctm_to_csc(ctm[i], 21));
    return 0;
}
"""


def f32(x):
    return array.array("f", [x])[0]


def fp16_bits(x):
    return struct.unpack("<H", struct.pack("<e", f32(x)))[0]


def stock_ctm_val_to_csc_val(v):
    sign = v & (1 << 63)
    magnitude = v & ~(1 << 63)
    csc = (magnitude >> 16) & ((1 << 31) - 1)
    return -csc if sign else csc


class KmsLut(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "t.c"
            exe = Path(tmp) / "t"
            src.write_text(C_MAIN % (HEADER, ", ".join(f"{v:#x}ULL" for v in CTM_CASES)))
            subprocess.run(["cc", "-O2", "-Wall", "-Werror", "-o", str(exe), str(src)], check=True)
            out = subprocess.run([str(exe)], check=True, capture_output=True, text=True).stdout
        vals = [int(x) for x in out.split()]
        cls.u16 = vals[:65536]
        cls.u10 = vals[65536:65536 + 1024]
        cls.evo14 = vals[65536 + 1024:2 * 65536 + 1024]
        cls.ctm = vals[2 * 65536 + 1024:]

    def test_unorm16_to_fp16_matches_ieee(self):
        denom = f32(65535.0)
        bad = [i for i in range(65536) if self.u16[i] != fp16_bits(f32(i) / denom)]
        self.assertEqual(bad[:10], [], f"{len(bad)} mismatches")

    def test_unorm10_to_fp16_matches_ieee(self):
        denom = f32(1024.0)
        self.assertEqual(self.u10, [fp16_bits(f32(i) / denom) for i in range(1024)])

    def test_unorm16_to_evo14_matches_stock(self):
        # stock: NvU16 val14bit = val >> 2; return (val14bit & ~7) + 24576;
        self.assertEqual(self.evo14, [(((v >> 2) & ~7) + 24576) & 0xffff for v in range(65536)])

    def test_ctm_to_csc_matches_stock_and_clamps(self):
        for n, bits in enumerate((19, 21)):
            low, high = -(1 << (bits - 1)), (1 << (bits - 1)) - 1
            want = [min(max(stock_ctm_val_to_csc_val(v), low), high) for v in CTM_CASES]
            self.assertEqual(self.ctm[n::2], want, f"{bits} bits")


# What nv_rs_kms_abi.h needs from <linux/*.h>, and the locks: `held` counts the ones this thread holds.
SHIM = r"""
#ifndef SHIM_H
#define SHIM_H
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>
typedef uint8_t u8; typedef uint16_t u16; typedef uint32_t u32; typedef uint64_t u64;
typedef int32_t s32; typedef int64_t s64;
#define __iomem
#define __force
#define __user
#define __aligned(n) __attribute__((aligned(n)))
#define READ_ONCE(x) __atomic_load_n(&(x), __ATOMIC_SEQ_CST)
#define WRITE_ONCE(x, v) __atomic_store_n(&(x), (v), __ATOMIC_SEQ_CST)
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define ALIGN(x, a) (((x) + (a) - 1U) & ~((a) - 1U))
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(n) struct list_head n = { &n, &n }
#define list_for_each_entry(pos, head, m) \
    for (pos = container_of((head)->next, __typeof__(*pos), m); &pos->m != (head); \
         pos = container_of(pos->m.next, __typeof__(*pos), m))
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l->prev = l; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
struct mutex { pthread_mutex_t m; };
static __thread int held;
static inline void mutex_init(struct mutex *l) { pthread_mutex_init(&l->m, NULL); }
static inline void mutex_lock(struct mutex *l) { pthread_mutex_lock(&l->m); held++; }
static void (*in_trylock)(struct mutex *l);
static inline bool mutex_trylock(struct mutex *l) {
    if (in_trylock) in_trylock(l);
    if (pthread_mutex_trylock(&l->m)) return false;
    held++;
    return true;
}
#define DEFINE_MUTEX(n) struct mutex n = { PTHREAD_MUTEX_INITIALIZER }
#define list_next_entry(pos, m) container_of((pos)->m.next, __typeof__(*(pos)), m)
#define list_first_entry_or_null(head, t, m) ((head)->next == (head) ? NULL : container_of((head)->next, t, m))
#define time_after(a, b) ((long)((b) - (a)) < 0)
#define schedule_timeout_uninterruptible(n) sched_yield()
#define HZ 1000UL
#define GFP_KERNEL 0
#define GFP_NOWAIT 0
#define __GFP_NOWARN 0
#define kzalloc(size, gfp) calloc(1, size)
#define kfree free
static inline void mutex_unlock(struct mutex *l) { held--; pthread_mutex_unlock(&l->m); }
static int warnings;
static inline void pr_warn(const char *f, ...) { (void)f; warnings++; }
#define pr_warn_ratelimited pr_warn
#endif
"""

LUT_MOCKS = r"""
#include <linux/types.h>
#include "%s"
struct drm_color_lut { u16 red, green, blue, reserved; };
struct drm_color_ctm { u64 matrix[9]; };
#include "%s"
enum kms_lut_family { KMS_LUT_C37, KMS_LUT_C57, KMS_LUT_C97 };
struct nv_rs_kms_head_state {
    u32 head;
    u8 lut_slot, lut_next, lut_used;
    bool lut_pending, ilut_custom, olut_custom, olut_dirty, csc_custom;
    s32 csc[12];
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; bool disowned; };
struct nv_rs_kms_device {
    struct list_head link, mem_list, retained_mem_list;
    u32 gpu_id, refcount, h_client;
    u64 bar1_revoke_epoch, bar1_restore_pass;
    struct nv_rs_kms_mem_entry *bar1_restore_next;
    bool bar1_restore_done, bar1_restore_retry_needed, bar1_quiesced;
    struct nv_rs_kms_memory *lut_mem[NVDISP_LUT_SLOTS];
    bool color_ready, notify_ready, win_ready[4];
    struct nv_rs_kms_head_state heads[4];
    void *disp_bar0;
    u32 core_put, win_put[4];
};
static LIST_HEAD(nv_rs_kms_devices);
static struct mutex nv_rs_kms_lock = { PTHREAD_MUTEX_INITIALIZER };

/* STATIC_LATE: the allocation leaves the static address to the first user */
enum { DYNAMIC, STATIC, STATIC_LATE, SYSMEM } backing;
static u8 vram[NVDISP_LUT_SLOTS][NVDISP_LUT_SIZE];
static u32 slots;
static u64 next_cookie = 1, window[4096]; /* cookie -> vram_offset + 1 while the window is live */
static int windows, io_maps, vmaps, map_calls, map_rc;
static bool bar1_live = true, ioremap_fails, channels_idle = true;
static void (*in_map)(void), (*in_store)(void);

static void hook(void (**h)(void)) { void (*f)(void) = *h; *h = NULL; if (f) f(); }
#define wmb() ((void)0)
#define VM_MAP 0
#define PAGE_KERNEL 0
typedef int pgprot_t;
#define pgprot_writecombine(p) (p)
#define pgprot_noncached(p) (p)
/* BAR1 address: window cookie, or the static aperture */
#define STATIC_BASE (1ULL << 40)
static int nv_rs_modeset_vram_bar1_info(u32 gpu, u64 off, u64 size, u64 *phys) {
    (void)gpu; (void)size;
    assert(held == 0);
    *phys = 0;
    if (backing != STATIC && backing != STATIC_LATE) return -ENODEV;
    *phys = STATIC_BASE + off;
    return 0;
}
static int nv_rs_modeset_bar1_map(u32 gpu, u64 off, u64 size, u64 *phys, u64 *cookie) {
    (void)gpu; (void)size;
    assert(held == 0); /* RM is never called under nv_rs_kms_lock or bar1_lock */
    map_calls++;
    *phys = *cookie = 0;
    if (backing == STATIC || backing == STATIC_LATE) return -EOPNOTSUPP;
    if (!bar1_live) return -ENODEV;
    if (map_rc) return map_rc;
    *cookie = next_cookie++;
    *phys = *cookie << 20;
    window[*cookie] = off + 1;
    windows++;
    hook(&in_map);
    return 0;
}
static void nv_rs_modeset_bar1_unmap(u32 gpu, u64 cookie) {
    (void)gpu;
    assert(held == 0);
    assert(io_maps == 0); /* the ioremap goes first */
    if (window[cookie]) { window[cookie] = 0; windows--; }
}
static void *ioremap_wc(u64 phys, u64 size) {
    u64 off = phys >= STATIC_BASE ? phys - STATIC_BASE : window[phys >> 20] - 1;
    (void)size;
    if (ioremap_fails) return NULL;
    io_maps++;
    return vram[off / NVDISP_LUT_SIZE];
}
static void iounmap(void *p) { assert(p); io_maps--; }
static void *vmap(struct page **pages, u32 n, int f, int prot) {
    (void)n; (void)f; (void)prot; vmaps++; return pages;
}
static void writeq(u64 v, void *p) { assert(io_maps == 1); hook(&in_store); *(u64 *)p = v; }
static enum kms_lut_family family = KMS_LUT_C57;
static enum kms_lut_family kms_lut_family(const struct nv_rs_kms_device *d) { (void)d; return family; }
#define BIT(i) (1U << (i))
#define NV_UDISP_CHANNEL_STRIDE 4096U
#define jiffies 0UL
#define msecs_to_jiffies(ms) (ms)
static u32 bar0[0x12000 / 4];
static u32 *const armed_lut = &bar0[(0x10000 + NV_UDISP_CHANNEL_STRIDE + NVDISP_WIN_ARMED) / 4];
static u32 readl(void *p) { return *(u32 *)p; }
static bool nvdisp_pb_wait_idle(void *p, u32 put) { (void)p; (void)put; return channels_idle; }
static bool core_latched;
static bool kms_core_update_sync(struct nv_rs_kms_device *d, unsigned long limit) {
    (void)d; (void)limit; return core_latched;
}
static struct nv_rs_kms_memory *kms_alloc_memory(struct nv_rs_kms_device *dev, u64 size, int a, int b, u32 c) {
    struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));
    (void)a; (void)b; (void)c;
    mutex_init(&e->mem.bar1_lock); mutex_init(&e->mem.bar1_revoke_lock);
    INIT_LIST_HEAD(&e->mem.bar1_revokers);
    e->mem.size = size; e->mem.refcount = 1; e->mem.rm_ctxdma_handle = slots + 1;
    e->mem.is_vidmem = backing != SYSMEM;
    e->mem.vram_offset = slots * NVDISP_LUT_SIZE;
    if (backing == SYSMEM) e->mem.pages = (struct page **)vram[slots];
    if (backing == STATIC) e->mem.bar1_phys = STATIC_BASE + e->mem.vram_offset;
    if (backing == DYNAMIC)
        assert(nv_rs_modeset_bar1_map(0, e->mem.vram_offset, size, &e->mem.bar1_phys, &e->mem.bar1_cookie) == 0);
    slots++;
    list_add_tail(&e->link, &dev->mem_list);
    return &e->mem;
}
static void kms_free_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) { (void)d; m->refcount--; }
static void kms_release_bar1_refs(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e, bool limited, unsigned long end) {
    (void)limited; (void)end;
    mutex_lock(&nv_rs_kms_lock); e->mem.refcount--; d->refcount--; mutex_unlock(&nv_rs_kms_lock);
}
static void kms_schedule_bar1_rollback(u32 gpu, bool runtime, u64 seq, bool resume_only) {
    (void)gpu; (void)runtime; (void)seq; (void)resume_only; abort();
}
static void kms_free_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m);
#define list_for_each_entry_safe(pos, tmp, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member), \
         tmp = container_of(pos->member.next, __typeof__(*pos), member); &pos->member != (head); \
         pos = tmp, tmp = container_of(tmp->member.next, __typeof__(*tmp), member))
static void list_del(struct list_head *n) { n->prev->next = n->next; n->next->prev = n->prev; }
static void vunmap(void *p) { assert(p); vmaps--; }
static void kms_retain_mem_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {
    list_add_tail(&e->link, &d->retained_mem_list);
}
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {
    (void)d; (void)e; abort();
}
"""

LUT_MAIN = r"""
static struct nv_rs_kms_device dev;
static struct drm_color_lut ramp[NV_RS_KMS_LUT_SIZE];
static u32 ramp_len = NV_RS_KMS_LUT_SIZE;
static bool revoked, interlock = true, latch = true;
static pthread_t thread;

static void open_dev(int how) {
    backing = how; slots = 0; windows = io_maps = vmaps = map_calls = 0;
    memset(&dev, 0, sizeof(dev)); memset(vram, 0, sizeof(vram));
    INIT_LIST_HEAD(&nv_rs_kms_devices); INIT_LIST_HEAD(&dev.mem_list);
    dev.gpu_id = 7; dev.refcount = 1;
    dev.disp_bar0 = bar0; dev.win_ready[1] = true;
    list_add_tail(&dev.link, &nv_rs_kms_devices);
    kms_alloc_luts(&dev);
    assert(dev.color_ready && slots == NVDISP_LUT_SLOTS && windows == 0 && io_maps == 0);
    /* default LUT: entry 512 is 0.5 as FP16, and 512 << 6 */
    assert(*(u16 *)&vram[0][(4 + 512) * 8] == 0x3800);
    assert(*(u16 *)&vram[0][NVDISP_LUT_OUTPUT_OFF + (4 + 512) * 8] == 512 << 6);
}
/* What nvidia_rs does at a runtime teardown: close admission, then NV_RS_BAR1_OP_QUIESCE_RUNTIME and _COMMIT_RUNTIME */
static void quiesce_bar1(void) {
    WRITE_ONCE(bar1_live, false);
    assert(kms_revoke_bar1_deadline(7, true, false, true, false, jiffies + 10 * HZ) == 0);
}
static void suspend_bar1(void) {
    quiesce_bar1();
    assert(kms_commit_bar1_suspend(7, false, 0) == 0);
    WRITE_ONCE(revoked, true);
}
/* and at the restart: NV_RS_BAR1_OP_RESTORE_RUNTIME */
static void resume_bar1(void) {
    WRITE_ONCE(bar1_live, true);
    assert(kms_restore_bar1_until(7, true, false, 0, 0, false, NULL) && !dev.bar1_quiesced);
}
static void *suspend_thread(void *p) { suspend_bar1(); return p; }
/* The revocation takes nv_rs_kms_lock to start, to pick a window and to mark it done.  Before the last one the fill it
 * waited for drops that window, and the next fill of the same LUT publishes another. */
static void next_fill_before_mark(struct mutex *l) {
    static int n;

    if (l != &nv_rs_kms_lock || ++n < 3) return;
    in_trylock = NULL;
    kms_lut_drop_window(&dev, dev.lut_mem[4]);
    assert(kms_lut_fill_begin(&dev, dev.lut_mem[4]) == 0);
}
static void suspend_during_store(void) {
    u64 epoch = READ_ONCE(dev.bar1_revoke_epoch);

    assert(pthread_create(&thread, NULL, suspend_thread, NULL) == 0);
    /* the epoch moves after admission closed; run_harness's timeout bounds the wait */
    while (READ_ONCE(dev.bar1_revoke_epoch) == epoch) sched_yield();
    usleep(100000); /* time for a revocation that does not wait for the fill to finish */
    assert(!READ_ONCE(bar1_live) && !READ_ONCE(revoked) && io_maps == 1);
}
/* One gamma commit of head 1, published as kms_hw_commit_head does */
static int gamma_commit(struct nv_rs_kms_head_state *hs, u16 level) {
    struct nv_rs_kms_head_commit c = { .head = 1, .color_changed = 1, .gamma = ramp, .gamma_len = ramp_len };
    struct nv_rs_kms_head_state before = *hs;
    static u8 vram_before[sizeof(vram)];
    int rc, i;

    for (i = 0; i < NV_RS_KMS_LUT_SIZE; i++) ramp[i].red = level;
    memcpy(vram_before, vram, sizeof(vram));
    rc = kms_prepare_head_color(&dev, 1, hs, &c, interlock);
    assert(windows == 0 && io_maps == 0 && held == 0); /* nothing is held after a fill or a failed one */
    if (rc) {
        assert(memcmp(&before, hs, sizeof(before)) == 0 && memcmp(vram_before, vram, sizeof(vram)) == 0);
        assert(kms_head_program_lut_slot(hs) == before.lut_slot);
        return rc;
    }
    assert(hs->lut_pending && hs->olut_custom);
    kms_publish_head_lut(hs);
    if (latch)
        armed_lut[NVDISP_WIN_SET_CONTEXT_DMA_ILUT / 4] = dev.lut_mem[hs->lut_slot]->rm_ctxdma_handle;
    assert(*(u16 *)&vram[hs->lut_slot][NVDISP_LUT_OUTPUT_OFF + 4 * 8] == level);
    return 0;
}
int main(void) {
    struct nv_rs_kms_head_state hs = { .head = 1 };
    int calls;

    open_dev(DYNAMIC);
    assert(gamma_commit(&hs, 100) == 0 && hs.lut_slot == 4);

    /* a short LUT covers the whole range: 256 entries, two, and one */
    {
        struct nv_rs_kms_head_commit c = { .head = 1, .color_changed = 1, .degamma = ramp, .gamma = ramp };
        struct nv_rs_kms_head_state t = hs;
        const u16 *in = (const u16 *)vram[4 + 1], *out = (const u16 *)&vram[4 + 1][NVDISP_LUT_OUTPUT_OFF];
        u32 i, k;

        for (i = 0; i < 256; i++) ramp[i] = (struct drm_color_lut){ i * 257U, 0xffffU - i * 257U, 7, 0 };
        c.degamma_len = c.gamma_len = 256;
        assert(kms_prepare_head_color(&dev, 1, &t, &c, true) == 0);
        for (i = 0; i < 1024; i++) {
            u32 want = (i * 0xffffU + 511U) / 1023U; /* the ramp is a straight line */
            const u16 *e = &out[(4 + i) * 4];

            assert(e[0] + 1U >= want && e[0] <= want + 1U && e[2] == 7);
            assert(e[1] + 1U >= 0xffffU - want && e[1] <= 0xffffU - want + 1U);
            assert(in[(4 + i) * 4] == nv_rs_lut_unorm16_to_fp16(e[0]));
        }
        assert(out[4 * 4] == 0 && out[(4 + 1023) * 4] == 0xffffU && out[(4 + 1024) * 4] == 0xffffU);
        for (k = 1; k <= 2; k++) {
            ramp[0].red = 100; ramp[1].red = 1123;
            c.degamma_len = c.gamma_len = k;
            t = hs;
            assert(kms_prepare_head_color(&dev, 1, &t, &c, true) == 0);
            for (i = 0; i < 1024; i++) assert(out[(4 + i) * 4] == 100U + (k == 2 ? i : 0U));
        }
        memset(ramp, 0, sizeof(ramp));
    }

    /* suspend and resume: each fill maps again, so the revocation leaves nothing behind */
    suspend_bar1();
    assert(gamma_commit(&hs, 200) == -ENODEV && hs.lut_slot == 4);
    bar1_live = true; /* RM maps again before the restore: not yet */
    assert(gamma_commit(&hs, 200) == -EAGAIN && hs.lut_slot == 4 && windows == 0);
    resume_bar1();
    calls = map_calls;
    assert(gamma_commit(&hs, 200) == 0 && hs.lut_slot == 5 && map_calls == calls + 1);

    /* every way a fill can fail keeps the previous LUT and state, with one warning each */
    warnings = 0;
    map_rc = -ENOMEM; assert(gamma_commit(&hs, 300) == -ENOMEM); map_rc = 0;
    ioremap_fails = true; assert(gamma_commit(&hs, 300) == -EIO); ioremap_fails = false;
    calls = map_calls;
    channels_idle = false; assert(gamma_commit(&hs, 300) == -EBUSY && map_calls == calls); channels_idle = true;
    assert(warnings == 3 && hs.lut_slot == 5);
    /* no flip to carry the ILUT and CSC: nothing changes, and that is not worth a warning */
    interlock = false; assert(gamma_commit(&hs, 300) == -EAGAIN && map_calls == calls); interlock = true;
    assert(warnings == 3 && hs.lut_slot == 5);

    /* revoked between the RM mapping and the fill: refused */
    in_map = suspend_bar1;
    assert(gamma_commit(&hs, 300) == -EAGAIN);
    resume_bar1();
    /* revoked during the fill: the revocation waits.  The second time round fills the same buffer again. */
    for (calls = 0; calls < 2; calls++) {
        revoked = false;
        in_store = suspend_during_store;
        assert(gamma_commit(&hs, 300 + calls) == 0 && hs.lut_slot == 6);
        pthread_join(thread, NULL);
        assert(revoked && dev.refcount == 1);
        resume_bar1();
        assert(gamma_commit(&hs, 400) == 0 && gamma_commit(&hs, 500) == 0 && hs.lut_slot == 5);
    }

    /* a revocation of one window does not mark the next one as done: a second revocation must find it */
    assert(kms_lut_fill_begin(&dev, dev.lut_mem[4]) == 0);
    iounmap(dev.lut_mem[4]->kmap_addr); dev.lut_mem[4]->kmap_addr = NULL;
    mutex_unlock(&dev.lut_mem[4]->bar1_lock); /* kms_lut_fill_end up to here */
    in_trylock = next_fill_before_mark;
    assert(kms_revoke_bar1_deadline(7, false, true, false, true, jiffies + 10 * HZ) == 0); /* REVOKE_DYN */
    assert(!in_trylock && dev.lut_mem[4]->bar1_cookie && !dev.lut_mem[4]->bar1_zap_done);
    kms_lut_fill_end(&dev, dev.lut_mem[4]);
    assert(windows == 0 && io_maps == 0 && held == 0);

    /* GET caught up on both channels, but the first of three updates is still armed. */
    memset(&hs, 0, sizeof(hs)); hs.head = 1;
    open_dev(DYNAMIC);
    assert(gamma_commit(&hs, 10) == 0);
    latch = false;
    assert(gamma_commit(&hs, 20) == 0 && gamma_commit(&hs, 30) == 0);
    calls = map_calls;
    assert(gamma_commit(&hs, 40) == -EBUSY && map_calls == calls && hs.lut_slot == 6 && hs.lut_next == 0);
    armed_lut[NVDISP_WIN_SET_CONTEXT_DMA_ILUT / 4] = dev.lut_mem[6]->rm_ctxdma_handle;
    latch = true;
    assert(gamma_commit(&hs, 40) == 0 && hs.lut_slot == 4);

    /* C37E needs both the core completion and release of the window ctxdma. */
    family = KMS_LUT_C37;
    dev.notify_ready = true;
    assert(!kms_head_lut_retired(&dev, &hs));
    core_latched = true;
    armed_lut[NVDISP_WIN_C37_SET_CONTEXT_DMA_INPUT_LUT / 4] = dev.lut_mem[5]->rm_ctxdma_handle;
    assert(!kms_head_lut_retired(&dev, &hs));
    armed_lut[NVDISP_WIN_C37_SET_CONTEXT_DMA_INPUT_LUT / 4] = 0;
    assert(kms_head_lut_retired(&dev, &hs));

    /* C97E needs the complete physical address of the later armed ILUT. */
    family = KMS_LUT_C97;
    dev.lut_mem[4]->vram_offset += 1ULL << 32;
    armed_lut[NVDISP_WIN_SET_SURF_LO_ILUT / 4] = (u32)dev.lut_mem[4]->vram_offset | 5U;
    assert(!kms_head_lut_retired(&dev, &hs));
    armed_lut[NVDISP_WIN_SET_SURF_HI_ILUT / 4] = 1U;
    assert(kms_head_lut_retired(&dev, &hs));
    family = KMS_LUT_C57;

    /* static BAR1 needs no window and is back after the restore, but not after the removal */
    for (calls = STATIC; calls <= STATIC_LATE; calls++) {
        memset(&hs, 0, sizeof(hs)); hs.head = 1;
        open_dev(calls);
        quiesce_bar1(); /* a static address refuses fills from here on, not only after the commit */
        assert(gamma_commit(&hs, 100) == -EAGAIN);
        assert(kms_commit_bar1_suspend(7, false, 0) == 0);
        assert(gamma_commit(&hs, 100) == -EAGAIN);
        resume_bar1();
        for (int i = 0; i < 3; i++) assert(gamma_commit(&hs, 100 + i) == 0 && map_calls == 0);
        assert(kms_revoke_bar1_deadline(7, true, true, false, false, jiffies + 10 * HZ) == 0); /* REVOKE_LOST */
        assert(gamma_commit(&hs, 200) == -EIO && map_calls == 0);
    }

    /* system memory keeps its vmap */
    memset(&hs, 0, sizeof(hs)); hs.head = 1;
    open_dev(SYSMEM);
    assert(vmaps == 1);
    for (calls = 0; calls < 6; calls++) assert(gamma_commit(&hs, 100 + calls) == 0);
    assert(vmaps == 4 && map_calls == 0);

    /* A live client must keep all LUTs, even the default and unused slots. */
    INIT_LIST_HEAD(&dev.retained_mem_list);
    dev.h_client = 1;
    kms_release_device_mem_list(&dev);
    assert(!dev.color_ready && !dev.lut_mem[0] && vmaps == 0 && dev.mem_list.next == &dev.mem_list);
    calls = 0;
    for (struct list_head *n = dev.retained_mem_list.next; n != &dev.retained_mem_list; n = n->next)
        calls++;
    assert(calls == NVDISP_LUT_SLOTS);
    return 0;
}
"""

FLUSH_MOCKS = r"""
#include <linux/types.h>
#include "%s"
#define NV_RS_GEM_DMABUF 1
#define DMA_TO_DEVICE 1
#define DRM_FORMAT_MOD_INVALID 0x00ffffffffffffffULL
#define NV_RS_DRM_MOD_INVALID DRM_FORMAT_MOD_INVALID
typedef int spinlock_t;
struct device { int d; };
struct pci_dev { struct device dev; };
struct scatterlist { u64 dma; };
struct sg_table { struct scatterlist *sgl; u32 nents; };
struct drm_property_blob { void *data; int entries; };
#define drm_color_lut_size(b) ((b)->entries)
struct drm_format_info { u32 format; };
struct drm_framebuffer {
    struct { u32 id; } base; u32 width, height, pitches[4], offsets[4]; u64 modifier;
    const struct drm_format_info *format;
};
struct nv_rs_gem_object { int kind; struct sg_table *import_sgt, *fbdev_sgt; struct nv_rs_kms_memory *kms_mem; };
struct nv_rs_drm_fb { struct drm_framebuffer base; bool has_modifier; struct nv_rs_gem_object *nv_gem; };
struct drm_plane_state {
    struct drm_framebuffer *fb; u32 src_x, src_y, src_w, src_h, crtc_w, crtc_h; s32 crtc_x, crtc_y; bool visible;
};
struct drm_plane { struct drm_plane_state *state; };
struct drm_display_mode {
    int clock; u16 hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal; u32 flags;
};
struct drm_crtc_state {
    bool active, async_flip, color_mgmt_changed, needs_modeset;
    struct drm_property_blob *degamma_lut, *ctm, *gamma_lut;
    struct drm_display_mode adjusted_mode;
    void *event;
};
struct nv_rs_conn_eld_state { bool valid; };
struct nv_rs_drm_crtc_state {
    struct drm_crtc_state base;
    bool has_route_snapshot;
    bool promote_pending_route;
    u32 route_conn_idx;
    struct nv_rs_kms_connector_info route_info;
    struct nv_rs_conn_eld_state route_eld;
};
static inline struct nv_rs_drm_crtc_state *to_nv_crtc_state(struct drm_crtc_state *state) {
    return container_of(state, struct nv_rs_drm_crtc_state, base);
}
typedef struct drm_crtc_state nv_rs_drm_atomic_state_t;
struct drm_device { spinlock_t event_lock; };
struct drm_crtc { struct drm_device *dev; struct drm_plane *primary, *cursor; };
struct drm_connector_state { struct drm_crtc *crtc; };
struct nv_rs_drm_connector {
    struct { struct drm_connector_state *state; } base; struct nv_rs_kms_connector_info info;
};
struct nv_rs_drm_crtc { struct drm_crtc base; u32 head; struct mutex cursor_lock; u32 hw_cursor_fb_id; bool color_pending; };
struct nv_rs_drm_device { struct drm_device drm; u32 num_connectors; struct nv_rs_drm_connector connectors[1]; struct pci_dev *pdev; };
/* The route is not under test here: no connector is bound, so the flush never calls it. */
static void nv_rs_conn_apply_route_and_fill_commit(struct nv_rs_drm_connector *nv_conn,
	const struct nv_rs_kms_connector_info *snapshot, const struct nv_rs_conn_eld_state *eld,
	bool promote, struct nv_rs_kms_head_commit *commit) {
    (void)nv_conn; (void)snapshot; (void)eld; (void)promote; (void)commit;
}
#define to_nv_drm_dev(d) container_of(d, struct nv_rs_drm_device, drm)
#define to_nv_crtc(c) container_of(c, struct nv_rs_drm_crtc, base)
#define to_nv_fb(f) container_of(f, struct nv_rs_drm_fb, base)
#define drm_atomic_get_new_crtc_state(state, crtc) (state)
#define drm_atomic_crtc_needs_modeset(s) ((s)->needs_modeset)
#define dma_sync_sgtable_for_device(d, s, dir) ((void)(d), (void)(s))
#define sg_dma_address(s) ((s)->dma)
#define usleep_range(a, b) ((void)0)
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
static int armed, sent, commits, commit_rc_next;
enum { NV_RS_FLIP_FAIL, NV_RS_FLIP_COMMIT };
#define nv_rs_trace_kms_flip(kind, head, a, b, status) ((void)(kind), (void)(head), (void)(a), (void)(b), (void)(status))
static bool sent_color, sent_mapped; static const void *sent_gamma; static u32 sent_len;
static int drm_crtc_vblank_get(struct drm_crtc *c) { (void)c; return 0; }
static void drm_crtc_arm_vblank_event(struct drm_crtc *c, void *e) { (void)c; (void)e; armed++; }
static void drm_crtc_send_vblank_event(struct drm_crtc *c, void *e) { (void)c; (void)e; sent++; }
static void nv_rs_fill_commit_audio_eld(struct nv_rs_drm_connector *n, struct nv_rs_kms_head_commit *c) { (void)n; (void)c; }
static int mock_commit(struct nv_rs_kms_device *k, const struct nv_rs_kms_head_commit *c) {
    sent_mapped = c->primary_dma_mapped;
    (void)k; commits++; sent_color = c->color_changed; sent_gamma = c->gamma; sent_len = c->gamma_len; return commit_rc_next;
}
static struct nv_rs_kms_ops nv_kms = { .commit_head = mock_commit };
"""

FLUSH_MAIN = r"""
int main(void) {
    static struct nv_rs_drm_device nv;
    static struct nv_rs_drm_crtc crtc;
    struct nv_rs_kms_device *kms = (void *)&nv;
    struct drm_property_blob gamma = { &gamma, 256 };
    struct nv_rs_drm_crtc_state st = { .base = { .active = true, .color_mgmt_changed = true, .gamma_lut = &gamma, .event = &st } };
    struct drm_crtc_state *s = &st.base;

    mutex_init(&crtc.cursor_lock);
    crtc.base.dev = &nv.drm;
    /* deferred colour: the flip succeeded (its async event goes out), is not retried here and not warned about */
    commit_rc_next = NV_RS_KMS_COMMIT_COLOR_DEFERRED;
    s->async_flip = true;
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(sent_color && commits == 1 && sent == 1 && warnings == 0 && crtc.color_pending);
    /* the next plain flip resends the blob of the current state, until one succeeds */
    s->color_mgmt_changed = false;
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(sent_color && sent_gamma == &gamma && sent_len == 256 && crtc.color_pending);
    commit_rc_next = 0;
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(sent_color && !crtc.color_pending);
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(!sent_color);
    /* a commit that failed for another reason keeps the colours it carried */
    s->color_mgmt_changed = true;
    commit_rc_next = -EIO;
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(warnings == 1 && crtc.color_pending);

    struct scatterlist sg = { 0 };
    struct sg_table sgt = { &sg, 1 };
    struct nv_rs_gem_object gem = { .kind = NV_RS_GEM_DMABUF, .import_sgt = &sgt };
    struct nv_rs_drm_fb fb = { .base.offsets = { 4096 }, .nv_gem = &gem };
    struct drm_plane_state ps = { .fb = &fb.base, .visible = true };
    struct drm_plane primary = { .state = &ps };
    crtc.base.primary = &primary;
    commit_rc_next = 0;
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(sent_mapped);
    gem.import_sgt = NULL;
    nv_rs_crtc_atomic_flush_kms(&crtc.base, s, kms);
    assert(!sent_mapped);
    return 0;
}
"""


GAMMA_STORE_MAIN = r"""
#include <assert.h>
#include <stdint.h>
typedef uint8_t u8; typedef uint16_t u16; typedef uint32_t u32; typedef uint64_t u64; typedef int32_t s32;
#include "%s"
struct drm_crtc { u32 gamma_size; u16 *gamma_store; };
%s
int main(void) {
    static u16 store[3 * 1024];
    struct drm_crtc crtc = { 1024, store };
    u32 i;

    nv_rs_crtc_linear_gamma_store(&crtc);
    for (i = 0; i < 1024; i++) {
        assert(store[i] == (i * 0xffffU + 511U) / 1023U);
        assert(store[1024 + i] == store[i] && store[2048 + i] == store[i]);
    }
    return 0;
}
"""

UPDATE_MAIN = r"""
#include <linux/types.h>
struct nv_rs_modeset_dma_buf { int d; };
struct nv_rs_kms_head_state { bool hw_win_off, hw_win_off_unconfirmed; };
struct nv_rs_kms_device {
    struct nv_rs_modeset_dma_buf core_pb, win_pb[4]; u32 core_put, win_put[4];
    struct nv_rs_kms_head_state heads[4];
};
static u32 log_m[8], log_v[8], n, kicked;
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 v) {
    (void)pb; log_m[n] = m; log_v[n++] = v; *put += 8;
}
static void nvdisp_pb_kickoff(void *c, u32 put) { (void)c; kicked = put; }
%s
int main(void) {
    static struct nv_rs_kms_device dev;
    int locked;

    /* the channels keep the interlock words: an update that follows an interlocked one has to clear them */
    for (locked = 1; locked >= 0; locked--) {
        n = 0;
        kms_hw_kick_window_update(&dev, 2, NULL, !locked, locked);
        assert(n == 3 && log_m[0] == NVDISP_WIN_SET_INTERLOCK_FLAGS && log_v[0] == (u32)locked);
        assert(log_m[1] == NVDISP_WIN_SET_WINDOW_INTERLOCK_FLAGS && log_v[1] == 1U << 2);
        assert(log_m[2] == NVDISP_WIN_UPDATE && log_v[2] == 1 && kicked == dev.win_put[2]);
        assert(dev.heads[2].hw_win_off == !locked && dev.heads[2].hw_win_off_unconfirmed == !locked);
        n = 0;
        nvdisp_core_update(&dev, 1, locked ? 4 : 0);
        assert(n == 3 && log_m[0] == NVDISP_CORE_SET_INTERLOCK_FLAGS && log_v[0] == 0);
        assert(log_m[1] == NVDISP_CORE_SET_WINDOW_INTERLOCK_FLAGS && log_v[1] == (locked ? 4U : 0U));
        assert(log_m[2] == NVDISP_CORE_UPDATE && log_v[2] == 1);
    }
    return 0;
}
"""


def cut(source, name):
    """The definition of static function `name` (not a forward declaration)."""
    return re.search(r"^static [^;{}]*?\b" + name + r"\([^;{}]*\)\n\{\n.*?^\}\n", source, re.M | re.S).group(0)


def run_harness(code):
    with tempfile.TemporaryDirectory() as tmp:
        (Path(tmp) / "linux").mkdir()
        (Path(tmp) / "shim.h").write_text(SHIM)
        # glibc's own headers use <linux/types.h> and <linux/ioctl.h> too
        for name, uapi in (("types", True), ("ioctl", True), ("list", False), ("mutex", False)):
            (Path(tmp) / f"linux/{name}.h").write_text(
                f"#include_next <linux/{name}.h>\n" * uapi + '#include "../shim.h"\n')
        src, exe = Path(tmp) / "t.c", Path(tmp) / "t"
        src.write_text(code)
        subprocess.run(["cc", "-std=gnu11", "-O1", "-Wall", "-Werror", "-Wno-unused-function", "-pthread",
                        "-I", tmp, "-o", str(exe), str(src)], check=True)
        subprocess.run([str(exe)], check=True, timeout=30)


class KmsLutMapping(unittest.TestCase):
    def test_lut_is_mapped_only_while_filled(self):
        source = MODESET_SOURCE.read_text()
        defines = "".join(re.findall(r"^#define NVDISP_(?:LUT_(?:ENTRIES|OUTPUT_OFF|SIZE|SLOTS)|WIN_(?:ARMED|C37_SET_CONTEXT_DMA_INPUT_LUT|SET_CONTEXT_DMA_ILUT|SET_SURF_(?:HI|LO)_ILUT)) .*\n", source, re.M))
        csc = re.search(r"^static const s32 kms_identity_csc\[12\] = \{.*?^\};\n", source, re.M | re.S).group(0)
        functions = [cut(source, name) for name in (
            "kms_bar1_restore_cursor_del_locked", "kms_bar1_restore_reset_dev_locked", "kms_bar1_quiesce_find_locked",
            "kms_bar1_quiesce_active_locked", "kms_bar1_quiesce_update_locked", "kms_mutex_lock_until",
            "kms_zap_mem_bar1_revokers_until", "kms_commit_mem_bar1_revokers", "kms_restore_mem_bar1_revokers",
            "kms_restore_bar1_until", "kms_revoke_bar1_deadline", "kms_commit_bar1_suspend", "kms_sysmem_prot", "kms_kmap_memory",
            "kms_lut_drop_window", "kms_lut_fill_end", "kms_lut_fill_begin", "kms_lut_store", "kms_lut_entry",
            "kms_windows_compose", "kms_alloc_lut", "kms_identity_ilut_entry", "kms_alloc_luts", "kms_lut_sample", "kms_set_head_color", "kms_head_lut_retired",
            "kms_prepare_head_color", "kms_publish_head_lut",
            "kms_head_program_lut_slot", "kms_release_device_mem_list")]
        quiesce = re.search(r"^static u64 kms_bar1_revoke_pass;.*?^static u64 kms_bar1_quiesce_seq_gen;\n", source,
                            re.M | re.S).group(0) + "static DEFINE_MUTEX(kms_bar1_restore_lock);\n"
        abi = HEADER.with_name("nv_rs_kms_abi.h")
        run_harness("#include <linux/types.h>\n" + defines + LUT_MOCKS % (abi, HEADER) + csc + quiesce
                    + "\n".join(functions) + LUT_MAIN)

    def test_flush_resends_deferred_colour(self):
        run_harness(FLUSH_MOCKS % HEADER.with_name("nv_rs_kms_abi.h")
                    + cut(DRM_SOURCE.read_text(), "nv_rs_crtc_atomic_flush_kms") + FLUSH_MAIN)

    def test_every_update_writes_its_interlock_words(self):
        source = MODESET_SOURCE.read_text()
        helpers = {"CORE": "nvdisp_core_update", "WIN": "kms_hw_kick_window_update"}
        for channel, name in helpers.items():
            pushes = [c for c in re.findall(r"nvdisp_pb_push1\(.*?\);", source, re.S) if f"NVDISP_{channel}_UPDATE," in c]
            self.assertEqual(len(pushes), 1, pushes)
            self.assertIn(pushes[0], cut(source, name))
        defines = "".join(re.findall(r"^#define NVDISP_\w+ .*\n", source, re.M))
        run_harness("#include <linux/types.h>\n" + defines + UPDATE_MAIN % "".join(cut(source, name) for name in helpers.values()))

    def test_legacy_gamma_ramp_starts_as_identity(self):
        run_harness(GAMMA_STORE_MAIN % (HEADER, cut(DRM_SOURCE.read_text(), "nv_rs_crtc_linear_gamma_store")))


if __name__ == "__main__":
    unittest.main()
