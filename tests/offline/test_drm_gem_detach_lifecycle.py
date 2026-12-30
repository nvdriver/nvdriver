#!/usr/bin/env python3
"""Compiled-C regression for DRM GEM lifetime and BAR1 callback teardown during GPU removal."""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
DRM = REPO_ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"


def extract_function(source: str, signature: str) -> str:
    start = source.index(signature)
    open_brace = source.index("{", start)
    depth = 0
    for i in range(open_brace, len(source)):
        if source[i] == "{":
            depth += 1
        elif source[i] == "}":
            depth -= 1
            if depth == 0:
                return source[start : i + 2]
    raise AssertionError(signature)


def cc_cmd():
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
#define WRITE_ONCE(x, v) do { (x) = (v); } while (0)
#define LIST_HEAD(name) struct list_head name; INIT_LIST_HEAD(&name)

struct list_head { struct list_head *next, *prev; };
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    struct list_head *p = h->prev;
    n->prev = p; n->next = h; p->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next;
    e->next->prev = e->prev;
    INIT_LIST_HEAD(e);
}
static inline void list_move_tail(struct list_head *e, struct list_head *h) {
    list_del_init(e);
    list_add_tail(e, h);
}
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member), \
         n = container_of(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, __typeof__(*pos), member))

struct mutex { int locked; };
static inline void mutex_init(struct mutex *m) { m->locked = 0; }
static inline void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = 1; }
static inline void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = 0; }

struct completion { bool done; };
struct page { int unused; };
struct nv_rs_kms_device { int refs; };
struct nv_rs_kms_memory {
    bool is_vidmem;
    struct page **pages;
};
enum nv_rs_gem_kind { NV_RS_GEM_NVKMS = 0, NV_RS_GEM_PRIME_FENCE_CTX = 1 };
struct drm_gem_object { int unused; };
struct nv_rs_gem_object {
    struct drm_gem_object base;
    struct list_head dev_link;
    struct nv_rs_kms_memory *kms_mem;
    enum nv_rs_gem_kind kind;
    bool is_fbdev_client;
    bool tracked;
    bool kms_disowned;
};
struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    struct mutex gem_lock;
    struct list_head gem_list;
    struct completion kms_detached;
    int semsurf_cancels_wq;
    bool kms_close_unconfirmed;
    struct nv_rs_gem_object *gems[4];
};
static struct nv_rs_drm_device *g_dev;

enum ev {
    EV_ZAP,
    EV_DETACH_REVOKER,
    EV_UNMAP_WC,
    EV_DISOWN,
    EV_CLOSE,
    EV_COMPLETE,
    EV_RETAIN,
    EV_RETAINED_CLEAR,
};
static unsigned int g_events[64];
static unsigned int g_nevents;
static void record(enum ev e) {
    assert(g_nevents < 64);
    g_events[g_nevents++] = (unsigned int)e;
}
static void complete_all(struct completion *c) {
    assert(c == &g_dev->kms_detached);
    /* Destructors released by completion must no longer see live video metadata. */
    assert(g_dev->gems[0]->kms_mem == NULL && g_dev->gems[1]->kms_mem == NULL);
    record(EV_COMPLETE);
    c->done = true;
}
static bool saw_before(enum ev a, enum ev b) {
    unsigned int i, pa = 1000, pb = 1000;

    for (i = 0; i < g_nevents; i++) {
        if (g_events[i] == (unsigned int)a && pa == 1000) pa = i;
        if (g_events[i] == (unsigned int)b && pb == 1000) pb = i;
    }
    return pa < pb;
}

static void nv_rs_cancel_device_semsurf_fences(struct nv_rs_drm_device *d) { (void)d; }
static bool nv_rs_semsurf_cancels_idle(struct nv_rs_drm_device *d) { (void)d; return true; }
#define wait_event(wq, cond) do { (void)(wq); (void)(cond); } while (0)
static int nv_rs_kms_srcu;
static void synchronize_srcu(int *srcu) { (void)srcu; }

static void nv_rs_gem_zap_mappings(void *obj) { (void)obj; record(EV_ZAP); }
static void nv_rs_gem_detach_bar1_revoker(struct nv_rs_gem_object *g) { (void)g; record(EV_DETACH_REVOKER); }
static void nv_rs_prime_fence_unmap_bar1(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_fbdev_unmap_bar1(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_gem_unmap_bar1_wc(struct nv_rs_gem_object *g) { (void)g; record(EV_UNMAP_WC); }
static void nv_rs_drm_retain_unconfirmed(struct nv_rs_drm_device *d) { d->kms_close_unconfirmed = true; record(EV_RETAIN); }
static void nv_rs_drm_retained_clear(struct nv_rs_drm_device *d) { (void)d; record(EV_RETAINED_CLEAR); }

static void mock_disown(struct nv_rs_kms_device *kms, struct nv_rs_kms_memory *mem) {
    (void)kms; (void)mem;
    record(EV_DISOWN);
}
static void nv_rs_gem_release_kms(struct nv_rs_gem_object *g, struct nv_rs_kms_device *kms) {
    (void)kms;
    g->kms_mem = NULL;
    record(EV_DISOWN);
}
static int g_close_rc;
static int mock_close(struct nv_rs_kms_device *kms) {
    unsigned int i;

    (void)kms;
    assert(!g_dev->kms_detached.done);
    for (i = 0; i < 4; i++)
        if (g_dev->gems[i] && g_dev->gems[i]->kms_mem &&
            g_dev->gems[i]->kms_mem->is_vidmem)
            assert(g_dev->gems[i]->kms_mem != NULL);
    record(EV_CLOSE);
    return g_close_rc;
}

static struct {
    void (*disown_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
    int (*close_device)(struct nv_rs_kms_device *);
} nv_kms = {
    .disown_memory = mock_disown,
    .close_device = mock_close,
};

__include_detach_mappings__
__include_detach_kms__

static struct nv_rs_kms_device g_kms = { .refs = 1 };
static struct nv_rs_drm_device g_device;
static struct nv_rs_kms_memory g_vidmem1 = { .is_vidmem = true };
static struct nv_rs_kms_memory g_vidmem2 = { .is_vidmem = true };
static struct page *g_pages[1];
static struct nv_rs_kms_memory g_sysmem = { .is_vidmem = false, .pages = g_pages };
static struct nv_rs_gem_object g_gem1, g_gem2, g_sysgem;

static void reset_case(int close_rc) {
    memset(&g_device, 0, sizeof(g_device));
    memset(&g_gem1, 0, sizeof(g_gem1));
    memset(&g_gem2, 0, sizeof(g_gem2));
    memset(&g_sysgem, 0, sizeof(g_sysgem));
    g_dev = &g_device;
    g_nevents = 0;
    g_close_rc = close_rc;
    mutex_init(&g_device.gem_lock);
    INIT_LIST_HEAD(&g_device.gem_list);
    g_device.gems[0] = &g_gem1;
    g_device.gems[1] = &g_gem2;
    g_device.gems[2] = &g_sysgem;
    g_device.kms_dev = &g_kms;
    g_gem1 = (struct nv_rs_gem_object){ .kms_mem = &g_vidmem1, .tracked = true };
    g_gem2 = (struct nv_rs_gem_object){ .kms_mem = &g_vidmem2, .tracked = true };
    g_sysgem = (struct nv_rs_gem_object){ .kms_mem = &g_sysmem, .tracked = true };
    list_add_tail(&g_gem1.dev_link, &g_device.gem_list);
    list_add_tail(&g_gem2.dev_link, &g_device.gem_list);
    list_add_tail(&g_sysgem.dev_link, &g_device.gem_list);
}

static void run_case(int close_rc) {
    reset_case(close_rc);
    nv_rs_drm_detach_kms(&g_device);

    assert(g_device.kms_dev == NULL);
    assert(g_device.kms_detached.done);
    assert(list_empty(&g_device.gem_list));
    assert(saw_before(EV_DETACH_REVOKER, EV_CLOSE));
    assert(saw_before(EV_UNMAP_WC, EV_CLOSE));
    assert(saw_before(EV_DISOWN, EV_CLOSE));
    assert(saw_before(EV_CLOSE, EV_COMPLETE));
    assert(g_gem1.kms_mem == NULL && g_gem2.kms_mem == NULL);
    assert(!g_gem1.tracked && !g_gem2.tracked && !g_sysgem.tracked);
    assert(g_sysgem.kms_disowned);
    if (close_rc == 0) {
        assert(g_device.kms_close_unconfirmed == false);
        assert(saw_before(EV_COMPLETE, EV_RETAINED_CLEAR));
    } else {
        assert(g_device.kms_close_unconfirmed == true);
        for (unsigned int i = 0; i < g_nevents; i++)
            assert(g_events[i] != EV_RETAINED_CLEAR);
    }
}

int main(void)
{
    run_case(0);
    run_case(-16);
    return 0;
}
"""


class TestDrmGemDetachLifecycle(unittest.TestCase):
    def test_detach_detaches_before_close_and_keeps_gems_until_completion(self) -> None:
        source = DRM.read_text(encoding="utf-8")
        detach = extract_function(source, "static void nv_rs_drm_detach_kms(")
        free_object = extract_function(source, "static void nv_rs_gem_free_object(")
        self.assertNotIn("drm_gem_object_get", detach)
        self.assertNotIn("drm_gem_object_put", detach)
        self.assertLess(
            detach.index("nv_rs_gem_detach_bar1_mappings(nv_gem)"),
            detach.index("nv_kms.close_device(kms)"),
        )
        self.assertLess(
            detach.index("nv_kms.close_device(kms)"),
            detach.index("complete_all(&nv_dev->kms_detached)"),
        )
        self.assertIn("if (!kms) {\n\t\tnv_rs_kms_exit(idx);\n\t\twait_for_completion(&nv_dev->kms_detached);",
                      free_object)
        # The generic fbdev branch must declare drm_fb_helper_set_suspend_unlocked().
        generic = source.index("#elif defined(NV_RS_HAVE_DRM_FBDEV_GENERIC_H)")
        branch = source[generic:generic + 180]
        self.assertIn("#include <drm/drm_fb_helper.h>", branch)
        self.assertIn("#include <drm/drm_fbdev_generic.h>", branch)

        harness = HARNESS.replace(
            "__include_detach_mappings__",
            extract_function(source, "static void nv_rs_gem_detach_bar1_mappings("),
        ).replace(
            "__include_detach_kms__",
            extract_function(source, "static void nv_rs_drm_detach_kms("),
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "drm_gem_detach_lifecycle"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=harness,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True, timeout=15, cwd=tmp)


if __name__ == "__main__":
    unittest.main()
