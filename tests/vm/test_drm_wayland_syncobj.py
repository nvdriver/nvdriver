"""Offline C-harness & ABI tests for R620 DRM explicit sync (0x1d/0x1e),
color management (GAMMA_LUT/DEGAMMA_LUT/CTM), and VRR (vrr_capable/VRR_ENABLED).
"""

from __future__ import annotations

import ctypes
from pathlib import Path
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
DRM_SOURCE = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
KMS_ABI_H = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h"
ABI_CHECKER = ROOT / "tools/check_drm_ioctl_abi.py"

def cc_cmd() -> list[str]:
    return [*(shlex.split(os.environ.get("CC", "cc")) or ["cc"]), "-UNDEBUG"]


def extract_function(source: str, signature_prefix: str) -> str:
    """Extract a complete C function definition starting with signature_prefix."""
    pos = 0
    while True:
        start = source.index(signature_prefix, pos)
        open_paren = source.index("(", start)
        depth = 0
        close_paren = -1
        for i in range(open_paren, len(source)):
            ch = source[i]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    close_paren = i
                    break
        if close_paren < 0:
            raise ValueError(f"Unmatched '(' in {signature_prefix}")
        after = source[close_paren + 1 :].lstrip()
        if after.startswith("{"):
            end = source.index("\n}\n", close_paren) + 3
            return source[start:end]
        pos = close_paren + 1



def extract_struct(source: str, struct_prefix: str) -> str:
    start = source.index(struct_prefix)
    end = source.index("\n};\n", start) + 4
    return source[start:end]


SYNCOBJ_MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;

#define O_CLOEXEC 02000000
#define GFP_KERNEL 0
#define NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS 5000U
#define NV_GEM_OBJECT_UNKNOWN 0x7fffffffU
#define NV_RS_HAVE_DRM_SYNCOBJ_TIMELINE 1

#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095)
#define PTR_ERR(p) ((long)(intptr_t)(p))

enum nv_rs_gem_kind {
    NV_RS_GEM_NVKMS = 0,
    NV_RS_GEM_DMABUF = 1,
    NV_RS_GEM_USERMEMORY = 2,
    NV_RS_GEM_FENCE_CTX = 3,
    NV_RS_GEM_PRIME_FENCE_CTX = 4,
};

struct drm_nvidia_semsurf_export_to_syncobj_point_params {
    u32 fence_context_handle;
    u32 syncobj_handle;
    u64 wait_value;
    u64 syncobj_point;
};

struct drm_nvidia_syncobj_get_syncfd_params {
    u32 syncobj_handle;
    s32 fd;
    u64 syncobj_point;
};

struct drm_device { void *dev_private; };
struct drm_file { int unused; };
struct nv_rs_drm_device { void *kms_dev; };
struct drm_gem_object { int refs; };
struct nv_rs_gem_object {
    struct drm_gem_object base;
    enum nv_rs_gem_kind kind;
    void *semsurf;
};
struct dma_fence { int refs; u64 wait_val; bool signaled; bool is_chain; };
struct dma_fence_chain {
    struct dma_fence base;
    int tag;
    struct dma_fence *fence;
    u64 context;
    u64 seqno;
    u64 prev_seqno;
    struct dma_fence *prev;
};
struct drm_syncobj { int refs; struct dma_fence *replaced; struct dma_fence_chain *chain; u64 point; };
struct file { int tag; };
struct sync_file { struct file *file; struct dma_fence *fence; };

static bool modeset = true;
static bool dev_entered = true;
static int enter_balance = 0;
static int chain_alloc_fail = 0;
static int chain_live = 0;
static int fence_create_err = 0;
static int find_fence_err = 0;
static int find_fence_null = 0;
static int unused_fd_err = 0;
static int sync_file_fail = 0;
static int next_fd = 42;
static int put_unused_fd_calls = 0;
static int last_put_unused_fd = -1;
static int fd_install_calls = 0;
static int installed_fd = -1;
static u64 next_chain_ctx = 1;
static struct file fake_file = { .tag = 7 };
static struct sync_file fake_sync_file = { .file = &fake_file, .fence = NULL };

static struct nv_rs_gem_object gem_semsurf = { .base.refs = 1, .kind = NV_RS_GEM_FENCE_CTX, .semsurf = (void *)1 };
static struct nv_rs_gem_object gem_semsurf_null = { .base.refs = 1, .kind = NV_RS_GEM_FENCE_CTX, .semsurf = NULL };
static struct nv_rs_gem_object gem_prime = { .base.refs = 1, .kind = NV_RS_GEM_PRIME_FENCE_CTX, .semsurf = NULL };
static struct nv_rs_gem_object gem_nvkms = { .base.refs = 1, .kind = NV_RS_GEM_NVKMS, .semsurf = NULL };
static struct drm_syncobj test_syncobj = { .refs = 1 };
static struct dma_fence test_fences[16];
static int next_fence_idx = 0;
static struct dma_fence *last_created_fence = NULL;
static int add_point_calls = 0;
static int replace_fence_calls = 0;

static inline struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *d) {
    return (struct nv_rs_drm_device *)d->dev_private;
}
static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *o) {
    return (struct nv_rs_gem_object *)o;
}
static bool drm_dev_enter(struct drm_device *d, int *idx) {
    (void)d;
    if (!dev_entered) return false;
    *idx = 1;
    enter_balance++;
    return true;
}
static void drm_dev_exit(int idx) {
    assert(idx == 1);
    enter_balance--;
}
static int nv_rs_drm_validate_semsurf_export_to_syncobj_point(u8 en, u32 ctx_type, u8 found) {
    if (!en) return -EOPNOTSUPP;
    if (ctx_type != 3U) return -EINVAL;
    if (!found) return -ENOENT;
    return 0;
}
static int nv_rs_drm_validate_syncobj_get_syncfd(u8 en, u8 found) {
    if (!en) return -EOPNOTSUPP;
    if (!found) return -ENOENT;
    return 0;
}
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *f, u32 handle) {
    (void)f;
    struct drm_gem_object *o = NULL;
    if (handle == 10) o = &gem_semsurf.base;
    else if (handle == 11) o = &gem_prime.base;
    else if (handle == 12) o = &gem_nvkms.base;
    else if (handle == 13) o = &gem_semsurf_null.base;
    if (o) o->refs++;
    return o;
}
static void drm_gem_object_put(struct drm_gem_object *o) {
    assert(o && o->refs > 0);
    o->refs--;
}
static struct drm_syncobj *drm_syncobj_find(struct drm_file *f, u32 handle) {
    (void)f;
    if (handle != 20) return NULL;
    test_syncobj.refs++;
    return &test_syncobj;
}
static void drm_syncobj_put(struct drm_syncobj *s) {
    assert(s == &test_syncobj && s->refs > 0);
    s->refs--;
}
static struct dma_fence signaled_stub_fence = { .refs = 1, .signaled = true };
static void *live_chain_allocs[32];
static void live_chain_track(void *p) {
    for (int i = 0; i < 32; i++) {
        if (!live_chain_allocs[i]) { live_chain_allocs[i] = p; return; }
    }
    assert(0 && "live_chain_allocs full");
}
static void live_chain_untrack(void *p) {
    for (int i = 0; i < 32; i++) {
        if (live_chain_allocs[i] == p) { live_chain_allocs[i] = NULL; return; }
    }
    assert(0 && "live_chain_untrack missing");
}
static bool is_valid_test_fence(const struct dma_fence *f) {
    if (!f) return false;
    if (f == &signaled_stub_fence) return true;
    for (int i = 0; i < 16; i++) {
        if (f == &test_fences[i]) return true;
    }
    for (int i = 0; i < 32; i++) {
        if (live_chain_allocs[i] && f == &((const struct dma_fence_chain *)live_chain_allocs[i])->base)
            return true;
    }
    return false;
}
static __attribute__((unused)) void dma_fence_chain_free(struct dma_fence_chain *c);
static void dma_fence_put(struct dma_fence *f) {
    assert(is_valid_test_fence(f) && !IS_ERR(f) && f->refs > 0);
    f->refs--;
    if (f->is_chain && f->refs == 0) {
        struct dma_fence_chain *c = (struct dma_fence_chain *)f;
        if (c->fence) dma_fence_put(c->fence);
        if (c->prev) dma_fence_put(c->prev);
        dma_fence_chain_free(c);
    }
}
static struct dma_fence *nv_rs_create_semsurf_fence(struct nv_rs_gem_object *ctx, u64 wv, u32 to) {
    struct dma_fence *f;
    assert(ctx == &gem_semsurf && to == NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS);
    if (fence_create_err) return ERR_PTR(fence_create_err);
    assert(next_fence_idx < 16);
    f = &test_fences[next_fence_idx++];
    memset(f, 0, sizeof(*f));
    f->refs = 1;
    f->wait_val = wv;
    last_created_fence = f;
    return f;
}
static __attribute__((unused)) void *mock_kzalloc(size_t sz) {
    if (chain_alloc_fail) return NULL;
    void *p = calloc(1, sz);
    assert(p);
    chain_live++;
    live_chain_track(p);
    return p;
}
static __attribute__((unused)) void mock_kfree(void *p) {
    assert(p && chain_live > 0);
    live_chain_untrack(p);
    chain_live--;
    free(p);
}
static __attribute__((unused)) struct dma_fence_chain *dma_fence_chain_alloc(void) {
    return (struct dma_fence_chain *)mock_kzalloc(sizeof(struct dma_fence_chain));
}
static __attribute__((unused)) void dma_fence_chain_free(struct dma_fence_chain *c) {
    mock_kfree(c);
}
#define kzalloc(sz, fl) mock_kzalloc((sz))
#define kfree(p) mock_kfree((p))
/* Mirrors Linux dma_fence_chain_init() sequence/unordered-head rules:
 * - If point > prev->seqno (monotonic): new head has seqno=point, prev_seqno=prev->seqno.
 * - If point <= prev->seqno (unordered, e.g. point 0 after 7): new head inherits
 *   seqno=prev->seqno with prev_seqno=0 so lookup for prev->seqno stops at the new head.
 * - If the syncobj holds a binary fence (s->replaced), link it as c->prev. */
static void drm_syncobj_add_point(struct drm_syncobj *s, struct dma_fence_chain *c,
                                  struct dma_fence *f, u64 point) {
    assert(s == &test_syncobj && c && is_valid_test_fence(f));
    add_point_calls++;
    c->base.refs = 1;
    c->base.is_chain = true;
    c->base.signaled = false;
    c->base.wait_val = point;
    f->refs++; /* syncobj/chain takes its own ref */
    c->fence = f;
    if (s->chain) {
        c->prev = &s->chain->base;
        if (point > s->chain->seqno) {
            c->context = s->chain->context;
            c->seqno = point;
            c->prev_seqno = s->chain->seqno;
        } else {
            /* Linux dma_fence_chain_init(): unordered insertion allocates a new
             * fence context so dma_fence_chain_find_seqno() stops at the context
             * boundary when skipping signaled predecessors. */
            c->context = next_chain_ctx++;
            c->seqno = s->chain->seqno;
            c->prev_seqno = 0;
        }
    } else if (s->replaced) {
        c->prev = s->replaced;
        s->replaced = NULL;
        c->context = next_chain_ctx++;
        c->seqno = point;
        c->prev_seqno = 0;
    } else {
        c->prev = NULL;
        c->context = next_chain_ctx++;
        c->seqno = point;
        c->prev_seqno = 0;
    }
    s->chain = c;
    s->point = c->seqno;
}
static __attribute__((unused)) void drm_syncobj_replace_fence(struct drm_syncobj *s, struct dma_fence *f) {
    assert(s == &test_syncobj && is_valid_test_fence(f));
    replace_fence_calls++;
    f->refs++; /* syncobj takes its own ref */
    s->replaced = f;
}
static struct dma_fence_chain *last_found_chain = NULL;
static bool chain_node_is_signaled(const struct dma_fence_chain *c) {
    const struct dma_fence *cur = c ? &c->base : NULL;
    while (cur) {
        if (cur->is_chain) {
            const struct dma_fence_chain *ch = (const struct dma_fence_chain *)cur;
            if (!ch->fence->signaled) return false;
            cur = ch->prev;
        } else {
            return cur->signaled;
        }
    }
    return true;
}
static bool dma_fence_is_signaled(const struct dma_fence *f) {
    assert(is_valid_test_fence(f));
    if (f->is_chain)
        return chain_node_is_signaled((const struct dma_fence_chain *)f);
    return f->signaled;
}
/* Mirrors Linux drm_syncobj_find_fence() + dma_fence_chain_find_seqno() +
 * dma_fence_chain_walk() (returning the selected chain fence, or a signaled stub). */
static int drm_syncobj_find_fence(struct drm_file *fp, u32 handle, u64 point,
                                  u64 flags, struct dma_fence **out) {
    struct dma_fence_chain *cur;
    (void)fp;
    assert(handle == 20 && flags == 0);
    if (find_fence_err) return find_fence_err;
    if (find_fence_null) { *out = NULL; return 0; }
    if (test_syncobj.chain) {
        if (point == 0) {
            /* Linux drm_syncobj_find_fence(point == 0) returns the syncobj's head fence
             * directly without walking past it to an earlier pending predecessor. */
            cur = test_syncobj.chain;
            last_found_chain = cur;
            cur->base.refs++;
            *out = &cur->base;
            return 0;
        }
        if (test_syncobj.chain->seqno < point)
            return -EINVAL;
        u64 head_ctx = test_syncobj.chain->context;
        struct dma_fence *cur_f = &test_syncobj.chain->base;
        /* Walk down to the chain node covering `point`, skipping signaled chain
         * predecessors only while advancing past higher-seqno nodes AND stopping at any
         * fence-context boundary or non-chain (binary) predecessor (mirrors Linux v6.12
         * dma_fence_chain_find_seqno() + dma_fence_chain_walk()). */
        while (cur_f && cur_f->is_chain) {
            cur = (struct dma_fence_chain *)cur_f;
            if (cur->context != head_ctx || cur->prev_seqno < point)
                break;
            cur_f = cur->prev;
            while (cur_f && cur_f->is_chain &&
                   ((struct dma_fence_chain *)cur_f)->fence->signaled) {
                /* Mirror Linux v6.12 dma_fence_chain_walk(): unlink signaled chain
                 * predecessor from cur->prev and drop its chain reference. */
                struct dma_fence *old_prev = cur_f;
                struct dma_fence *next_prev = ((struct dma_fence_chain *)cur_f)->prev;
                if (next_prev)
                    next_prev->refs++;
                cur->prev = next_prev;
                dma_fence_put(old_prev);
                cur_f = next_prev;
            }
            if (cur_f && !cur_f->is_chain && cur_f->signaled) {
                /* Mirror Linux dma_fence_chain_walk(): unlink signaled non-chain
                 * predecessor from its owning chain node and drop its ref. */
                if (cur->prev == cur_f) {
                    cur->prev = NULL;
                    dma_fence_put(cur_f);
                }
                cur_f = NULL;
            }
        }
        if (!cur_f) {
            last_found_chain = NULL;
            signaled_stub_fence.refs++;
            *out = &signaled_stub_fence;
            return 0;
        }
        last_found_chain = cur_f->is_chain ? (struct dma_fence_chain *)cur_f : NULL;
        cur_f->refs++;
        *out = cur_f;
        return 0;
    }
    if (test_syncobj.replaced) {
        if (point != 0)
            return -EINVAL;
        last_found_chain = NULL;
        test_syncobj.replaced->refs++;
        *out = test_syncobj.replaced;
        return 0;
    }
    /* Linux v6.12 drm_syncobj_find_fence() with no attached fence and flags == 0 returns -EINVAL. */
    last_found_chain = NULL;
    return -EINVAL;
}
static int get_unused_fd_flags(unsigned flags) {
    assert(flags == O_CLOEXEC);
    if (unused_fd_err) return unused_fd_err;
    return next_fd++;
}
static void put_unused_fd(unsigned fd) {
    last_put_unused_fd = (int)fd;
    put_unused_fd_calls++;
}
static struct sync_file *sync_file_create(struct dma_fence *f) {
    assert(is_valid_test_fence(f));
    if (sync_file_fail) return NULL;
    f->refs++;
    fake_sync_file.fence = f;
    return &fake_sync_file;
}
static void fd_install(unsigned fd, struct file *file) {
    assert(file == &fake_file);
    fd_install_calls++;
    installed_fd = (int)fd;
}
"""

SYNCOBJ_CASES = r"""
int main(void) {
    struct nv_rs_drm_device nv_dev = { .kms_dev = (void *)1 };
    struct drm_device dev = { .dev_private = &nv_dev };
    struct drm_file fp = { 0 };
    struct drm_nvidia_semsurf_export_to_syncobj_point_params exp;
    struct drm_nvidia_syncobj_get_syncfd_params get;

    /* 0x1d: dev unplugged -> -ENODEV */
    dev_entered = false;
    memset(&exp, 0, sizeof(exp));
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -ENODEV);
    dev_entered = true;

    /* 0x1d: modeset disabled -> -EOPNOTSUPP */
    modeset = false;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -EOPNOTSUPP);
    modeset = true;

    /* 0x1d: missing or wrong-type fence context -> -EINVAL */
    exp.fence_context_handle = 99;
    exp.syncobj_handle = 20;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -EINVAL);
    exp.fence_context_handle = 11; /* prime fence ctx */
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -EINVAL);
    assert(gem_prime.base.refs == 1);
    exp.fence_context_handle = 12; /* nvkms mem */
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -EINVAL);
    assert(gem_nvkms.base.refs == 1);
    exp.fence_context_handle = 13; /* semsurf kind with NULL backing */
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -EINVAL);
    assert(gem_semsurf_null.base.refs == 1);

    /* 0x1d: missing syncobj -> -ENOENT */
    exp.fence_context_handle = 10;
    exp.syncobj_handle = 999;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -ENOENT);
    assert(gem_semsurf.base.refs == 1);

    /* 0x1d: chain allocation OOM -> -ENOMEM, no fence created */
    exp.syncobj_handle = 20;
    exp.wait_value = 55;
    exp.syncobj_point = 7;
    chain_alloc_fail = 1;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -ENOMEM);
    assert(next_fence_idx == 0 && chain_live == 0 && test_syncobj.refs == 1 && gem_semsurf.base.refs == 1);
    chain_alloc_fail = 0;

    /* 0x1d: fence creation error -> frees chain, never dma_fence_put(ERR_PTR) */
    fence_create_err = -ENOMEM;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == -ENOMEM);
    assert(chain_live == 0 && next_fence_idx == 0 && test_syncobj.refs == 1 && gem_semsurf.base.refs == 1);
    fence_create_err = 0;

    /* 0x1d + 0x1e: monotonic timeline with DISTINCT fences (point 5 signaled, point 10 pending). */
    exp.syncobj_point = 5;
    exp.wait_value = 55;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
    struct dma_fence *f5 = last_created_fence;
    assert(add_point_calls == 1 && replace_fence_calls == 0);
    assert(f5->wait_val == 55 && f5->refs == 1 && chain_live == 1);

    exp.syncobj_point = 10;
    exp.wait_value = 100;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
    struct dma_fence *f10 = last_created_fence;
    assert(f10 != f5 && f10->wait_val == 100 && add_point_calls == 2 && chain_live == 2);

    /* Check point 5 identity while still pending: exported sync-file retains the chain fence. */
    memset(&get, 0, sizeof(get));
    get.syncobj_handle = 20;
    get.syncobj_point = 5;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0 && get.fd >= 42);
    assert(last_found_chain && last_found_chain->fence == f5);
    assert(fake_sync_file.fence == &last_found_chain->base);
    assert(!dma_fence_is_signaled(fake_sync_file.fence));
    dma_fence_put(fake_sync_file.fence);

    /* Export point 10 while both point 5 and point 10 are pending, then signal point 10
     * BEFORE point 5: the exported chain fence in sync-file MUST stay pending until point 5 signals,
     * AND fresh lookups for point 10 or point 0 in that state MUST retain the head chain (not f5)
     * and remain pending! */
    get.syncobj_point = 10;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0 && get.fd >= 43);
    assert(last_found_chain && last_found_chain->fence == f10);
    assert(fake_sync_file.fence == &last_found_chain->base);
    assert(!dma_fence_is_signaled(fake_sync_file.fence) && !chain_node_is_signaled(last_found_chain));
    struct dma_fence *saved_exported = fake_sync_file.fence;
    f10->signaled = true;
    assert(!dma_fence_is_signaled(saved_exported) && !chain_node_is_signaled(last_found_chain));

    /* Fresh lookup of point 10 and point 0 while f10 is signaled and f5 is still pending:
     * Linux v6.12 returns the head chain (f10's node), which stays pending until f5 signals. */
    for (int k = 0; k < 2; k++) {
        get.syncobj_point = (k == 0) ? 10 : 0;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(last_found_chain == test_syncobj.chain && last_found_chain->fence == f10);
        assert(fake_sync_file.fence == &test_syncobj.chain->base);
        assert(!dma_fence_is_signaled(fake_sync_file.fence));
        dma_fence_put(fake_sync_file.fence);
    }

    f5->signaled = true;
    assert(dma_fence_is_signaled(saved_exported));
    dma_fence_put(saved_exported);

    /* Fresh lookup of point 10 AFTER both f5 and f10 signal still retains the head chain
     * (prev_seqno=5 < 10 so lookup stops before walking) and reports signaled. */
    get.syncobj_point = 10;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
    assert(last_found_chain == test_syncobj.chain && last_found_chain->fence == f10);
    assert(fake_sync_file.fence == &test_syncobj.chain->base);
    assert(dma_fence_is_signaled(fake_sync_file.fence));
    dma_fence_put(fake_sync_file.fence);

    /* Clean up the readiness-check chain before testing point-5 pruning independently. */
    dma_fence_put(&test_syncobj.chain->base);
    test_syncobj.chain = NULL;
    assert(chain_live == 0 && f5->refs == 0 && f10->refs == 0);

    /* PRRT_kwDOV-kH5s7FAtl7: Separate point-5 pruning check on a fresh chain BEFORE any
     * head readiness check so Linux v6.12's readiness walk cannot have already pruned point 5.
     * Querying point 5 after signaling it walks past signaled f5p, unlinks & drops the
     * point-5 chain node exactly once, and returns a ready sync-file (signaled stub). */
    {
        exp.syncobj_point = 5;
        exp.wait_value = 56;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        struct dma_fence *f5p = last_created_fence;
        exp.syncobj_point = 10;
        exp.wait_value = 101;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        struct dma_fence *f10p = last_created_fence;
        assert(chain_live == 2 && f5p->refs == 1 && f10p->refs == 1);

        f5p->signaled = true;
        get.syncobj_point = 5;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0 && get.fd >= 44);
        assert(last_found_chain == NULL && fake_sync_file.fence == &signaled_stub_fence);
        assert(dma_fence_is_signaled(fake_sync_file.fence) && chain_node_is_signaled(last_found_chain));
        assert(chain_live == 1 && f5p->refs == 0 && f10p->refs == 1);
        dma_fence_put(fake_sync_file.fence);
        f10p->signaled = true;

        /* Out-of-order point 0 export after point 10 follows stock drm_syncobj_add_point() ->
         * Linux dma_fence_chain_init() creates an unordered head inheriting seqno=10 (never replace_fence). */
        exp.syncobj_point = 0;
        exp.wait_value = 200;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        struct dma_fence *f0 = last_created_fence;
        assert(f0 != f10p && add_point_calls == 5 && replace_fence_calls == 0 && chain_live == 2);
        assert(test_syncobj.chain->seqno == 10 && test_syncobj.chain->prev_seqno == 0);
        get.syncobj_point = 10;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(last_found_chain && last_found_chain->fence == f0);
        assert(fake_sync_file.fence == &last_found_chain->base);
        assert(!dma_fence_is_signaled(fake_sync_file.fence) && !chain_node_is_signaled(last_found_chain));
        f0->signaled = true;
        assert(dma_fence_is_signaled(fake_sync_file.fence) && chain_node_is_signaled(last_found_chain));
        dma_fence_put(fake_sync_file.fence);

        /* Cleanup chain ownership */
        dma_fence_put(&test_syncobj.chain->base);
        test_syncobj.chain = NULL;
        assert(chain_live == 0 && f5p->refs == 0 && f10p->refs == 0 && f0->refs == 0);
    }

    /* Context-boundary lookup regression (Linux v6.12 dma_fence_chain_find_seqno):
     * Insert points 2, 5, 0 (unordered -> new context), 10; signal ONLY point 0;
     * lookup point 2 skips signaled point 0 and MUST stop at point 5 (different
     * context from head 10), never continuing to point 2! */
    {
        struct dma_fence *c2_f, *c5_f, *c0_f, *c10_f;
        struct dma_fence_chain *c5_node;
        exp.syncobj_point = 2;  exp.wait_value = 301;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        c2_f = last_created_fence;
        exp.syncobj_point = 5;  exp.wait_value = 302;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        c5_f = last_created_fence;
        c5_node = test_syncobj.chain;
        exp.syncobj_point = 0;  exp.wait_value = 303;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        c0_f = last_created_fence;
        exp.syncobj_point = 10; exp.wait_value = 304;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        c10_f = last_created_fence;
        assert(test_syncobj.chain->context != c5_node->context);
        c0_f->signaled = true;
        get.syncobj_point = 2;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(last_found_chain == c5_node && last_found_chain->fence == c5_f);
        assert(fake_sync_file.fence == &c5_node->base);
        assert(!dma_fence_is_signaled(fake_sync_file.fence));
        dma_fence_put(fake_sync_file.fence);
        dma_fence_put(&test_syncobj.chain->base);
        test_syncobj.chain = NULL;
        assert(chain_live == 0 && c2_f->refs == 0 && c5_f->refs == 0 && c0_f->refs == 0 && c10_f->refs == 0);
    }

    /* 0x1e: dev unplugged & modeset disabled */
    memset(&get, 0, sizeof(get));
    dev_entered = false;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -ENODEV);
    dev_entered = true;
    modeset = false;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EOPNOTSUPP);
    modeset = true;

    /* 0x1e: missing syncobj -> -ENOENT */
    get.syncobj_handle = 999;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -ENOENT);

    /* 0x1e: empty syncobj (no attached fence, flags == 0) fails with -EINVAL */
    get.syncobj_handle = 20;
    get.syncobj_point = 0;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EINVAL);
    assert(test_syncobj.refs == 1);

    /* 0x1e (PRRT_kwDOV-kH5s7FAtmC): second-lookup find_fence error (-ENOENT) propagates
     * unchanged and NULL fence returns -EINVAL; neither modifies get.fd nor reserves/installs an FD. */
    {
        int next_fd_before = next_fd;
        int put_before = put_unused_fd_calls;
        int inst_before = fd_install_calls;

        get.syncobj_point = 7;
        get.fd = 7777;
        find_fence_err = -ENOENT;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -ENOENT);
        assert(get.fd == 7777 && next_fd == next_fd_before &&
               put_unused_fd_calls == put_before && fd_install_calls == inst_before);
        assert(test_syncobj.refs == 1 && test_fences[0].refs == 0);
        find_fence_err = 0;

        get.fd = 8888;
        find_fence_null = 1;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EINVAL);
        assert(get.fd == 8888 && next_fd == next_fd_before &&
               put_unused_fd_calls == put_before && fd_install_calls == inst_before);
        find_fence_null = 0;
    }

    /* Install a real binary fence on the syncobj and look it up at point 0 for the
     * FD-allocation failure cases and the happy path. */
    struct dma_fence *bin = &test_fences[15];
    memset(bin, 0, sizeof(*bin));
    bin->refs = 1;
    drm_syncobj_replace_fence(&test_syncobj, bin);
    dma_fence_put(bin); /* syncobj now holds the sole reference (refs == 1) */
    assert(bin->refs == 1);
    get.syncobj_point = 0;

    /* 0x1e: get_unused_fd failure & sync_file_create failure leave binary fence refcount unchanged */
    unused_fd_err = -EMFILE;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EMFILE);
    assert(bin->refs == 1 && test_syncobj.refs == 1);
    unused_fd_err = 0;

    {
        int expected_fd = next_fd;
        int put_before = put_unused_fd_calls;
        int inst_before = fd_install_calls;
        get.fd = 1234;
        last_put_unused_fd = -1;
        sync_file_fail = 1;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -ENOMEM);
        assert(put_unused_fd_calls == put_before + 1 && last_put_unused_fd == expected_fd);
        assert(fd_install_calls == inst_before && get.fd == 1234);
        assert(bin->refs == 1 && test_syncobj.refs == 1);
        sync_file_fail = 0;
    }

    /* 0x1e: happy path installs the reserved FD once without releasing it and retains the binary fence */
    {
        int expected_fd = next_fd;
        int put_before = put_unused_fd_calls;
        int inst_before = fd_install_calls;
        get.fd = -1;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(next_fd == expected_fd + 1);
        assert(fd_install_calls == inst_before + 1 && installed_fd == expected_fd);
        assert(get.fd == expected_fd && put_unused_fd_calls == put_before);
        assert(fake_sync_file.fence == bin);
        assert(bin->refs == 2 && test_syncobj.refs == 1 && enter_balance == 0);
        dma_fence_put(fake_sync_file.fence);
        assert(bin->refs == 1);
        dma_fence_put(test_syncobj.replaced);
        test_syncobj.replaced = NULL;
        assert(bin->refs == 0);
    }

    /* Adding a timeline point onto a syncobj with an unsignaled binary predecessor
     * preserves the binary dependency: signaling point 7 first leaves the exported
     * sync-file pending until the binary predecessor also signals. */
    {
        struct dma_fence *bin_prev = &test_fences[14];
        struct dma_fence *f7;
        memset(bin_prev, 0, sizeof(*bin_prev));
        bin_prev->refs = 1;
        drm_syncobj_replace_fence(&test_syncobj, bin_prev);
        dma_fence_put(bin_prev);
        assert(bin_prev->refs == 1);

        exp.syncobj_point = 7;
        exp.wait_value = 700;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        f7 = last_created_fence;
        assert(test_syncobj.replaced == NULL && test_syncobj.chain &&
               test_syncobj.chain->prev == bin_prev && bin_prev->refs == 1);

        get.syncobj_point = 7;
        get.fd = -1;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(fake_sync_file.fence == &test_syncobj.chain->base);
        f7->signaled = true;
        assert(!dma_fence_is_signaled(fake_sync_file.fence));
        bin_prev->signaled = true;
        assert(dma_fence_is_signaled(fake_sync_file.fence));
        dma_fence_put(fake_sync_file.fence);
        dma_fence_put(&test_syncobj.chain->base);
        test_syncobj.chain = NULL;
        assert(chain_live == 0 && f7->refs == 0 && bin_prev->refs == 0);
    }

    /* Two-point binary-predecessor walk regression (PRRT_kwDOV-kH5s7EvCdR):
     * attach a pending binary fence, add points 7 and 10, signal ONLY point 7's child,
     * then perform a fresh lookup of point 7 -> walking past signaled point 7 MUST
     * return the pending binary predecessor (not signaled_stub_fence) and stay pending
     * until bin_prev signals. */
    {
        struct dma_fence *bin_prev = &test_fences[13];
        struct dma_fence *f7, *f10;
        memset(bin_prev, 0, sizeof(*bin_prev));
        bin_prev->refs = 1;
        drm_syncobj_replace_fence(&test_syncobj, bin_prev);
        dma_fence_put(bin_prev);
        assert(bin_prev->refs == 1);

        exp.syncobj_point = 7;
        exp.wait_value = 707;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        f7 = last_created_fence;
        exp.syncobj_point = 10;
        exp.wait_value = 710;
        assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
        f10 = last_created_fence;

        f7->signaled = true;
        get.syncobj_point = 7;
        get.fd = -1;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(last_found_chain == NULL && fake_sync_file.fence == bin_prev);
        assert(!dma_fence_is_signaled(fake_sync_file.fence));
        assert(bin_prev->refs == 2);
        bin_prev->signaled = true;
        assert(dma_fence_is_signaled(fake_sync_file.fence));
        dma_fence_put(fake_sync_file.fence);
        assert(bin_prev->refs == 1);
        /* PRRT_kwDOV-kH5s7E1M9C + PRRT_kwDOV-kH5s7E14RI: fresh lookup of point 7 AFTER bin_prev
         * signals (with point 10 still pending) unlinks bin_prev (dropping its ref to 0) and
         * returns signaled_stub_fence! */
        get.syncobj_point = 7;
        get.fd = -1;
        assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
        assert(last_found_chain == NULL && fake_sync_file.fence == &signaled_stub_fence);
        assert(dma_fence_is_signaled(fake_sync_file.fence));
        assert(bin_prev->refs == 0);
        dma_fence_put(fake_sync_file.fence);
        dma_fence_put(&test_syncobj.chain->base);
        test_syncobj.chain = NULL;
        assert(chain_live == 0 && f7->refs == 0 && f10->refs == 0 && bin_prev->refs == 0);
    }
    return 0;
}
"""

COLOR_VRR_MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;

#define noinline
#define DRM_FORMAT_MOD_INVALID UINT64_MAX
#define NV_RS_KMS_LUT_MAX_ENTRIES 1024U
#define NV_RS_KMS_MAX_CONNECTORS 4
#define pr_warn_ratelimited(...) ((void)0)
#define usleep_range(a, b) ((void)0)
#define spin_lock_irqsave(l, f) do { (*(l))++; (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { assert(*(l) > 0); (*(l))--; (void)(f); } while (0)

struct drm_color_lut { u16 red, green, blue, reserved; };
struct drm_color_ctm { u64 matrix[9]; };
struct drm_property_blob { size_t length; void *data; };

struct nv_rs_kms_lut_entry { u16 red, green, blue, reserved; };
struct nv_rs_kms_color_state {
    u32 head;
    u8 degamma_enabled;
    u8 gamma_enabled;
    u8 ctm_enabled;
    u8 pad;
    u32 degamma_len;
    u32 gamma_len;
    const struct nv_rs_kms_lut_entry *degamma_lut;
    const struct nv_rs_kms_lut_entry *gamma_lut;
    s32 ctm_csc[3][4];
};
struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing, vrr_enabled, out_applied, out_scanout_applied, out_color_applied;
    u16 vrr_min_hz;
    struct nv_rs_kms_mode_timings mode;
    void *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format;
    u64 fb_modifier;
    u32 fb_offset;
    u32 src_x, src_y, src_w, src_h;
    void *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    const struct nv_rs_kms_color_state *color;
};
struct nv_rs_kms_connector_info { u32 dpy_id, type, sor_index; };
struct drm_display_mode {
    u32 clock, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct drm_format_info { u32 format; };
struct drm_framebuffer {
    struct { u32 id; } base;
    int refs;
    u32 width, height;
    u32 pitches[4];
    u32 offsets[4];
    u64 modifier;
    const struct drm_format_info *format;
};
static inline void drm_framebuffer_get(struct drm_framebuffer *fb) { if (fb) fb->refs++; }
static inline void drm_framebuffer_put(struct drm_framebuffer *fb) { if (fb) fb->refs--; }
struct sg_table { unsigned int nents; void *sgl; };
struct drm_device { void *dev_private; int event_lock; };
struct drm_plane_state { struct drm_framebuffer *fb; bool visible; s32 crtc_x, crtc_y; u32 crtc_w, crtc_h; u32 src_x, src_y, src_w, src_h; };
struct drm_plane { struct drm_plane_state *state; };
struct drm_crtc_state;
struct drm_crtc { struct drm_device *dev; struct drm_plane *primary, *cursor; struct drm_crtc_state *state; };
struct drm_connector_state { struct drm_crtc *crtc; };
struct drm_connector { struct drm_connector_state *state; };
#include <stddef.h>
struct completion { int done; int released; };
struct dma_fence { int err; int signaled; int refs; };
struct drm_pending_event {
    struct completion *completion;
    void (*completion_release)(struct completion *);
    struct dma_fence *fence;
    void *file_priv;
};
struct drm_pending_vblank_event { struct drm_pending_event base; };
static inline void complete_all(struct completion *c) { c->done++; }
static inline void dma_fence_set_error(struct dma_fence *f, int err) { f->err = err; }
static inline void dma_fence_signal(struct dma_fence *f) { f->signaled++; }
static inline void dma_fence_put(struct dma_fence *f) { f->refs--; }
static void mock_comp_release(struct completion *c) { c->released++; }
struct work_struct { void (*func)(struct work_struct *); };
struct delayed_work { struct work_struct work; };
#define INIT_DELAYED_WORK(dw, fn) do { (dw)->work.func = (fn); } while (0)
static void *nv_rs_fence_wq = (void *)1;
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) (x)
#define msecs_to_jiffies(ms) (ms)
static int color_retry_queued = 0;
static int event_sent_calls = 0;
static int event_canceled_calls = 0;
static void *last_queued_wq = NULL;
static struct delayed_work *last_queued_dwork = NULL;
static struct delayed_work *watched_color_dwork = NULL;
static struct delayed_work *last_queued_color_dwork = NULL;
static void *last_queued_color_wq = NULL;
static int color_dwork_queued = 0;
static struct delayed_work *watched_flip_dwork = NULL;
static struct delayed_work *last_queued_flip_dwork = NULL;
static void *last_queued_flip_wq = NULL;
static int flip_dwork_queued = 0;
static const struct dma_fence *watched_queue_fence = NULL;
static int watched_queue_fence_signaled = -1;
static int watched_queue_fence_err = 0;
static int watched_queue_fence_refs = -1;
static inline bool mod_delayed_work(void *wq, struct delayed_work *dw, unsigned long d) {
    (void)d;
    last_queued_wq = wq;
    last_queued_dwork = dw;
    if (watched_color_dwork && dw == watched_color_dwork) {
        last_queued_color_wq = wq;
        last_queued_color_dwork = dw;
        color_dwork_queued++;
    }
    if (watched_flip_dwork && dw == watched_flip_dwork) {
        last_queued_flip_wq = wq;
        last_queued_flip_dwork = dw;
        flip_dwork_queued++;
    }
    if (watched_queue_fence) {
        watched_queue_fence_signaled = watched_queue_fence->signaled;
        watched_queue_fence_err = watched_queue_fence->err;
        watched_queue_fence_refs = watched_queue_fence->refs;
    }
    color_retry_queued++;
    return true;
}
static inline bool queue_delayed_work(void *wq, struct delayed_work *dw, unsigned long d) {
    (void)d;
    last_queued_wq = wq;
    last_queued_dwork = dw;
    color_retry_queued++;
    return true;
}
static inline bool cancel_delayed_work_sync(struct delayed_work *dw) {
    (void)dw; return false;
}
static struct drm_property_blob *drm_property_blob_get(struct drm_property_blob *b) { return b; }
static void drm_property_blob_put(struct drm_property_blob *b) { (void)b; }
static void drm_event_cancel_free(struct drm_device *d, struct drm_pending_event *e) {
    /* Linux drm_event_cancel_free() acquires dev->event_lock internally! */
    assert(d->event_lock == 0);
    (void)e;
    event_canceled_calls++;
}
struct drm_crtc_state {
    bool enable, active, active_changed, async_flip, vrr_enabled, color_mgmt_changed;
    struct drm_display_mode adjusted_mode;
    struct drm_property_blob *degamma_lut;
    struct drm_property_blob *ctm;
    struct drm_property_blob *gamma_lut;
    struct drm_pending_vblank_event *event;
};
typedef struct { struct drm_crtc_state crtc_state; bool needs_modeset; } nv_rs_drm_atomic_state_t;

static bool nv_rs_drm_exiting = false;
static struct work_struct *mock_current_work = NULL;
static inline struct work_struct *current_work(void) { return mock_current_work; }
static struct drm_plane_state *mock_old_primary_ps = NULL;
#define NV_RS_CRTC_MAX_PENDING_FLIP_FBS 4U
struct nv_rs_drm_crtc {
    struct drm_crtc base;
    u32 head;
    int cursor_lock;
    u32 hw_cursor_fb_id;
    bool vrr_enabled;
    bool vrr_submitted;
    bool color_mgmt_supported;
    bool color_dirty;
    u64 color_dirty_gen;
    u64 pending_color_gen;
    bool degamma_lut_enabled;
    bool gamma_lut_enabled;
    bool ctm_enabled;
    u32 degamma_lut_len;
    u32 gamma_lut_len;
    s32 ctm_csc[3][4];
    u64 color_seq;
    struct drm_pending_vblank_event *pending_color_event;
    struct nv_rs_kms_color_state pending_color_req;
    struct drm_property_blob *pending_degamma_blob;
    struct drm_property_blob *pending_gamma_blob;
    struct delayed_work color_retry_work;
    u32 color_retry_attempts;
    bool pending_color_valid;
    struct drm_pending_vblank_event *pending_flip_event;
    struct drm_framebuffer *hw_scanout_fb;
    bool pending_detach_confirmed;
    struct drm_framebuffer *pending_flip_old_fbs[NV_RS_CRTC_MAX_PENDING_FLIP_FBS];
    u32 pending_flip_old_fb_count;
    struct delayed_work flip_latch_work;
};
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct nv_rs_kms_connector_info info;
    int vrr_lock;
    bool vrr_capable;
    u16 vrr_min_hz, vrr_max_hz;
};
struct nv_rs_kms_memory { u8 is_vidmem; };
struct pci_dev { int dev; };
#define DMA_TO_DEVICE 1
static inline void dma_sync_sgtable_for_device(int *dev, struct sg_table *sgt, int dir) {
    (void)dev; (void)sgt; (void)dir;
}
struct nv_rs_drm_device {
    void *kms_dev;
    struct pci_dev *pdev;
    u32 num_heads;
    u32 num_connectors;
    bool mode_config_inited;
    bool removing;
    struct delayed_work vrr_reconcile_work;
    struct nv_rs_drm_crtc crtcs[2];
    struct nv_rs_drm_connector connectors[NV_RS_KMS_MAX_CONNECTORS];
};
struct nv_rs_gem_object {
    int kind;
    struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
    struct sg_table *fbdev_sgt;
};
struct nv_rs_drm_fb { struct drm_framebuffer base; struct nv_rs_gem_object *nv_gem; bool has_modifier; };
#define NV_RS_GEM_DMABUF 1
#define sg_dma_address(x) 0ULL
#define to_nv_drm_dev(d) ((struct nv_rs_drm_device *)(d)->dev_private)
#define to_nv_crtc(c) ((struct nv_rs_drm_crtc *)(c))
#define to_nv_fb(f) ((struct nv_rs_drm_fb *)(f))
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc_state)
#define drm_atomic_get_new_plane_state(s, p) ((void)(s), (p) ? (p)->state : NULL)
#define drm_atomic_get_old_plane_state(s, p) ((void)(s), mock_old_primary_ps ? mock_old_primary_ps : ((p) ? (p)->state : NULL))
#define drm_atomic_get_new_connector_state(s, c) ((void)(s), (c) ? (c)->state : NULL)
#define drm_atomic_crtc_needs_modeset(cs) (g_needs_modeset)
static bool nv_rs_drm_pclk_exceeds_31bit_limit(const struct nv_rs_drm_device *d, int clk) {
    (void)d; (void)clk; return false;
}
static void nv_rs_fill_commit_audio_eld(struct nv_rs_drm_connector *c, struct nv_rs_kms_head_commit *cm) {
    (void)c; (void)cm;
}
static bool nv_rs_async_flip_fb_programmable(struct nv_rs_drm_device *d, struct drm_plane_state *ps) {
    (void)d; (void)ps; return true;
}
static void nv_rs_drm_mode_to_kms_timings(const struct drm_display_mode *m,
                                          struct nv_rs_kms_mode_timings *t) {
    (void)m; memset(t, 0, sizeof(*t));
}
#define drm_crtc_vblank_off(c) (vblank_off_calls++)
#define drm_crtc_vblank_get(c) 1
static struct drm_pending_vblank_event *last_sent_event = NULL;
static struct drm_pending_vblank_event *last_armed_event = NULL;
static int event_armed_calls = 0;
static const struct dma_fence *watched_fence = NULL;
static int watched_fence_signaled_at_send = -1;
static int watched_fence_err_at_send = 0;
static void mock_complete_vblank_event(struct drm_pending_vblank_event *e) {
    if (watched_fence) {
        watched_fence_signaled_at_send = watched_fence->signaled;
        watched_fence_err_at_send = watched_fence->err;
    }
    if (e && e->base.completion) {
        struct completion *comp = e->base.completion;
        void (*comp_release)(struct completion *) = e->base.completion_release;
        e->base.completion = NULL;
        e->base.completion_release = NULL;
        complete_all(comp);
        if (comp_release)
            comp_release(comp);
    }
}
static void mock_arm_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e) {
    (void)c;
    event_armed_calls++;
    last_armed_event = e;
    mock_complete_vblank_event(e);
}
static void mock_send_vblank_event(struct drm_crtc *c, struct drm_pending_vblank_event *e) {
    (void)c;
    event_sent_calls++;
    last_sent_event = e;
    mock_complete_vblank_event(e);
}
#define drm_crtc_arm_vblank_event(c, e) mock_arm_vblank_event((c), (e))
#define drm_crtc_send_vblank_event(c, e) mock_send_vblank_event((c), (e))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define WRITE_ONCE(x, val) ((x) = (val))

static bool g_needs_modeset = false;
static int vblank_off_calls = 0;
static struct nv_rs_kms_head_commit last_commit;
static bool last_commit_had_color = false;
static struct nv_rs_kms_color_state last_commit_color;
static int commit_calls = 0;
static int mock_commit_rc = 0;
static u8 mock_commit_applied = 0;
static u8 mock_commit_scanout_applied = 1;
static u8 mock_commit_color_applied = 0;
static struct nv_rs_kms_color_state last_color;
static int set_lut_calls = 0;
static int mock_set_lut_rc = 0;

static int mock_commit_calls_left_applied = 0;
static int mock_commit_calls_left_scanout = 0;
static int mock_commit_head(void *dev, struct nv_rs_kms_head_commit *c) {
    (void)dev;
    if (mock_commit_calls_left_applied > 0) {
        c->out_applied = 1;
        mock_commit_calls_left_applied--;
    } else {
        c->out_applied = mock_commit_applied;
    }
    if (mock_commit_calls_left_scanout > 0) {
        c->out_scanout_applied = 1;
        mock_commit_calls_left_scanout--;
    } else {
        c->out_scanout_applied = mock_commit_scanout_applied;
    }
    c->out_color_applied = (c->color != NULL && mock_commit_color_applied != 0) ? 1 : 0;
    last_commit_had_color = (c->color != NULL);
    if (c->color != NULL)
        last_commit_color = *c->color;
    else
        memset(&last_commit_color, 0, sizeof(last_commit_color));
    last_commit = *c;
    last_commit.color = NULL; /* Never retain a pointer to caller's stack-local staged_color. */
    commit_calls++;
    return mock_commit_rc;
}
static int mock_set_lut(void *dev, const struct nv_rs_kms_color_state *c) {
    (void)dev;
    last_color = *c;
    set_lut_calls++;
    return mock_set_lut_rc;
}
static int mock_poll_win_idle_rc = 0;
static int mock_poll_win_idle(void *dev, u32 head) {
    (void)dev; (void)head;
    return mock_poll_win_idle_rc;
}
static struct {
    int (*commit_head)(void *, struct nv_rs_kms_head_commit *);
    int (*validate_mode)(void *, u32, u32, u32, const struct nv_rs_kms_mode_timings *, u32);
    int (*set_lut)(void *, const struct nv_rs_kms_color_state *);
    int (*poll_win_idle)(void *, u32);
} nv_kms = { mock_commit_head, NULL, mock_set_lut, mock_poll_win_idle };

static int nv_rs_drm_validate_color_mgmt(u64 deg, u64 ctm, u64 gam) {
    if (deg && ((deg % 8) != 0 || (deg / 8) > 1024)) return -EINVAL;
    if (ctm && ctm != 72) return -EINVAL;
    if (gam && ((gam % 8) != 0 || (gam / 8) > 1024)) return -EINVAL;
    return 0;
}
static int nv_rs_drm_ctm_to_csc(const u64 *m, s32 *out) {
    for (int r = 0; r < 3; r++) {
        for (int c = 0; c < 3; c++) {
            u64 v = m[r * 3 + c];
            bool neg = (v & (1ULL << 63)) != 0;
            u64 mag = v & ~(1ULL << 63);
            u64 scaled = mag >> 16;
            if (neg ? (scaled > 0x00100000ULL) : (scaled > 0x000fffffULL))
                return -EINVAL;
            out[r * 4 + c] = neg ? -(s32)scaled : (s32)scaled;
        }
        out[r * 4 + 3] = 0;
    }
    return 0;
}
"""

COLOR_VRR_CASES = r"""
int main(void) {
    struct nv_rs_drm_device nv_dev;
    struct drm_device dev = { .dev_private = &nv_dev };
#define nv_crtc (nv_dev.crtcs[0])
    struct drm_connector_state conn_state = { .crtc = &nv_crtc.base };
    nv_rs_drm_atomic_state_t st;
    struct drm_color_lut lut256[256];
    struct drm_color_ctm ctm;
    struct drm_property_blob gam_blob = { .length = sizeof(lut256), .data = lut256 };
    struct drm_property_blob bad_lut_blob = { .length = 1025 * sizeof(struct drm_color_lut), .data = lut256 };
    struct drm_property_blob ctm_blob = { .length = sizeof(ctm), .data = &ctm };
    struct drm_property_blob bad_ctm_blob = { .length = 64, .data = &ctm };

    memset(&nv_dev, 0, sizeof(nv_dev));
    memset(&st, 0, sizeof(st));
    memset(lut256, 0, sizeof(lut256));
    memset(&ctm, 0, sizeof(ctm));
    ctm.matrix[0] = 1ULL << 32;            /* R = 1.0 */
    ctm.matrix[4] = 3ULL << 30;            /* G = 0.75 */
    ctm.matrix[8] = 1ULL << 31;            /* B = 0.5 */

    nv_dev.kms_dev = (void *)1;
    nv_dev.num_connectors = 1;
    nv_dev.connectors[0].base.state = &conn_state;
    INIT_DELAYED_WORK(&nv_crtc.color_retry_work, nv_rs_crtc_color_retry_work_fn);
    INIT_DELAYED_WORK(&nv_crtc.flip_latch_work, nv_rs_crtc_flip_latch_work_fn);
    watched_color_dwork = &nv_crtc.color_retry_work;
    watched_flip_dwork = &nv_crtc.flip_latch_work;
    nv_dev.connectors[0].info.dpy_id = 0x100;
    nv_dev.connectors[0].info.type = 1; /* DP */
    nv_dev.connectors[0].info.sor_index = 2;
    nv_dev.connectors[0].vrr_capable = true;
    nv_dev.connectors[0].vrr_min_hz = 48;
    nv_crtc.base.dev = &dev;
    nv_crtc.head = 1;
    nv_crtc.color_mgmt_supported = true;
    init_crtc_color_work_from_prod(&nv_dev, 0U);
    assert(nv_crtc.color_retry_work.work.func != NULL);

    /* Valid color mgmt + VRR_ENABLED=1 passes atomic_check */
    st.crtc_state.enable = true;
    st.crtc_state.active = true;
    st.crtc_state.vrr_enabled = true;
    st.crtc_state.color_mgmt_changed = true;
    st.crtc_state.adjusted_mode.hdisplay = 2560;
    st.crtc_state.adjusted_mode.vdisplay = 1440;
    st.crtc_state.adjusted_mode.clock = 592000;
    st.crtc_state.gamma_lut = &gam_blob;
    st.crtc_state.ctm = &ctm_blob;
    assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == 0);

    /* Reject oversized LUT, invalid CTM size, and valid-size out-of-range (+16.0) CTM */
    st.crtc_state.gamma_lut = &bad_lut_blob;
    assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == -EINVAL);
    st.crtc_state.gamma_lut = &gam_blob;
    {
        struct drm_color_ctm oob_ctm;
        struct drm_property_blob oob_ctm_blob = { .length = sizeof(oob_ctm), .data = &oob_ctm };
        memset(&oob_ctm, 0, sizeof(oob_ctm));
        oob_ctm.matrix[0] = 16ULL << 32; /* +16.0 overflows CSC11 S4.16 max (+0x0fffff) */
        st.crtc_state.ctm = &oob_ctm_blob;
        assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == -EINVAL);
        st.crtc_state.ctm = &ctm_blob;
        assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == 0);
    }
    st.crtc_state.gamma_lut = &gam_blob;
    st.crtc_state.ctm = &bad_ctm_blob;
    assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == -EINVAL);
    st.crtc_state.ctm = &ctm_blob;

    /* Failed head commit MUST NOT update vrr_enabled or cached color state, and MUST keep color_dirty! */
    mock_commit_rc = -EIO;
    mock_commit_scanout_applied = 0;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(commit_calls == 1 && !nv_crtc.vrr_enabled && set_lut_calls == 0);
    assert(nv_crtc.color_dirty && nv_crtc.color_seq == 0 && !nv_crtc.gamma_lut_enabled);

    /* Failed set_lut MUST NOT publish cached color state or clear color_dirty! */
    mock_commit_rc = 0;
    mock_commit_scanout_applied = 1;
    mock_set_lut_rc = -EOPNOTSUPP;
    st.crtc_state.color_mgmt_changed = false; /* retry relies on persisted color_dirty! */
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(commit_calls == 2 && last_commit.vrr_enabled == 1 && last_commit.vrr_min_hz == 48 && nv_crtc.vrr_enabled);
    assert(set_lut_calls == 1 && nv_crtc.color_dirty && nv_crtc.color_seq == 0 && !nv_crtc.gamma_lut_enabled);

    /* Next retry succeeds: publishes cached color state & clears color_dirty */
    mock_set_lut_rc = 0;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(commit_calls == 3 && set_lut_calls == 2 && last_color.head == 1);
    assert(last_color.gamma_enabled == 1 && last_color.gamma_len == 256);
    assert(last_color.degamma_enabled == 0 && last_color.ctm_enabled == 1);
    assert(last_color.ctm_csc[0][0] == 0x10000);
    assert(last_color.ctm_csc[1][1] == 0x0c000);
    assert(last_color.ctm_csc[2][2] == 0x08000);
    assert(last_color.ctm_csc[0][3] == 0 && last_color.ctm_csc[1][3] == 0 && last_color.ctm_csc[2][3] == 0);
    assert(nv_crtc.gamma_lut_enabled && nv_crtc.ctm_enabled && nv_crtc.color_seq == 1 && !nv_crtc.color_dirty);

    /* Non-VRR connector: atomic_check still succeeds, effective vrr_enabled clamped to 0 */
    nv_dev.connectors[0].vrr_capable = false;
    st.crtc_state.color_mgmt_changed = false;
    assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == 0);
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(commit_calls == 4 && last_commit.vrr_enabled == 0 && last_commit.vrr_min_hz == 0 && !nv_crtc.vrr_enabled);
    assert(set_lut_calls == 2); /* clean color_dirty does not re-issue set_lut */

    /* NULL blobs reset color mgmt cleanly when set_lut succeeds */
    st.crtc_state.color_mgmt_changed = true;
    st.crtc_state.gamma_lut = NULL;
    st.crtc_state.ctm = NULL;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(set_lut_calls == 3 && !nv_crtc.gamma_lut_enabled && !nv_crtc.ctm_enabled && nv_crtc.color_seq == 2 && !nv_crtc.color_dirty);

    /* Output switch applied (out_applied=1, out_scanout_applied=1) with outgoing VRR teardown error (-EIO)
     * MUST STILL apply new color state to the switched output; unapplied -EIO stays blocked! */
    st.crtc_state.color_mgmt_changed = true;
    st.crtc_state.ctm = &ctm_blob;
    mock_commit_rc = -EIO;
    mock_commit_applied = 0;
    mock_commit_scanout_applied = 0;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(set_lut_calls == 3 && nv_crtc.color_dirty && !nv_crtc.ctm_enabled);
    mock_commit_applied = 1;
    mock_commit_scanout_applied = 1;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(set_lut_calls == 4 && !nv_crtc.color_dirty && nv_crtc.ctm_enabled);
    mock_commit_rc = 0;
    mock_commit_applied = 0;
    mock_commit_scanout_applied = 0;

    /* Earlier -EBUSY attempt setting out_scanout_applied=1 MUST persist across later -EBUSY
     * retries that report out_scanout_applied=0 so color updates still run; conversely,
     * Core-only submission (out_applied=1, out_scanout_applied=0) MUST NOT set vrr_enabled
     * or clear color_dirty! */
    st.crtc_state.color_mgmt_changed = true;
    nv_crtc.vrr_enabled = false;
    nv_dev.connectors[0].vrr_capable = true;
    mock_commit_rc = -EBUSY;
    mock_commit_applied = 0;
    mock_commit_scanout_applied = 0;
    mock_commit_calls_left_applied = 1;
    mock_commit_calls_left_scanout = 0;
    int commits_before_core_only = commit_calls;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(commit_calls == commits_before_core_only + 3);
    assert(set_lut_calls == 4 && nv_crtc.color_dirty && !nv_crtc.vrr_enabled);

    mock_commit_calls_left_applied = 1;
    mock_commit_calls_left_scanout = 1;
    int commits_before_ebusy = commit_calls;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(commit_calls == commits_before_ebusy + 3);
    assert(set_lut_calls == 5 && !nv_crtc.color_dirty && nv_crtc.vrr_enabled);
    mock_commit_rc = 0;
    mock_commit_calls_left_applied = 0;
    mock_commit_calls_left_scanout = 0;

    /* Physical head returning 0 with out_applied=1, out_scanout_applied=0 (e.g. missing Window
     * channel) MUST NOT treat scanout as applied, update vrr_enabled, or apply/clear color_dirty! */
    st.crtc_state.color_mgmt_changed = true;
    nv_crtc.vrr_enabled = false;
    nv_dev.connectors[0].vrr_capable = true;
    mock_commit_rc = 0;
    mock_commit_applied = 1;
    mock_commit_scanout_applied = 0;
    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
    assert(!nv_crtc.vrr_enabled && nv_crtc.color_dirty && set_lut_calls == 5);
    mock_commit_applied = 0;
    mock_commit_scanout_applied = 1;

    /* -EBUSY on set_lut MUST hold the atomic completion event until deferred retry succeeds */
    {
        struct drm_pending_vblank_event ev = { 0 };
        int sent_before = event_sent_calls;
        int queued_before = color_retry_queued;
        st.crtc_state.color_mgmt_changed = true;
        st.crtc_state.ctm = &ctm_blob;
        st.crtc_state.event = &ev;
        mock_commit_rc = 0;
        mock_commit_scanout_applied = 1;
        mock_set_lut_rc = -EBUSY;
        last_queued_wq = NULL;
        last_queued_dwork = NULL;
        nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
        assert(st.crtc_state.event == NULL);
        assert(event_sent_calls == sent_before);
        assert(nv_crtc.pending_color_event == &ev && nv_crtc.pending_color_valid && nv_crtc.color_dirty);
        assert(color_retry_queued == queued_before + 1);
        assert(last_queued_wq == nv_rs_fence_wq && last_queued_dwork == &nv_crtc.color_retry_work);
        /* Run the callback registered on the queued work item while still busy: keeps event held and queues next retry */
        struct delayed_work *first_queued = last_queued_dwork;
        u64 seq_before_retry = nv_crtc.color_seq;
        assert(first_queued->work.func != NULL);
        last_queued_wq = NULL;
        last_queued_dwork = NULL;
        first_queued->work.func(&first_queued->work);
        assert(event_sent_calls == sent_before && nv_crtc.pending_color_event == &ev);
        assert(color_retry_queued == queued_before + 2);
        assert(last_queued_wq == nv_rs_fence_wq && last_queued_dwork == &nv_crtc.color_retry_work);
        assert(nv_crtc.color_seq == seq_before_retry);
        /* Run the callback registered on the recorded retry work item after set_lut succeeds */
        struct delayed_work *retry_queued = last_queued_dwork;
        assert(retry_queued->work.func != NULL);
        mock_set_lut_rc = 0;
        retry_queued->work.func(&retry_queued->work);
        assert(event_sent_calls == sent_before + 1);
        assert(color_retry_queued == queued_before + 2);
        assert(nv_crtc.color_seq == seq_before_retry + 1);
        assert(nv_crtc.pending_color_event == NULL && !nv_crtc.pending_color_valid && !nv_crtc.color_dirty);

        /* Retry exhaustion settles flip_done completion + fence error and cancels outside event_lock */
        {
            struct completion ex_comp = { 0 };
            struct dma_fence ex_fence = { .refs = 1 };
            struct drm_pending_vblank_event ex_ev = {
                .base = { .completion = &ex_comp, .completion_release = mock_comp_release, .fence = &ex_fence },
            };
            int cancel_before = event_canceled_calls;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = &ex_ev;
            mock_set_lut_rc = -EBUSY;
            last_queued_wq = NULL;
            last_queued_dwork = NULL;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.pending_color_event == &ex_ev && ex_comp.done == 0);
            assert(last_queued_wq == nv_rs_fence_wq && last_queued_dwork == &nv_crtc.color_retry_work);
            assert(last_queued_dwork->work.func != NULL);
            nv_crtc.color_retry_attempts = 50U;
            last_queued_dwork->work.func(&last_queued_dwork->work);
            assert(nv_crtc.pending_color_event == NULL && !nv_crtc.pending_color_valid);
            assert(event_canceled_calls == cancel_before + 1);
            assert(ex_comp.done == 1 && ex_comp.released == 1);
            assert(ex_fence.signaled == 1 && ex_fence.err == -EBUSY && ex_fence.refs == 0);
            mock_set_lut_rc = 0;
        }

        /* Event-only NONBLOCK | PAGE_FLIP_EVENT (file_priv != NULL, no OUT_FENCE):
         * retry exhaustion MUST deliver the completion event rather than discarding it,
         * while leaving color_dirty=true and color_seq unchanged so unapplied color is
         * not reported as applied! */
        {
            struct drm_pending_vblank_event ev_only = {
                .base = { .file_priv = (void *)0xfeed },
            };
            int sent_eo = event_sent_calls;
            int cancel_eo = event_canceled_calls;
            u64 seq_eo = nv_crtc.color_seq;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = &ev_only;
            mock_set_lut_rc = -EBUSY;
            last_queued_wq = NULL;
            last_queued_dwork = NULL;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.pending_color_event == &ev_only);
            assert(last_queued_wq == nv_rs_fence_wq && last_queued_dwork == &nv_crtc.color_retry_work);
            assert(last_queued_dwork->work.func != NULL);
            nv_crtc.color_retry_attempts = 50U;
            last_queued_dwork->work.func(&last_queued_dwork->work);
            assert(nv_crtc.pending_color_event == NULL && !nv_crtc.pending_color_valid);
            assert(event_sent_calls == sent_eo + 1 && event_canceled_calls == cancel_eo);
            assert(nv_crtc.color_dirty && nv_crtc.color_seq == seq_eo);
            mock_set_lut_rc = 0;
        }

        /* PRRT_kwDOV-kH5s7Eyi15 + PRRT_kwDOV-kH5s7FAtmN: framebuffer-backed tearing flip -ETIMEDOUT
         * (out_scanout_applied=1) + set_lut -EBUSY with an OUT_FENCE MUST NOT hand the event to
         * color_retry_work (which would later signal success on the fence); color retry still runs
         * while the fence immediately receives -ETIMEDOUT and commit_head receives the new surface
         * with tearing enabled. */
        {
            struct nv_rs_kms_memory to_old_mem = { .is_vidmem = 1 };
            struct nv_rs_kms_memory to_new_mem = { .is_vidmem = 1 };
            struct nv_rs_gem_object to_old_gem = { .kms_mem = &to_old_mem };
            struct nv_rs_gem_object to_new_gem = { .kms_mem = &to_new_mem };
            struct nv_rs_drm_fb to_fb_old = { .base = { .refs = 1 }, .nv_gem = &to_old_gem };
            struct nv_rs_drm_fb to_fb_new = { .base = { .refs = 1 }, .nv_gem = &to_new_gem };
            struct drm_plane_state to_old_ps = { .fb = &to_fb_old.base };
            struct drm_plane_state to_new_ps = { .fb = &to_fb_new.base };
            struct drm_plane to_pri = { .state = &to_new_ps };
            struct completion to_comp = { 0 };
            struct dma_fence to_fence = { .refs = 1 };
            struct drm_pending_vblank_event to_ev = {
                .base = { .completion = &to_comp, .completion_release = mock_comp_release, .fence = &to_fence },
            };
            int sent_to = event_sent_calls;
            int armed_to = event_armed_calls;
            int cancel_to = event_canceled_calls;

            nv_crtc.base.primary = &to_pri;
            mock_old_primary_ps = &to_old_ps;
            st.crtc_state.async_flip = true;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = &to_ev;
            mock_commit_rc = -ETIMEDOUT;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_set_lut_rc = -EBUSY;
            mock_poll_win_idle_rc = -EAGAIN;
            last_queued_dwork = NULL;
            last_queued_color_dwork = NULL;
            last_queued_color_wq = NULL;
            color_dwork_queued = 0;
            last_queued_flip_dwork = NULL;
            last_queued_flip_wq = NULL;
            flip_dwork_queued = 0;
            memset(&last_commit, 0, sizeof(last_commit));
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(last_commit.primary_mem == &to_new_mem && last_commit.tearing != 0);
            assert(nv_crtc.pending_color_valid && nv_crtc.pending_color_event == NULL);
            assert(color_dwork_queued == 1 &&
                   last_queued_color_dwork == &nv_crtc.color_retry_work &&
                   last_queued_color_wq == nv_rs_fence_wq &&
                   last_queued_color_dwork->work.func == nv_rs_crtc_color_retry_work_fn);
            assert(flip_dwork_queued == 1 &&
                   last_queued_flip_dwork == &nv_crtc.flip_latch_work &&
                   last_queued_flip_wq == nv_rs_fence_wq &&
                   last_queued_flip_dwork->work.func == nv_rs_crtc_flip_latch_work_fn);
            assert(to_fence.signaled && to_fence.err == -ETIMEDOUT && to_fence.refs == 0);
            assert(to_comp.done == 1 && to_comp.released == 1);
            assert(event_sent_calls == sent_to && event_armed_calls == armed_to &&
                   event_canceled_calls == cancel_to + 1);
            /* Color retry succeeding later must NOT deliver any event. */
            mock_set_lut_rc = 0;
            last_queued_color_dwork->work.func(&last_queued_color_dwork->work);
            assert(!nv_crtc.pending_color_valid && !nv_crtc.color_dirty);
            assert(event_sent_calls == sent_to && event_armed_calls == armed_to);
            /* Drain deferred flip-latch pin via the queued callback and restore primary plane state. */
            mock_poll_win_idle_rc = 0;
            last_queued_flip_dwork->work.func(&last_queued_flip_dwork->work);
            if (nv_crtc.hw_scanout_fb) {
                drm_framebuffer_put(nv_crtc.hw_scanout_fb);
                nv_crtc.hw_scanout_fb = NULL;
            }
            assert(to_fb_old.base.refs == 1 && to_fb_new.base.refs == 1);
            nv_crtc.base.primary = NULL;
            mock_old_primary_ps = NULL;
            st.crtc_state.async_flip = false;
            st.crtc_state.color_mgmt_changed = false;
            mock_commit_rc = 0;
        }

        /* PRRT_kwDOV-kH5s7E0bta: an older pending color retry (Commit A) MUST NOT overwrite a
         * newer unapplied color update (Commit B, head_applied=0) or clear color_dirty. */
        {
            struct drm_color_ctm ctm_a = { .matrix = { 1ULL << 32, 0, 0, 0, 1ULL << 32, 0, 0, 0, 1ULL << 32 } };
            struct drm_color_ctm ctm_b = { .matrix = { 2ULL << 32, 0, 0, 0, 1ULL << 32, 0, 0, 0, 1ULL << 32 } };
            struct drm_property_blob blob_a = { .data = &ctm_a, .length = sizeof(ctm_a) };
            struct drm_property_blob blob_b = { .data = &ctm_b, .length = sizeof(ctm_b) };
            struct drm_pending_vblank_event ev_a = { 0 };
            struct drm_pending_vblank_event ev_b = { 0 };
            int sent_before = event_sent_calls;
            int cancel_before = event_canceled_calls;

            /* Commit A: head commit succeeds, set_lut returns -EBUSY -> retry queued with CTM A. */
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.ctm = &blob_a;
            st.crtc_state.event = &ev_a;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_set_lut_rc = -EBUSY;
            last_queued_dwork = NULL;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.color_dirty && nv_crtc.pending_color_valid);
            assert(nv_crtc.pending_color_event == &ev_a);
            assert(nv_crtc.pending_color_gen == nv_crtc.color_dirty_gen);
            assert(last_queued_dwork == &nv_crtc.color_retry_work);

            /* Commit B: new CTM B, head commit fails (head_applied=0) -> color_dirty_gen advances,
             * stale pending_color_valid is invalidated, Commit A's deferred event is delivered/canceled,
             * and color_dirty stays set so Commit C pushes Commit B's CTM from crtc_state. */
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.ctm = &blob_b;
            st.crtc_state.event = &ev_b;
            mock_commit_rc = -EIO;
            mock_commit_applied = 0;
            mock_commit_scanout_applied = 0;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.color_dirty);
            assert(!nv_crtc.pending_color_valid && nv_crtc.pending_color_event == NULL);
            assert(event_sent_calls == sent_before && event_canceled_calls == cancel_before + 2);

            /* Even if a stale work item runs after Commit B, it MUST NOT call set_lut or clear color_dirty. */
            {
                int lut_calls_before = set_lut_calls;
                mock_set_lut_rc = 0;
                nv_crtc.pending_color_valid = true; /* Simulate work racing before seeing invalidation */
                nv_rs_crtc_color_retry_work_fn(&nv_crtc.color_retry_work.work);
                assert(set_lut_calls == lut_calls_before);
                assert(nv_crtc.color_dirty && !nv_crtc.pending_color_valid);
            }

            /* Commit C: head commit succeeds with no new color_mgmt_changed -> pushes Commit B's CTM! */
            st.crtc_state.color_mgmt_changed = false;
            st.crtc_state.ctm = &blob_b;
            st.crtc_state.event = NULL;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_set_lut_rc = 0;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(!nv_crtc.color_dirty && last_color.ctm_enabled &&
                   last_color.ctm_csc[0][0] == (s32)0x20000);
            st.crtc_state.ctm = NULL;
        }

        /* PRRT_kwDOV-kH5s7E1M72 + PRRT_kwDOV-kH5s7E14RN: event requesting BOTH PAGE_FLIP_EVENT
         * (file_priv != NULL) and OUT_FENCE_PTR (fence != NULL) on LUT failure error-signals the
         * fence BEFORE delivering the page-flip event (and completes/releases flip_done once)
         * without calling drm_event_cancel_free(). */
        {
            struct completion both_comp = { 0 };
            struct dma_fence both_fence = { .refs = 1 };
            struct drm_pending_vblank_event both_ev = {
                .base = {
                    .completion = &both_comp,
                    .completion_release = mock_comp_release,
                    .file_priv = (void *)0xfeed,
                    .fence = &both_fence,
                },
            };
            int sent_b = event_sent_calls;
            int cancel_b = event_canceled_calls;

            last_sent_event = NULL;
            watched_fence = &both_fence;
            watched_fence_signaled_at_send = -1;
            watched_fence_err_at_send = 0;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = &both_ev;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_set_lut_rc = -EIO;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            watched_fence = NULL;
            assert(both_fence.signaled == 1 && both_fence.err == -EIO && both_fence.refs == 0);
            assert(both_ev.base.fence == NULL);
            assert(event_sent_calls == sent_b + 1 && event_canceled_calls == cancel_b);
            assert(last_sent_event == &both_ev);
            assert(watched_fence_signaled_at_send == 1 && watched_fence_err_at_send == -EIO);
            assert(both_comp.done == 1 && both_comp.released == 1);
            assert(nv_crtc.color_dirty);
            st.crtc_state.color_mgmt_changed = false;
            mock_set_lut_rc = 0;
        }

        /* PRRT_kwDOV-kH5s7E1M8A + PRRT_kwDOV-kH5s7E14RP: when nv_dev.removing=true prevents
         * queuing color_retry_work, set_lut -EBUSY MUST NOT park pending_color_event or
         * pending_color_valid; it settles the event immediately (error-signaling fence,
         * completing & releasing flip_done, and canceling the event). */
        {
            struct completion rem_c_comp = { 0 };
            struct dma_fence rem_c_fence = { .refs = 1 };
            struct drm_pending_vblank_event rem_c_ev = {
                .base = {
                    .completion = &rem_c_comp,
                    .completion_release = mock_comp_release,
                    .fence = &rem_c_fence,
                },
            };
            int cancel_rc = event_canceled_calls;

            nv_dev.removing = true;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = &rem_c_ev;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_set_lut_rc = -EBUSY;
            last_queued_dwork = NULL;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(!nv_crtc.pending_color_valid && nv_crtc.pending_color_event == NULL);
            assert(last_queued_dwork == NULL);
            assert(rem_c_fence.signaled == 1 && rem_c_fence.err == -EBUSY && rem_c_fence.refs == 0);
            assert(rem_c_comp.done == 1 && rem_c_comp.released == 1);
            assert(event_canceled_calls == cancel_rc + 1);
            nv_dev.removing = false;
            st.crtc_state.color_mgmt_changed = false;
            mock_set_lut_rc = 0;
            nv_crtc.color_dirty = false;
        }

        /* PRRT_kwDOV-kH5s7Eyi17 + PRRT_kwDOV-kH5s7Ey9pT + PRRT_kwDOV-kH5s7EzVT9 +
         * PRRT_kwDOV-kH5s7Ezn0W + PRRT_kwDOV-kH5s7Ezn0Z:
         * 1) Consecutive timed-out tearing flips (A->B, B->C) keep A & B pinned until
         *    poll_win_idle() == 0, while hw_scanout_fb tracks the latest Window FB (C).
         * 2) Early client fd close cancels event immediately while keeping FB pins.
         * 3) Filling all 4 slots (A,B,C,D) with E on Window causes a 5th flip (E->F) to
         *    be rejected (-EBUSY in atomic_check and refused in atomic_flush) while E
         *    retains its driver-held hw_scanout_fb ref until a newer flip latches or
         *    the head is confirmed disabled.
         * 4) During GPU removal (nv_dev.removing=true), nv_rs_drm_cancel_async_work()
         *    and flip_latch_work MUST NOT release pinned FBs or hw_scanout_fb while
         *    poll_win_idle() == -EAGAIN; they keep polling and release only once
         *    Window is idle and head disable succeeds (or permanent error). */
        {
            struct nv_rs_kms_memory mock_fb_mem = { .is_vidmem = 1 };
            struct nv_rs_gem_object mock_fb_gem = { .kms_mem = &mock_fb_mem };
            struct nv_rs_drm_fb fb_a = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_b = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_c = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_d = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_e = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_f = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_g = { .base = { .refs = 1 }, .nv_gem = &mock_fb_gem };
            struct nv_rs_drm_fb fb_unbacked = { .base = { .refs = 1 }, .nv_gem = NULL };
            struct drm_plane_state old_ps = { .fb = &fb_a.base };
            struct drm_plane_state new_ps = { .fb = &fb_a.base };
            struct drm_plane pri = { .state = &new_ps };
            struct drm_pending_vblank_event latch_ev = {
                .base = { .file_priv = (void *)0xcafe },
            };
            int sent_l = event_sent_calls;
            int cancel_l = event_canceled_calls;

            nv_dev.mode_config_inited = true;
            nv_dev.num_heads = 1;
            nv_crtc.base.primary = &pri;
            mock_old_primary_ps = &old_ps;

            /* Initial active commit establishes fb_a on Window (hw_scanout_fb = A). */
            st.crtc_state.async_flip = false;
            st.crtc_state.color_mgmt_changed = false;
            st.crtc_state.event = NULL;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_poll_win_idle_rc = 0;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2);

            /* Timeout 1 (A -> B): A is pinned in pending_flip_old_fbs[0], hw_scanout_fb = B. */
            st.crtc_state.async_flip = true;
            st.crtc_state.event = &latch_ev;
            old_ps.fb = &fb_a.base;
            new_ps.fb = &fb_b.base;
            mock_commit_rc = -ETIMEDOUT;
            mock_poll_win_idle_rc = -EAGAIN;
            last_queued_dwork = NULL;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.pending_flip_event == &latch_ev && nv_crtc.pending_flip_old_fb_count == 1);
            assert(nv_crtc.hw_scanout_fb == &fb_b.base);
            assert(fb_a.base.refs == 2 && fb_b.base.refs == 2);
            assert(event_sent_calls == sent_l && event_canceled_calls == cancel_l);
            assert(last_queued_dwork == &nv_crtc.flip_latch_work && last_queued_dwork->work.func != NULL);

            /* Timeout 2 (B -> C, eventless): MUST keep A pinned while also pinning B, hw_scanout_fb = C! */
            old_ps.fb = &fb_b.base;
            new_ps.fb = &fb_c.base;
            st.crtc_state.event = NULL;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.pending_flip_old_fb_count == 2);
            assert(nv_crtc.hw_scanout_fb == &fb_c.base);
            assert(fb_a.base.refs == 2 && fb_b.base.refs == 2 && fb_c.base.refs == 2);

            /* Still busy (-EAGAIN): event and ALL FB refs stay pending and work reschedules. */
            last_queued_dwork = NULL;
            nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
            assert(nv_crtc.pending_flip_event == &latch_ev && nv_crtc.pending_flip_old_fb_count == 2);
            assert(fb_a.base.refs == 2 && fb_b.base.refs == 2 && fb_c.base.refs == 2);
            assert(event_sent_calls == sent_l && last_queued_dwork == &nv_crtc.flip_latch_work);

            /* Latched (0): event is delivered and superseded pins A & B drop together; C stays on Window! */
            mock_poll_win_idle_rc = 0;
            nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
            assert(nv_crtc.pending_flip_event == NULL && nv_crtc.pending_flip_old_fb_count == 0);
            assert(fb_a.base.refs == 1 && fb_b.base.refs == 1);
            assert(nv_crtc.hw_scanout_fb == &fb_c.base && fb_c.base.refs == 2);
            assert(event_sent_calls == sent_l + 1 && event_canceled_calls == cancel_l);

            /* Client closes fd while still -EAGAIN (C -> A): event cancels immediately, C stays pinned until latch! */
            old_ps.fb = &fb_c.base;
            new_ps.fb = &fb_a.base;
            latch_ev.base.file_priv = (void *)0xcafe;
            st.crtc_state.event = &latch_ev;
            mock_poll_win_idle_rc = -EAGAIN;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(nv_crtc.pending_flip_event == &latch_ev && fb_c.base.refs == 2 && fb_a.base.refs == 2);
            latch_ev.base.file_priv = NULL;
            last_queued_dwork = NULL;
            nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
            assert(nv_crtc.pending_flip_event == NULL && nv_crtc.pending_flip_old_fb_count == 1);
            assert(fb_c.base.refs == 2 && fb_a.base.refs == 2 && event_canceled_calls == cancel_l + 1);
            assert(last_queued_dwork == &nv_crtc.flip_latch_work);
            mock_poll_win_idle_rc = 0;
            nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
            assert(nv_crtc.pending_flip_old_fb_count == 0 && fb_c.base.refs == 1);
            assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2);

            /* PRRT_kwDOV-kH5s7Ezn0W: fill all 4 pin slots (A->B, B->C, C->D, D->E) so [A,B,C,D]
             * are pinned and E is on Window (hw_scanout_fb = E). A 5th flip (E->F) is rejected
             * by atomic_check (-EBUSY) and refused in atomic_flush without dropping E's driver ref! */
            {
                struct drm_framebuffer *chain[5] = {
                    &fb_a.base, &fb_b.base, &fb_c.base, &fb_d.base, &fb_e.base
                };
                int k;

                st.crtc_state.event = NULL;
                mock_poll_win_idle_rc = -EAGAIN;
                for (k = 0; k < 4; k++) {
                    old_ps.fb = chain[k];
                    new_ps.fb = chain[k + 1];
                    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                }
                assert(nv_crtc.pending_flip_old_fb_count == NV_RS_CRTC_MAX_PENDING_FLIP_FBS);
                assert(nv_crtc.hw_scanout_fb == &fb_e.base);
                assert(fb_a.base.refs == 2 && fb_b.base.refs == 2 &&
                       fb_c.base.refs == 2 && fb_d.base.refs == 2 && fb_e.base.refs == 2);
                assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == -EBUSY);
                st.crtc_state.async_flip = false;
                assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == 0);
                st.crtc_state.async_flip = true;

                /* Simulate a raced 5th flush (E->F): refused in flush without calling commit_head,
                 * and Window still holds E! (PRRT_kwDOV-kH5s7Ez90m) */
                {
                    int calls_before = commit_calls;

                    old_ps.fb = &fb_e.base;
                    new_ps.fb = &fb_f.base;
                    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                    assert(commit_calls == calls_before);
                    assert(nv_crtc.pending_flip_old_fb_count == NV_RS_CRTC_MAX_PENDING_FLIP_FBS);
                    assert(nv_crtc.hw_scanout_fb == &fb_e.base && fb_e.base.refs == 2);
                    assert(fb_a.base.refs == 2 && fb_b.base.refs == 2 &&
                           fb_c.base.refs == 2 && fb_d.base.refs == 2 && fb_f.base.refs == 1);

                    /* Latch clears [A,B,C,D], while E STAYS referenced via hw_scanout_fb! */
                    mock_poll_win_idle_rc = 0;
                    nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
                    assert(nv_crtc.pending_flip_old_fb_count == 0);
                    assert(fb_a.base.refs == 1 && fb_b.base.refs == 1 &&
                           fb_c.base.refs == 1 && fb_d.base.refs == 1);
                    assert(nv_crtc.hw_scanout_fb == &fb_e.base && fb_e.base.refs == 2);
                    assert(nv_rs_crtc_atomic_check(&nv_crtc.base, &st) == 0);

                    /* Core-only / unbacked FB commit (no primary_mem/dma_addr): hw_scanout_fb MUST stay E! */
                    old_ps.fb = &fb_e.base;
                    new_ps.fb = &fb_unbacked.base;
                    mock_commit_rc = 0;
                    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                    assert(nv_crtc.hw_scanout_fb == &fb_e.base && fb_e.base.refs == 2 && fb_unbacked.base.refs == 1);

                    /* A subsequent latched commit (F->G) invokes commit_head once, swaps hw_scanout_fb to G, and releases E! */
                    calls_before = commit_calls;
                    old_ps.fb = &fb_f.base;
                    new_ps.fb = &fb_g.base;
                    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                    assert(commit_calls == calls_before + 1);
                    assert(fb_e.base.refs == 1 && nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);
                }
            }

            /* PRRT_kwDOV-kH5s7Ez90i: ordinary disable with -EIO (VRR teardown failure) MUST release
             * hw_scanout_fb when Core detached (out_scanout_applied=1) and Window is idle, while
             * keeping hw_scanout_fb on pre-submit failure (out_scanout_applied=0). */
            {
                int saved_vblank_off = vblank_off_calls;

                mock_commit_rc = -EIO;
                mock_commit_scanout_applied = 0;
                mock_poll_win_idle_rc = 0;
                nv_rs_crtc_atomic_disable(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);

                mock_commit_scanout_applied = 1;
                nv_rs_crtc_atomic_disable(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == NULL && fb_g.base.refs == 1);

                /* PRRT_kwDOV-kH5s7E1M77 + PRRT_kwDOV-kH5s7E14RR: ordinary disable with -EIO +
                 * out_scanout_applied=1 while poll_win_idle() == -EAGAIN (commit_lock contention)
                 * MUST record pending_detach_confirmed, schedule flip_latch_work, requeue while
                 * still -EAGAIN, release hw_scanout_fb once poll_win_idle() == 0, AND never drop
                 * a newer hw_scanout_fb if a fresh commit runs before the stale retry. */
                old_ps.fb = &fb_g.base;
                new_ps.fb = &fb_g.base;
                st.crtc_state.async_flip = false;
                st.crtc_state.event = NULL;
                mock_commit_rc = 0;
                nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);

                mock_commit_rc = -EIO;
                mock_commit_scanout_applied = 1;
                mock_poll_win_idle_rc = -EAGAIN;
                last_queued_wq = NULL;
                last_queued_dwork = NULL;
                nv_rs_crtc_atomic_disable(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);
                assert(nv_crtc.pending_detach_confirmed &&
                       last_queued_wq == nv_rs_fence_wq &&
                       last_queued_dwork == &nv_crtc.flip_latch_work);

                /* Run queued work while still -EAGAIN -> fb_g stays pinned and work requeues. */
                {
                    struct delayed_work *dw = last_queued_dwork;
                    last_queued_wq = NULL;
                    last_queued_dwork = NULL;
                    dw->work.func(&dw->work);
                    assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);
                    assert(nv_crtc.pending_detach_confirmed);
                    assert(last_queued_wq == nv_rs_fence_wq &&
                           last_queued_dwork == &nv_crtc.flip_latch_work);
                    /* Now Window goes idle -> recorded retry releases fb_g. */
                    dw = last_queued_dwork;
                    mock_poll_win_idle_rc = 0;
                    dw->work.func(&dw->work);
                    assert(nv_crtc.hw_scanout_fb == NULL && fb_g.base.refs == 1 &&
                           !nv_crtc.pending_detach_confirmed);
                }

                /* Separate branch: new surface fb_a submitted before stale detach retry runs ->
                 * pending_detach_confirmed is cleared and stale retry leaves fb_a pinned! */
                old_ps.fb = &fb_g.base;
                new_ps.fb = &fb_g.base;
                st.crtc_state.async_flip = false;
                st.crtc_state.event = NULL;
                mock_commit_rc = 0;
                nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);

                mock_commit_rc = -EIO;
                mock_commit_scanout_applied = 1;
                mock_poll_win_idle_rc = -EAGAIN;
                last_queued_dwork = NULL;
                nv_rs_crtc_atomic_disable(&nv_crtc.base, &st);
                assert(nv_crtc.pending_detach_confirmed && last_queued_dwork == &nv_crtc.flip_latch_work);

                old_ps.fb = &fb_g.base;
                new_ps.fb = &fb_a.base;
                mock_commit_rc = 0;
                mock_poll_win_idle_rc = 0;
                nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                assert(!nv_crtc.pending_detach_confirmed);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2 && fb_g.base.refs == 1);

                nv_rs_crtc_flip_latch_work_fn(&nv_crtc.flip_latch_work.work);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2);
                vblank_off_calls = saved_vblank_off;

                /* PRRT_kwDOV-kH5s7E14RF: timed-out async flip requesting BOTH PAGE_FLIP_EVENT
                 * (file_priv != NULL) and OUT_FENCE_PTR (fence != NULL) MUST detach & error-signal
                 * the out-fence immediately with -ETIMEDOUT while deferring PAGE_FLIP_EVENT until
                 * flip_latch_work confirms Window idle. */
                {
                    struct completion mix_comp = { 0 };
                    struct dma_fence mix_fence = { .refs = 1 };
                    struct drm_pending_vblank_event mix_ev = {
                        .base = {
                            .completion = &mix_comp,
                            .completion_release = mock_comp_release,
                            .file_priv = (void *)0xbabe,
                            .fence = &mix_fence,
                        },
                    };
                    int sent_m = event_sent_calls;
                    int armed_m = event_armed_calls;
                    int cancel_m = event_canceled_calls;

                    old_ps.fb = &fb_a.base;
                    new_ps.fb = &fb_g.base;
                    st.crtc_state.async_flip = true;
                    st.crtc_state.event = &mix_ev;
                    mock_commit_rc = -ETIMEDOUT;
                    mock_commit_applied = 1;
                    mock_commit_scanout_applied = 1;
                    mock_poll_win_idle_rc = -EAGAIN;
                    last_sent_event = NULL;
                    last_armed_event = NULL;
                    last_queued_dwork = NULL;
                    watched_queue_fence = &mix_fence;
                    watched_queue_fence_signaled = -1;
                    watched_queue_fence_err = 0;
                    watched_queue_fence_refs = -1;
                    nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                    watched_queue_fence = NULL;
                    /* PRRT_kwDOV-kH5s7E2aLE: out-fence MUST already be error-signaled BEFORE
                     * flip_latch_work is scheduled (so worker can never expose PAGE_FLIP_EVENT
                     * while out-fence still reports pending)! */
                    assert(watched_queue_fence_signaled == 1 &&
                           watched_queue_fence_err == -ETIMEDOUT &&
                           watched_queue_fence_refs == 0);
                    /* Out-fence error-signaled immediately, while page-flip event stays parked! */
                    assert(mix_fence.signaled == 1 && mix_fence.err == -ETIMEDOUT && mix_fence.refs == 0);
                    assert(mix_ev.base.fence == NULL);
                    assert(nv_crtc.pending_flip_event == &mix_ev);
                    assert(event_sent_calls == sent_m && event_armed_calls == armed_m &&
                           event_canceled_calls == cancel_m);
                    assert(mix_comp.done == 0 && mix_comp.released == 0);
                    assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);
                    assert(nv_crtc.pending_flip_old_fb_count == 1 && fb_a.base.refs == 2);
                    assert(last_queued_dwork == &nv_crtc.flip_latch_work);

                    /* PRRT_kwDOV-kH5s7FAtmI: Window latches -> worker sends directly (one send,
                     * zero arm), delivers mix_ev, completes flip_done, and releases old FB! */
                    mock_poll_win_idle_rc = 0;
                    last_queued_dwork->work.func(&last_queued_dwork->work);
                    assert(nv_crtc.pending_flip_event == NULL);
                    assert(event_sent_calls == sent_m + 1 && event_armed_calls == armed_m &&
                           event_canceled_calls == cancel_m);
                    assert(last_sent_event == &mix_ev && last_armed_event == NULL);
                    assert(mix_comp.done == 1 && mix_comp.released == 1);
                    assert(nv_crtc.pending_flip_old_fb_count == 0 && fb_a.base.refs == 1);
                    assert(nv_crtc.hw_scanout_fb == &fb_g.base && fb_g.base.refs == 2);
                }

                /* fb_g is already established on Window (refs == 2) for removal test below. */
                st.crtc_state.async_flip = true;
            }

            /* PRRT_kwDOV-kH5s7Ezn0Z: GPU removal MUST NOT release pinned FBs or hw_scanout_fb
             * while Window is still busy (-EAGAIN). Only once poll_win_idle() == 0 and head
             * disable succeeds do both pending_flip_old_fbs and hw_scanout_fb drop! */
            {
                struct drm_pending_vblank_event rem_ev = {
                    .base = { .file_priv = (void *)0xcafe },
                };
                int sent_r = event_sent_calls;

                old_ps.fb = &fb_g.base;
                new_ps.fb = &fb_a.base;
                st.crtc_state.event = &rem_ev;
                mock_commit_rc = -ETIMEDOUT;
                mock_poll_win_idle_rc = -EAGAIN;
                nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                assert(nv_crtc.pending_flip_old_fb_count == 1 && fb_g.base.refs == 2);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2);

                /* Removal cancel path with Window busy: settles event, keeps BOTH pins, re-queues work! */
                last_queued_dwork = NULL;
                nv_rs_drm_cancel_async_work(&nv_dev);
                assert(nv_dev.removing == true);
                assert(nv_crtc.pending_flip_event == NULL && event_sent_calls == sent_r + 1);
                assert(nv_crtc.pending_flip_old_fb_count == 1 && fb_g.base.refs == 2);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2);
                assert(last_queued_dwork == &nv_crtc.flip_latch_work);

                /* flip_latch_work while removing + -EAGAIN: keeps BOTH pins and reschedules! */
                last_queued_dwork = NULL;
                nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
                assert(nv_crtc.pending_flip_old_fb_count == 1 && fb_g.base.refs == 2);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base && fb_a.base.refs == 2);
                assert(last_queued_dwork == &nv_crtc.flip_latch_work);

                /* Window goes idle (0) and disable detaches even with -EIO (out_scanout_applied=1):
                 * releases BOTH pins! (PRRT_kwDOV-kH5s7Ez90i + PRRT_kwDOV-kH5s7Ezn0Z) */
                mock_poll_win_idle_rc = 0;
                mock_commit_rc = -EIO;
                mock_commit_scanout_applied = 1;
                nv_crtc.flip_latch_work.work.func(&nv_crtc.flip_latch_work.work);
                assert(nv_crtc.pending_flip_old_fb_count == 0 && fb_g.base.refs == 1);
                assert(nv_crtc.hw_scanout_fb == NULL && fb_a.base.refs == 1);
                nv_dev.removing = false;
            }

            mock_old_primary_ps = NULL;
            nv_crtc.base.primary = NULL;
            st.crtc_state.async_flip = false;
            mock_commit_rc = 0;
        }

        /* Core-only VRR enable submission (out_applied=1, out_scanout_applied=0, rc=-EBUSY):
         * vrr_enabled stays false (scanout unconfirmed) while vrr_submitted=true so EDID
         * VRR capability loss still reconciles the head! */
        {
            nv_crtc.vrr_enabled = false;
            nv_crtc.vrr_submitted = false;
            nv_dev.connectors[0].vrr_capable = true;
            nv_dev.connectors[0].vrr_min_hz = 48;
            st.crtc_state.vrr_enabled = true;
            st.crtc_state.color_mgmt_changed = false;
            st.crtc_state.event = NULL;
            mock_commit_rc = -EBUSY;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 0;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(!nv_crtc.vrr_enabled && nv_crtc.vrr_submitted);
            st.crtc_state.vrr_enabled = false;
            nv_crtc.vrr_submitted = false;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
        }

        /* Pre-submit commit_head -EBUSY MUST NOT deliver event as success (even though set_lut wasn't reached) */
        {
            struct completion busy_comp = { 0 };
            struct dma_fence busy_fence = { .refs = 1 };
            struct drm_pending_vblank_event busy_ev = {
                .base = { .completion = &busy_comp, .completion_release = mock_comp_release, .fence = &busy_fence },
            };
            int sent_b = event_sent_calls;
            int cancel_b = event_canceled_calls;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = &busy_ev;
            mock_commit_rc = -EBUSY;
            mock_commit_applied = 0;
            mock_commit_scanout_applied = 0;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(st.crtc_state.event == NULL);
            assert(event_sent_calls == sent_b);
            assert(event_canceled_calls == cancel_b + 1);
            assert(busy_comp.done == 1 && busy_comp.released == 1);
            assert(busy_fence.signaled == 1 && busy_fence.err == -EBUSY && busy_fence.refs == 0);
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
        }

        /* Atomic FB + CTM commit (PRRT_kwDOV-kH5s7FWdEH): commit_head receives commit.color
         * and when out_color_applied == 1 publishes CTM state directly without a second set_lut! */
        {
            struct drm_color_ctm atomic_ctm = { .matrix = {
                1ULL << 31, 0, 0,
                0, 1ULL << 32, 0,
                0, 0, 1ULL << 31,
            } };
            struct drm_property_blob atomic_ctm_blob = { .length = sizeof(atomic_ctm), .data = &atomic_ctm };
            struct drm_format_info fmt_a = { .format = 0x34325258U };
            struct nv_rs_kms_memory mem_a = { .is_vidmem = 1 };
            struct nv_rs_gem_object gem_a = { .kind = 0, .kms_mem = &mem_a };
            struct nv_rs_drm_fb fb_a = { .base = { .base = { .id = 701 }, .refs = 1, .width = 1920, .height = 1080, .pitches = { 7680 }, .format = &fmt_a }, .nv_gem = &gem_a };
            struct drm_plane_state ps_a = { .fb = &fb_a.base, .visible = true };
            struct drm_plane prim_a = { .state = &ps_a };
            struct drm_plane *saved_prim = nv_crtc.base.primary;
            struct drm_framebuffer *saved_hw_fb = nv_crtc.hw_scanout_fb;
            int lut_before = set_lut_calls;

            nv_crtc.base.primary = &prim_a;
            st.crtc_state.ctm = &atomic_ctm_blob;
            st.crtc_state.color_mgmt_changed = true;
            st.crtc_state.event = NULL;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_commit_color_applied = 1;
            nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
            assert(last_commit_had_color && last_commit_color.ctm_enabled);
            assert(last_commit_color.ctm_csc[0][0] == 0x08000 &&
                   last_commit_color.ctm_csc[1][1] == 0x10000 &&
                   last_commit_color.ctm_csc[2][2] == 0x08000);
            assert(set_lut_calls == lut_before);
            assert(!nv_crtc.color_dirty && nv_crtc.ctm_enabled);
            assert(nv_crtc.ctm_csc[0][0] == 0x08000 &&
                   nv_crtc.ctm_csc[1][1] == 0x10000 &&
                   nv_crtc.ctm_csc[2][2] == 0x08000);
            assert(nv_crtc.hw_scanout_fb == &fb_a.base);

            /* PRRT_kwDOV-kH5s7GazqL: if commit_head returns -EBUSY pre-submit on a
             * combined NEW FB + DIFFERENT CTM update while fb_a is still scanning out,
             * leave hw_scanout_fb, cached CTM coefficients, and color_seq unchanged,
             * keep color_dirty set for a later combined submission, and do NOT queue
             * standalone color_retry_work (which would apply fb_b's CTM onto fb_a).
             * A subsequent combined commit submits fb_b + CTM B together, while a
             * color-only -EBUSY on the already-scanning FB still queues standalone
             * color_retry_work! */
            {
                struct drm_color_ctm atomic_ctm_b = { .matrix = {
                    2ULL << 32, 0, 0,
                    0, 1ULL << 32, 0,
                    0, 0, 1ULL << 32,
                } };
                struct drm_property_blob atomic_ctm_b_blob = {
                    .length = sizeof(atomic_ctm_b), .data = &atomic_ctm_b
                };
                struct nv_rs_drm_fb fb_b = fb_a;
                u64 seq_before = nv_crtc.color_seq;
                s32 c00_before = nv_crtc.ctm_csc[0][0];
                struct drm_pending_vblank_event ev_b = { 0 };
                int cancel_before_b = event_canceled_calls;

                fb_b.base.base.id = 702;
                fb_b.base.refs = 1;
                ps_a.fb = &fb_b.base;
                st.crtc_state.ctm = &atomic_ctm_b_blob;
                st.crtc_state.color_mgmt_changed = true;
                st.crtc_state.event = &ev_b;
                mock_commit_rc = -EBUSY;
                mock_commit_applied = 0;
                mock_commit_scanout_applied = 0;
                mock_commit_color_applied = 0;
                color_dwork_queued = 0;
                last_queued_color_dwork = NULL;
                last_queued_color_wq = NULL;
                nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base);
                assert(nv_crtc.color_dirty);
                assert(set_lut_calls == lut_before);
                assert(nv_crtc.color_seq == seq_before &&
                       nv_crtc.ctm_csc[0][0] == c00_before);
                assert(!nv_crtc.pending_color_valid && nv_crtc.pending_color_event == NULL);
                assert(color_dwork_queued == 0 && last_queued_color_dwork == NULL);
                assert(event_canceled_calls == cancel_before_b + 1);

                /* A color-only -EBUSY on the ALREADY scanning-out fb_a still queues
                 * standalone color_retry_work and applies CTM B via set_lut(). */
                ps_a.fb = &fb_a.base;
                st.crtc_state.color_mgmt_changed = false;
                st.crtc_state.event = NULL;
                nv_rs_crtc_atomic_flush(&nv_crtc.base, &st);
                assert(nv_crtc.hw_scanout_fb == &fb_a.base);
                assert(nv_crtc.color_dirty && nv_crtc.pending_color_valid);
                assert(color_dwork_queued == 1 &&
                       last_queued_color_dwork == &nv_crtc.color_retry_work &&
                       last_queued_color_wq == nv_rs_fence_wq);
                mock_set_lut_rc = 0;
                last_queued_color_dwork->work.func(&last_queued_color_dwork->work);
                assert(!nv_crtc.pending_color_valid && !nv_crtc.color_dirty);
                assert(set_lut_calls == lut_before + 1);
                assert(nv_crtc.ctm_csc[0][0] == 0x20000 &&
                       nv_crtc.color_seq == seq_before + 1);
                st.crtc_state.event = NULL;
            }
            if (nv_crtc.hw_scanout_fb == &fb_a.base) {
                drm_framebuffer_put(&fb_a.base);
                nv_crtc.hw_scanout_fb = saved_hw_fb;
            }
            nv_crtc.base.primary = saved_prim;
            st.crtc_state.ctm = NULL;
            st.crtc_state.color_mgmt_changed = false;
            mock_commit_rc = 0;
            mock_commit_applied = 1;
            mock_commit_scanout_applied = 1;
            mock_commit_color_applied = 0;
        }
    }

    /* Disable clears vrr_enabled and retries transient -EIO (e.g. DP AUX teardown failure) up to 3x */
    nv_crtc.vrr_enabled = true;
    int commits_before_dis = commit_calls;
    mock_commit_rc = -EIO;
    nv_rs_crtc_atomic_disable(&nv_crtc.base, &st);
    assert(!nv_crtc.vrr_enabled && vblank_off_calls == 1 && commit_calls == commits_before_dis + 3);
    mock_commit_rc = 0;
    return 0;
}
"""


def _load_abi_checker():
    import importlib.util

    spec = importlib.util.spec_from_file_location("check_drm_ioctl_abi", ABI_CHECKER)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _discover_drm_uapi_compile_args() -> tuple[list[str], str, str]:
    """Delegate DRM UAPI header discovery to check_drm_ioctl_abi using cc_cmd()."""
    return _load_abi_checker().discover_drm_uapi_compile_args(compiler=cc_cmd())


class DrmWaylandSyncobjTests(unittest.TestCase):
    def test_r620_0x1d_0x1e_uapi_abi_and_registration(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        # Extract the full UAPI block from nvidia_rs_drm.c and compile against DRM UAPI headers.
        lines = source.splitlines()
        start = next(i for i, l in enumerate(lines) if re.match(r"^\s*#\s*define\s+DRM_NVIDIA_", l))
        end = max(i for i, l in enumerate(lines) if re.match(r"^\s*#\s*define\s+DRM_IOCTL_NVIDIA_", l))
        while end < len(lines) and lines[end].rstrip().endswith("\\"):
            end += 1
        uapi_block = "\n".join(lines[start : end + 1])
        drm_cflags, drm_h, _ = _discover_drm_uapi_compile_args()

        table_start = source.index("static const struct drm_ioctl_desc nv_rs_drm_ioctls[] = {")
        table_end = source.index("\n};", table_start) + len("\n};")
        ioctl_table_src = source[table_start:table_end]

        drv_start = source.index("static struct drm_driver nv_rs_drm_driver = {")
        drv_end = source.index("\n};", drv_start) + len("\n};")
        drm_driver_src = source[drv_start:drv_end]

        probe_c = (
            "#include <assert.h>\n"
            "#include <stddef.h>\n"
            "#include <stdint.h>\n"
            "#include <string.h>\n"
            f"#include <{drm_h}>\n"
            "typedef uint8_t u8; typedef uint16_t u16; typedef uint32_t u32;\n"
            "typedef uint64_t u64; typedef int32_t s32;\n"
            + uapi_block
            + """
/* Mirror Linux v6.12 include/drm/drm_ioctl.h flags & designated-slot initializer. */
#define DRM_AUTH         (1U << 0)
#define DRM_MASTER       (1U << 1)
#define DRM_ROOT_ONLY    (1U << 2)
#define DRM_RENDER_ALLOW (1U << 5)
#define DRIVER_GEM              (1U << 0)
#define DRIVER_RENDER           (1U << 3)
#define DRIVER_SYNCOBJ          (1U << 5)
#define DRIVER_SYNCOBJ_TIMELINE (1U << 6)
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 12, 0)
#ifndef DRM_IOCTL_NR
#define DRM_IOCTL_NR(n) (((unsigned int)(n)) & 0xffU)
#endif
struct drm_ioctl_desc {
    unsigned int cmd;
    const char *func_name;
    unsigned int flags;
};
#define DRM_IOCTL_DEF_DRV(ioctl, _func, _flags) \
    [DRM_IOCTL_NR(DRM_IOCTL_##ioctl) - DRM_COMMAND_BASE] = { \
        .cmd = (unsigned int)(DRM_IOCTL_##ioctl), \
        .func_name = #_func, \
        .flags = (_flags), \
    }
"""
            + ioctl_table_src
            + """
static int nv_rs_drm_fops;
static void nv_rs_drm_open(void) {}
static void nv_rs_drm_postclose(void) {}
static void nv_rs_drm_master_set(void) {}
static void nv_rs_drm_master_drop(void) {}
static void nv_rs_drm_release(void) {}
static void drm_gem_prime_handle_to_fd(void) {}
static void drm_gem_prime_fd_to_handle(void) {}
static void nv_rs_gem_prime_import_sg_table(void) {}
static void nv_rs_dumb_create(void) {}
struct drm_driver {
    unsigned int driver_features;
    void (*open)(void);
    void (*postclose)(void);
    void (*master_set)(void);
    void (*master_drop)(void);
    void (*release)(void);
    const void *fops;
    const struct drm_ioctl_desc *ioctls;
    int num_ioctls;
    void (*prime_handle_to_fd)(void);
    void (*prime_fd_to_handle)(void);
    void (*gem_prime_import_sg_table)(void);
    void (*dumb_create)(void);
    const char *name;
    const char *desc;
    const char *date;
    int major, minor, patchlevel;
};
"""
            + drm_driver_src
            + """
int main(void) {
    _Static_assert(DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT == 0x1d, "0x1d opcode mismatch");
    _Static_assert(DRM_NVIDIA_SYNCOBJ_GET_SYNCFD == 0x1e, "0x1e opcode mismatch");
    _Static_assert(sizeof(struct drm_nvidia_semsurf_export_to_syncobj_point_params) == 24, "0x1d size mismatch");
    _Static_assert(_Alignof(struct drm_nvidia_semsurf_export_to_syncobj_point_params) == 8, "0x1d align mismatch");
    _Static_assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, fence_context_handle) == 0, "0x1d fence_context_handle offset");
    _Static_assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, syncobj_handle) == 4, "0x1d syncobj_handle offset");
    _Static_assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, wait_value) == 8, "0x1d wait_value offset");
    _Static_assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, syncobj_point) == 16, "0x1d syncobj_point offset");
    _Static_assert((unsigned long)DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT == 0x4018645dUL, "0x1d ioctl number mismatch");

    _Static_assert(sizeof(struct drm_nvidia_syncobj_get_syncfd_params) == 16, "0x1e size mismatch");
    _Static_assert(_Alignof(struct drm_nvidia_syncobj_get_syncfd_params) == 8, "0x1e align mismatch");
    _Static_assert(offsetof(struct drm_nvidia_syncobj_get_syncfd_params, syncobj_handle) == 0, "0x1e syncobj_handle offset");
    _Static_assert(offsetof(struct drm_nvidia_syncobj_get_syncfd_params, fd) == 4, "0x1e fd offset");
    _Static_assert((typeof(((struct drm_nvidia_syncobj_get_syncfd_params *)0)->fd))(-1) < 0,
                   "drm_nvidia_syncobj_get_syncfd_params.fd must be signed");
    _Static_assert(offsetof(struct drm_nvidia_syncobj_get_syncfd_params, syncobj_point) == 8, "0x1e syncobj_point offset");
    _Static_assert((unsigned long)DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD == 0xc010645eUL, "0x1e ioctl number mismatch");

    assert((nv_rs_drm_driver.driver_features & DRIVER_RENDER) != 0U);
    assert((nv_rs_drm_driver.driver_features & DRIVER_SYNCOBJ) != 0U);
    assert((nv_rs_drm_driver.driver_features & DRIVER_SYNCOBJ_TIMELINE) != 0U);
    assert(nv_rs_drm_driver.ioctls == nv_rs_drm_ioctls);
    assert(nv_rs_drm_driver.num_ioctls > DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT);
    assert(nv_rs_drm_driver.num_ioctls > DRM_NVIDIA_SYNCOBJ_GET_SYNCFD);
    assert(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT].cmd ==
           (unsigned int)DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT);
    assert(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT].func_name != NULL &&
           strcmp(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT].func_name,
                  "nv_rs_ioctl_semsurf_export_to_syncobj_point") == 0);
    assert(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT].flags == DRM_RENDER_ALLOW);

    assert(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SYNCOBJ_GET_SYNCFD].cmd ==
           (unsigned int)DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD);
    assert(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SYNCOBJ_GET_SYNCFD].func_name != NULL &&
           strcmp(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SYNCOBJ_GET_SYNCFD].func_name,
                  "nv_rs_ioctl_syncobj_get_syncfd") == 0);
    assert(nv_rs_drm_driver.ioctls[DRM_NVIDIA_SYNCOBJ_GET_SYNCFD].flags == DRM_RENDER_ALLOW);
    return 0;
}
"""
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "abi_probe"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", *drm_cflags, "-x", "c", "-", "-o", str(exe)],
                input=probe_c,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_0x1d_and_0x1e_ioctl_handlers_both_chain_alloc_modes(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static int nv_rs_create_sync_file_fd("),
                extract_function(source, "static int nv_rs_ioctl_semsurf_export_to_syncobj_point("),
                extract_function(source, "static int nv_rs_ioctl_syncobj_get_syncfd("),
            ]
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "syncobj_handlers"
            for flags in ([], ["-DNV_RS_HAVE_DMA_FENCE_CHAIN_ALLOC"]):
                with self.subTest(flags=flags):
                    subprocess.run(
                        [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", *flags, "-x", "c", "-", "-o", str(exe)],
                        input="\n".join([SYNCOBJ_MOCK, funcs, SYNCOBJ_CASES]),
                        text=True,
                        check=True,
                    )
                    subprocess.run([str(exe)], check=True)

    def test_color_mgmt_and_vrr_crtc_lifecycle(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        # Verify properties are enabled during KMS setup (before drm_dev_register).
        setup_fn = extract_function(source, "static int nv_rs_setup_kms_objects(")
        self.assertIn("drm_crtc_enable_color_mgmt(", setup_fn)
        self.assertIn("drm_mode_crtc_set_gamma_size(", setup_fn)
        self.assertIn("drm_connector_attach_vrr_capable_property(", setup_fn)

        # Extract the production INIT_DELAYED_WORK statement for color_retry_work so the
        # fixture executes the callback registered by nv_rs_setup_kms_objects().
        init_work_m = re.search(
            r"INIT_DELAYED_WORK\s*\(\s*&nv_dev->crtcs\[i\]\.color_retry_work\s*,[^;]+;",
            setup_fn,
            flags=re.S,
        )
        init_flip_m = re.search(
            r"INIT_DELAYED_WORK\s*\(\s*&nv_dev->crtcs\[i\]\.flip_latch_work\s*,[^;]+;",
            setup_fn,
            flags=re.S,
        )
        self.assertIsNotNone(init_work_m, "nv_rs_setup_kms_objects() must initialize color_retry_work")
        self.assertIsNotNone(init_flip_m, "nv_rs_setup_kms_objects() must initialize flip_latch_work")
        init_work_helper = (
            "static void init_crtc_color_work_from_prod(struct nv_rs_drm_device *nv_dev, u32 i) {\n"
            f"    {init_work_m.group(0)}\n"
            f"    {init_flip_m.group(0)}\n"
            "}\n"
        )

        funcs = "\n".join(
            [
                extract_function(source, "static int nv_rs_crtc_atomic_check("),
                extract_function(source, "static void nv_rs_crtc_publish_color_state("),
                extract_function(source, "static void nv_rs_crtc_clear_pending_color_locked("),
                extract_function(source, "static void nv_rs_crtc_deliver_event_locked("),
                extract_function(source, "static void nv_rs_crtc_cancel_failed_event("),
                extract_function(source, "static struct drm_pending_vblank_event *\nnv_rs_crtc_take_pending_color_event_locked("),
                extract_function(source, "static void nv_rs_crtc_settle_color_event("),
                extract_function(source, "static void nv_rs_crtc_pin_flip_old_fb_locked("),
                extract_function(source, "static u32 nv_rs_crtc_take_flip_old_fbs_locked("),
                extract_function(source, "static void nv_rs_crtc_put_flip_old_fbs("),
                extract_function(source, "static struct drm_framebuffer *\nnv_rs_crtc_swap_hw_scanout_fb_locked("),
                extract_function(source, "static struct drm_framebuffer *\nnv_rs_crtc_try_release_hw_scanout_fb_locked("),
                extract_function(source, "static struct drm_pending_vblank_event *\nnv_rs_crtc_take_pending_flip_event_locked("),
                extract_function(source, "static int nv_rs_crtc_build_color_req("),
                extract_function(source, "static noinline int nv_rs_crtc_apply_color_mgmt("),
                extract_function(source, "static void nv_rs_crtc_color_retry_work_fn("),
                extract_function(source, "static void nv_rs_crtc_flip_latch_work_fn("),
                init_work_helper,
                extract_function(source, "static void nv_rs_crtc_atomic_disable("),
                extract_function(source, "static void nv_rs_crtc_atomic_flush("),
                extract_function(source, "static void nv_rs_drm_cancel_async_work("),
            ]
        )
        # Verify shutdown runs BEFORE cancel_async_work on GPU removal & device teardown.
        for fn_sig in ("static void nv_rs_drm_destroy_device(", "static void nv_rs_drm_unplug_locked("):
            fn_body = extract_function(source, fn_sig)
            self.assertLess(
                fn_body.index("drm_atomic_helper_shutdown("),
                fn_body.index("nv_rs_drm_cancel_async_work("),
                f"{fn_sig} must shut down active heads before canceling async work",
            )
        self.assertIn(
            "nv_rs_drm_unplug_locked(",
            extract_function(source, "static void nv_rs_drm_cb_gpu_remove("),
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "color_vrr"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([COLOR_VRR_MOCK, funcs, COLOR_VRR_CASES]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_kms_abi_lut_entry_matches_uapi_drm_color_lut(self) -> None:
        abi_text = KMS_ABI_H.read_text(encoding="utf-8")
        lut_struct = extract_struct(abi_text, "struct nv_rs_kms_lut_entry {")
        drm_cflags, _, drm_mode_h = _discover_drm_uapi_compile_args()
        probe_c = (
            "#include <assert.h>\n"
            "#include <stddef.h>\n"
            "#include <stdint.h>\n"
            f"#include <{drm_mode_h}>\n"
            "typedef uint16_t u16;\n"
            + lut_struct
            + """
int main(void) {
    _Static_assert(sizeof(struct nv_rs_kms_lut_entry) == sizeof(struct drm_color_lut), "lut size mismatch");
    _Static_assert(offsetof(struct nv_rs_kms_lut_entry, red) == offsetof(struct drm_color_lut, red), "red offset");
    _Static_assert(offsetof(struct nv_rs_kms_lut_entry, green) == offsetof(struct drm_color_lut, green), "green offset");
    _Static_assert(offsetof(struct nv_rs_kms_lut_entry, blue) == offsetof(struct drm_color_lut, blue), "blue offset");
    _Static_assert(offsetof(struct nv_rs_kms_lut_entry, reserved) == offsetof(struct drm_color_lut, reserved), "reserved offset");
    return 0;
}
"""
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "lut_abi"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", *drm_cflags, "-x", "c", "-", "-o", str(exe)],
                input=probe_c,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_check_drm_ioctl_abi_rejects_missing_explicit_stock_620(self) -> None:
        env = dict(os.environ)
        env["STOCK_620_NVIDIA_SRC"] = "/nonexistent/ogkm-620.73.04/kernel-open"
        proc = subprocess.run(
            [sys.executable, str(ABI_CHECKER)],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 2, msg=proc.stdout + proc.stderr)
        self.assertIn("nv_drm_common_ioctl.h", proc.stderr)

    def test_check_drm_ioctl_abi_compiled_dispatch_table_ignores_commented_entries(self) -> None:
        mod = _load_abi_checker()

        drm_cflags, drm_h, _ = _discover_drm_uapi_compile_args()
        compiler = cc_cmd()
        rs_text = DRM_SOURCE.read_text(encoding="utf-8")
        expected = {s for s, _, _, _ in mod.DRM_IOCTL_SPECS} | {
            s for s, _, _, _ in mod.DRM_IOCTL_SPECS_620
        }
        active = mod.probe_rs_drm_ioctl_table_suffixes(
            rs_text,
            extra_args=drm_cflags,
            drm_header=drm_h,
            compiler=compiler,
        )
        self.assertEqual(active, expected)

        # Verify rs_drm_probe_source shares the same discovered DRM header & compiler contract.
        uapi_probe = mod.compile_and_run_c(
            mod.rs_drm_probe_source(
                mod.DRM_IOCTL_SPECS + mod.DRM_IOCTL_SPECS_620,
                drm_header=drm_h,
            ),
            drm_cflags,
            "rs_drm_uapi",
            compiler=compiler,
        )
        self.assertEqual(set(uapi_probe["ioctls"].keys()), expected)

        # Commenting out an R620 dispatch entry must remove it from the compiled table check.
        commented = rs_text.replace(
            "\tDRM_IOCTL_DEF_DRV(NVIDIA_SYNCOBJ_GET_SYNCFD,\n"
            "\t\t\t  nv_rs_ioctl_syncobj_get_syncfd, DRM_RENDER_ALLOW),",
            "\t/* DRM_IOCTL_DEF_DRV(NVIDIA_SYNCOBJ_GET_SYNCFD,\n"
            "\t\t\t  nv_rs_ioctl_syncobj_get_syncfd, DRM_RENDER_ALLOW), */",
            1,
        )
        self.assertNotEqual(commented, rs_text)
        active_commented = mod.probe_rs_drm_ioctl_table_suffixes(
            commented,
            extra_args=drm_cflags,
            drm_header=drm_h,
            compiler=compiler,
        )
        self.assertNotIn("SYNCOBJ_GET_SYNCFD", active_commented)
        self.assertEqual(expected - active_commented, {"SYNCOBJ_GET_SYNCFD"})

    def test_modeset_rm_backed_semsurf_observes_gpu_memory_and_fires_waiters(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static struct nv_rs_kms_semsurf *kms_semsurf_create("),
                extract_function(source, "static struct nv_rs_kms_semsurf *kms_semsurf_import("),
                extract_function(source, "static void kms_semsurf_waiter_put("),
                extract_function(source, "static void kms_semsurf_rm_callback_ex("),
                extract_function(source, "static void kms_semsurf_destroy("),
                extract_function(source, "static u64 kms_semsurf_read("),
                extract_function(source, "static void kms_semsurf_link_local("),
                extract_function(source, "static void kms_semsurf_unlink_local("),
                extract_function(source, "static void kms_semsurf_publish_unlock("),
                extract_function(source, "static int kms_semsurf_signal("),
                extract_function(source, "static int kms_semsurf_arm("),
                extract_function(source, "static int kms_semsurf_register_waiter("),
                extract_function(source, "static bool kms_semsurf_cancel_waiter("),
            ]
        )
        harness = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;
typedef int spinlock_t;
typedef long atomic_long_t;
typedef int64_t atomic64_t;
typedef struct { int v; } refcount_t;
typedef void (*nv_rs_kms_semsurf_cb_t)(void *ctx);

#define GFP_KERNEL 0
#define PAGE_SIZE 4096U
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_SUBDEVICE 0x80002U
#define NV_SEMSURF_CMD_REF_MEMORY        0x00da0001U
#define NV_SEMSURF_CMD_REGISTER_WAITER   0x00da0003U
#define NV_SEMSURF_CMD_SET_VALUE         0x00da0004U
#define NV_SEMSURF_CMD_UNREGISTER_WAITER 0x00da0005U
#define NV_ERR_NO_MEMORY                 0x00000051U
#define NV_ERR_BUSY_RETRY                0x00000003U
#define NV_RM_STATUS_ALREADY_SIGNALLED   0x0000007bU
#define usleep_range(lo, hi) do { (void)(lo); (void)(hi); } while (0)

static inline void refcount_set(refcount_t *r, int v) { r->v = v; }
static inline void refcount_inc(refcount_t *r) { assert(r->v > 0); r->v++; }
static inline bool refcount_dec_and_test(refcount_t *r) { assert(r->v > 0); return --r->v == 0; }

struct mock_alloc_rec { void *ptr; size_t size; bool live; u32 frees; };
static struct mock_alloc_rec mock_allocs[256];
static size_t mock_alloc_count = 0;
static const void *last_rm_kcb_ptr = NULL;
static void *mock_kzalloc_track(size_t sz, int fl) {
    (void)fl;
    void *p = calloc(1, sz);
    assert(p && mock_alloc_count < ARRAY_SIZE(mock_allocs));
    mock_allocs[mock_alloc_count].ptr = p;
    mock_allocs[mock_alloc_count].size = sz;
    mock_allocs[mock_alloc_count].live = true;
    mock_allocs[mock_alloc_count].frees = 0U;
    mock_alloc_count++;
    return p;
}
static void mock_kfree_track(void *p) {
    if (!p) return;
    for (size_t i = mock_alloc_count; i > 0; i--) {
        if (mock_allocs[i - 1].ptr == p) {
            assert(mock_allocs[i - 1].live);
            mock_allocs[i - 1].live = false;
            mock_allocs[i - 1].frees++;
            break;
        }
    }
    free(p);
}
static int mock_alloc_find_range(const void *p, size_t len) {
    uintptr_t a = (uintptr_t)p;
    for (size_t i = mock_alloc_count; i > 0; i--) {
        uintptr_t base = (uintptr_t)mock_allocs[i - 1].ptr;
        if (a >= base && a + len <= base + mock_allocs[i - 1].size)
            return (int)(i - 1);
    }
    return -1;
}
static bool mock_alloc_range_is_live(const void *p, size_t len) {
    int idx = mock_alloc_find_range(p, len);
    return idx >= 0 && mock_allocs[idx].live;
}
static u32 mock_alloc_range_frees(const void *p, size_t len) {
    int idx = mock_alloc_find_range(p, len);
    return idx >= 0 ? mock_allocs[idx].frees : 0U;
}
#define kzalloc(sz, fl) mock_kzalloc_track((sz), (fl))
#define kfree(p) mock_kfree_track((p))
#define kvcalloc(n, sz, fl) mock_kzalloc_track((size_t)(n) * (size_t)(sz), (fl))
#define kvfree(p) mock_kfree_track((p))
#define spin_lock_init(l) (*(l) = 0)
#define spin_lock_irqsave(l, f) do { (*(l))++; (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { assert(*(l) > 0); (*(l))--; (void)(f); } while (0)
#define atomic_long_inc_return(p) (++(*(p)))
#define atomic64_inc_return(p) (++(*(p)))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
}
static inline void list_del_init(struct list_head *e) { list_del(e); INIT_LIST_HEAD(e); }
static inline void list_move_tail(struct list_head *e, struct list_head *h) {
    list_del(e); list_add_tail(e, h);
}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
        struct list_head *first = list->next, *last = list->prev;
        first->prev = head; last->next = head->next;
        head->next->prev = last; head->next = first;
        INIT_LIST_HEAD(list);
    }
}
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_entry(ptr, type, member) container_of(ptr, type, member)
static inline void *ERR_PTR(long err) { return (void *)(intptr_t)err; }
static inline bool IS_ERR(const void *ptr) {
    return (uintptr_t)ptr >= (uintptr_t)-4095L;
}
static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
#define list_for_each_entry(pos, head, member) \
    for (pos = list_entry((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = list_entry(pos->member.next, __typeof__(*pos), member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_entry((head)->next, __typeof__(*pos), member), \
         n = list_entry(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = list_entry(n->member.next, __typeof__(*n), member))

struct nv_rs_kms_device { u32 gpu_id; u32 h_client; };
struct nv_rs_rm_kernel_cb_ex {
    void (*func)(void *arg, void *data, u32 h_event, u32 data_val, u32 status);
    void *arg;
};
struct nv_rs_kms_semsurf;
struct nv_rs_kms_semsurf_waiter {
    struct list_head link;
    struct nv_rs_kms_semsurf *ss;
    struct nv_rs_rm_kernel_cb_ex kcb;
    refcount_t refs;
    unsigned long id;
    u64 index;
    u64 wait_value;
    u64 post;
    nv_rs_kms_semsurf_cb_t cb;
    void *ctx;
    bool armed;
    bool rm_backed;
};
struct nv_rs_kms_semsurf {
    spinlock_t lock;
    u64 *values;
    u64 count;
    u32 rm_client;
    u32 rm_semsurf_handle;
    u32 rm_sem_mem_handle;
    u32 rm_max_mem_handle;
    struct list_head waiters;
    struct nv_rs_kms_semsurf_waiter *last_advance;
};

static atomic64_t nv_rs_kms_handle_gen = 0;
static atomic_long_t nv_rs_kms_waiter_id_gen = 0;

/* Simulated GPU-shared 0x00da backing memory and RM waiter table. */
static u64 gpu_sem_slots[16];
static int mock_dup_rc = 0;
static u32 mock_dup_last_h = 0;
static u32 mock_free_calls = 0;
static u32 mock_free_last_parent = 0;
static u32 mock_free_last_obj = 0;
struct mock_rm_free_rec { u32 root; u32 parent; u32 obj; };
static struct mock_rm_free_rec mock_free_log[32];
static u32 mock_free_log_n = 0;
struct mock_rm_reg_rec {
    bool active;
    u32 client;
    u32 handle;
    u64 index;
    u64 wait_value;
    u64 kcb_ptr;
    struct nv_rs_rm_kernel_cb_ex kcb;
};
static struct mock_rm_reg_rec mock_rm_regs[64];
static u32 mock_rm_active_regs(void) {
    u32 n = 0;
    for (u32 i = 0; i < 64; i++) {
        if (mock_rm_regs[i].active) n++;
    }
    return n;
}
static u32 mock_ref_rc = 0;
static u32 mock_waiter_rc = 0;
static u32 mock_setval_rc = 0;
static u32 mock_unreg_rc = 0;
static int mock_unreg_calls = 0;
static int mock_setval_calls = 0;
static int mock_setval_attempts = 0;
static u64 mock_setval_last_idx = 0;
static u64 mock_setval_last_val = 0;
static int mock_waiter_attempts = 0;
static u64 mock_waiter_last_idx = 0;
static u64 mock_waiter_last_val = 0;
static struct nv_rs_rm_kernel_cb_ex saved_rm_kcb;
static bool saved_rm_kcb_armed = false;
static int g_race_mode = 0; /* 3: immediate rm_cb during 0x00da0003 */
static void kms_semsurf_rm_callback_ex(void *arg, void *data, u32 h_event, u32 data_val, u32 status);
static void kms_semsurf_destroy(struct nv_rs_kms_device *dev, struct nv_rs_kms_semsurf *ss);

static int nv_rs_modeset_semsurf_import_dup(u32 gpu_id, u32 dst_c, u32 dst_p, u32 dst_h,
                                            u32 src_c, u32 src_h) {
    (void)gpu_id; (void)dst_c; (void)dst_p; (void)src_c; (void)src_h;
    if (mock_dup_rc == 0)
        mock_dup_last_h = dst_h;
    return mock_dup_rc;
}
static void kms_rm_free(u32 hr, u32 hp, u32 ho) {
    mock_free_calls++;
    mock_free_last_parent = hp;
    mock_free_last_obj = ho;
    if (mock_free_log_n < 32) {
        mock_free_log[mock_free_log_n].root = hr;
        mock_free_log[mock_free_log_n].parent = hp;
        mock_free_log[mock_free_log_n].obj = ho;
        mock_free_log_n++;
    }
    /* Purging the 0x00da object cancels all RM-queued registrations on it.
     * Verify every active registration still refers to a live waiter allocation
     * at the moment RM frees the handle (proving RM teardown precedes waiter kfree). */
    for (u32 i = 0; i < 64; i++) {
        if (mock_rm_regs[i].active && mock_rm_regs[i].client == hr &&
            mock_rm_regs[i].handle == ho) {
            assert(mock_alloc_range_is_live((const void *)(uintptr_t)mock_rm_regs[i].kcb_ptr,
                                            sizeof(struct nv_rs_rm_kernel_cb_ex)));
            mock_rm_regs[i].active = false;
        }
    }
}
static int nv_rs_modeset_read_semsurf(u32 hc, u32 hs, u64 idx, u64 *out) {
    (void)hc; (void)hs;
    if (idx >= 16) return -EINVAL;
    *out = gpu_sem_slots[idx];
    return 0;
}
static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *params, u32 sz) {
    if (cmd == NV_SEMSURF_CMD_REF_MEMORY) {
        u32 *r = (u32 *)params;
        assert(sz == 8);
        if (mock_ref_rc) return mock_ref_rc;
        r[0] = 0x5001U;
        r[1] = 0x5002U;
        return 0;
    }
    if (cmd == NV_SEMSURF_CMD_REGISTER_WAITER) {
        u64 *p = (u64 *)params;
        struct nv_rs_rm_kernel_cb_ex kcb_copy;
        assert(sz == 32);
        mock_waiter_attempts++;
        mock_waiter_last_idx = p[0];
        mock_waiter_last_val = p[1];
        if (mock_waiter_rc) return mock_waiter_rc;
        if (p[0] >= 16) return 0x2cU;
        last_rm_kcb_ptr = (const void *)(uintptr_t)p[3];
        assert(mock_alloc_range_is_live(last_rm_kcb_ptr, sizeof(kcb_copy)));
        kcb_copy = *(struct nv_rs_rm_kernel_cb_ex *)(uintptr_t)p[3];
        assert(kcb_copy.func == kms_semsurf_rm_callback_ex);
        if (gpu_sem_slots[p[0]] >= p[1]) return NV_RM_STATUS_ALREADY_SIGNALLED;
        saved_rm_kcb = kcb_copy;
        saved_rm_kcb_armed = true;
        {
            bool stored = false;
            for (u32 i = 0; i < 64; i++) {
                if (!mock_rm_regs[i].active) {
                    mock_rm_regs[i].active = true;
                    mock_rm_regs[i].client = hc;
                    mock_rm_regs[i].handle = ho;
                    mock_rm_regs[i].index = p[0];
                    mock_rm_regs[i].wait_value = p[1];
                    mock_rm_regs[i].kcb_ptr = p[3];
                    mock_rm_regs[i].kcb = kcb_copy;
                    stored = true;
                    break;
                }
            }
            assert(stored);
        }
        if (g_race_mode == 3) {
            /* RM callback fires immediately before 0x00da0003 returns 0. */
            g_race_mode = 0;
            gpu_sem_slots[p[0]] = p[1];
            for (u32 i = 0; i < 64; i++) {
                if (mock_rm_regs[i].active && mock_rm_regs[i].client == hc &&
                    mock_rm_regs[i].handle == ho && mock_rm_regs[i].index == p[0] &&
                    mock_rm_regs[i].wait_value == p[1] && mock_rm_regs[i].kcb_ptr == p[3]) {
                    mock_rm_regs[i].active = false;
                    break;
                }
            }
            saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ho, 0, 0);
        }
        return 0;
    }
    if (cmd == NV_SEMSURF_CMD_SET_VALUE) {
        u64 *p = (u64 *)params;
        assert(sz == 16);
        mock_setval_attempts++;
        mock_setval_last_idx = p[0];
        mock_setval_last_val = p[1];
        if (mock_setval_rc) return mock_setval_rc;
        if (p[0] >= 16) return 0x2cU;
        gpu_sem_slots[p[0]] = p[1];
        mock_setval_calls++;
        /* RM SET_VALUE dispatches satisfied waiters via their kernel callbacks. */
        for (u32 i = 0; i < 64; i++) {
            if (mock_rm_regs[i].active && mock_rm_regs[i].client == hc &&
                mock_rm_regs[i].handle == ho && mock_rm_regs[i].index == p[0] &&
                p[1] >= mock_rm_regs[i].wait_value) {
                struct nv_rs_rm_kernel_cb_ex fire = mock_rm_regs[i].kcb;
                mock_rm_regs[i].active = false;
                fire.func(fire.arg, NULL, ho, 0, 0);
            }
        }
        return 0;
    }
    if (cmd == NV_SEMSURF_CMD_UNREGISTER_WAITER) {
        u64 *p = (u64 *)params;
        assert(sz == 24);
        if (mock_unreg_rc) return mock_unreg_rc;
        for (u32 i = 0; i < 64; i++) {
            if (mock_rm_regs[i].active &&
                mock_rm_regs[i].client == hc &&
                mock_rm_regs[i].handle == ho &&
                mock_rm_regs[i].index == p[0] &&
                mock_rm_regs[i].wait_value == p[1] &&
                mock_rm_regs[i].kcb_ptr == p[2]) {
                mock_rm_regs[i].active = false;
                mock_unreg_calls++;
                saved_rm_kcb_armed = false;
                return 0;
            }
        }
        return 0x57U;
    }
    return 0x56U;
}
"""
        cases = r"""
static int cb_fired = 0;
static void *cb_last_ctx = NULL;
static void on_waiter_fired(void *ctx) {
    cb_fired++;
    cb_last_ctx = ctx;
}

int main(void) {
    struct nv_rs_kms_device dev = { .h_client = 0xc1d00001U };
    struct nv_rs_kms_semsurf *ss;
    struct nv_rs_kms_semsurf_waiter *w1 = NULL, *w2 = NULL, *w3 = NULL;

    /* 1. Unauthorized import returns -EPERM without freeing an unacquired duplicate handle;
     * self-client alias returns -EINVAL; REF_MEMORY failure frees duplicate under SUBDEVICE. */
    mock_free_calls = 0;
    mock_dup_last_h = 0;
    mock_dup_rc = -EPERM;
    ss = kms_semsurf_import(&dev, 0x1001U, 0x2001U, 4096);
    assert(IS_ERR(ss) && PTR_ERR(ss) == -EPERM && mock_free_calls == 0);
    ss = kms_semsurf_import(&dev, dev.h_client, 0x2001U, 4096);
    assert(IS_ERR(ss) && PTR_ERR(ss) == -EINVAL && mock_free_calls == 0);
    mock_dup_rc = 0;
    mock_ref_rc = 0x56U;
    ss = kms_semsurf_import(&dev, 0x1001U, 0x2001U, 4096);
    assert(IS_ERR(ss) && PTR_ERR(ss) == -EINVAL);
    assert(mock_free_calls == 1 && mock_free_last_parent == NV_KMS_H_SUBDEVICE &&
           mock_free_last_obj == mock_dup_last_h && mock_dup_last_h != 0);
    mock_ref_rc = 0;

    /* 2. Successful import reads live GPU memory slot 0 (NOT disconnected ss->values). */
    gpu_sem_slots[0] = 0;
    ss = kms_semsurf_import(&dev, 0x1001U, 0x2001U, 4096);
    assert(!IS_ERR(ss) && ss != NULL && ss->rm_client == dev.h_client && ss->rm_semsurf_handle != 0U);
    assert(kms_semsurf_read(ss, 0) == 0);
    gpu_sem_slots[0] = 1;
    assert(kms_semsurf_read(ss, 0) == 1);

    /* 3. Registering waiter for already-reached value 1 returns 1 immediately via 0x00da0003
     * and releases its waiter allocation once without leaving an RM registration active. */
    {
        u32 regs_before = mock_rm_active_regs();
        int idx;
        last_rm_kcb_ptr = NULL;
        assert(kms_semsurf_register_waiter(ss, 0, 1, on_waiter_fired, (void *)0x11, &w1) == 1);
        assert(w1 == NULL && cb_fired == 0);
        assert(last_rm_kcb_ptr != NULL);
        idx = mock_alloc_find_range(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex));
        assert(idx >= 0 && !mock_allocs[idx].live && mock_allocs[idx].frees == 1U);
        assert(mock_rm_active_regs() == regs_before);
    }

    /* 4. Registering waiter for future value 2: RM kernel callback fires waiter once and frees it. */
    assert(kms_semsurf_register_waiter(ss, 0, 2, on_waiter_fired, (void *)0x22, &w1) == 0);
    assert(w1 != NULL && saved_rm_kcb_armed);
    gpu_sem_slots[0] = 2;
    for (u32 ri = 0; ri < 64; ri++) {
        if (mock_rm_regs[ri].active && mock_rm_regs[ri].index == 0 && mock_rm_regs[ri].wait_value == 2) {
            mock_rm_regs[ri].active = false;
            break;
        }
    }
    saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ss->rm_semsurf_handle, 0, 0);
    assert(cb_fired == 1 && cb_last_ctx == (void *)0x22);
    assert(!mock_alloc_range_is_live(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)));
    assert(!kms_semsurf_cancel_waiter(ss, w1));

    /* 5. Cancel waiter unregisters via 0x00da0005 and frees allocation once. */
    assert(kms_semsurf_register_waiter(ss, 0, 10, on_waiter_fired, (void *)0x44, &w2) == 0);
    assert(kms_semsurf_cancel_waiter(ss, w2));
    assert(mock_unreg_calls == 1);
    assert(!mock_alloc_range_is_live(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)));
    assert(mock_alloc_range_frees(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)) == 1U);

    /* 6. Cancel racing with in-flight callback (0x00da0005 returns 0x57): returns false,
     * waiter stays alive until callback executes without UAF. */
    assert(kms_semsurf_register_waiter(ss, 0, 15, on_waiter_fired, (void *)0x45, &w2) == 0);
    mock_unreg_rc = 0x57U;
    assert(!kms_semsurf_cancel_waiter(ss, w2));
    assert(mock_alloc_range_is_live(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)));
    mock_unreg_rc = 0;
    for (u32 ri = 0; ri < 64; ri++) {
        if (mock_rm_regs[ri].active && mock_rm_regs[ri].index == 0 && mock_rm_regs[ri].wait_value == 15) {
            mock_rm_regs[ri].active = false;
            break;
        }
    }
    saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ss->rm_semsurf_handle, 0, 0);
    assert(cb_fired == 2 && cb_last_ctx == (void *)0x45);
    assert(!mock_alloc_range_is_live(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)));

    /* 7. kms_semsurf_signal updates GPU memory via 0x00da0004 and RM dispatches waiters. */
    assert(kms_semsurf_register_waiter(ss, 0, 20, on_waiter_fired, (void *)0x55, &w3) == 0);
    assert(kms_semsurf_signal(ss, 0, 20) == 0);
    assert(mock_setval_calls == 1 && gpu_sem_slots[0] == 20 && cb_fired == 3 && cb_last_ctx == (void *)0x55);

    /* 8. Synchronous RM callback firing during 0x00da0003 stays refcounted until return (zero UAF)! */
    g_race_mode = 3;
    assert(kms_semsurf_register_waiter(ss, 0, 50, on_waiter_fired, (void *)0x88, &w3) == 0);
    assert(cb_fired == 4 && cb_last_ctx == (void *)0x88);
    assert(!mock_alloc_range_is_live(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)));
    assert(mock_alloc_range_frees(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex)) == 1U);

    /* 9. BUSY_RETRY (0x03) on BOTH 0x00da0004 (signal) AND 0x00da0003 (register waiter) maps to
     * -EAGAIN in a single RM attempt, leaving GPU slot unchanged / invoking no callback, and
     * releasing the waiter allocation with no leaked RM registration. (PRRT_kwDOV-kH5s7E3aXi) */
    {
        int sv_att = mock_setval_attempts;
        u64 prev_gpu_val = gpu_sem_slots[0];
        mock_setval_rc = NV_ERR_BUSY_RETRY;
        assert(kms_semsurf_signal(ss, 0, 51) == -EAGAIN);
        assert(mock_setval_attempts == sv_att + 1 &&
               mock_setval_last_idx == 0ULL && mock_setval_last_val == 51ULL &&
               gpu_sem_slots[0] == prev_gpu_val);
        mock_setval_rc = 0;
    }
    {
        size_t allocs_before = mock_alloc_count;
        u32 regs_before = mock_rm_active_regs();
        int wa_att = mock_waiter_attempts;
        int cb_before = cb_fired;
        mock_waiter_rc = NV_ERR_BUSY_RETRY;
        w3 = (struct nv_rs_kms_semsurf_waiter *)0xdeadbeef;
        assert(kms_semsurf_register_waiter(ss, 0, 55, on_waiter_fired, (void *)0x89, &w3) == -EAGAIN);
        assert(mock_waiter_attempts == wa_att + 1 &&
               mock_waiter_last_idx == 0ULL && mock_waiter_last_val == 55ULL &&
               cb_fired == cb_before);
        assert(w3 == NULL && list_empty(&ss->waiters));
        assert(mock_rm_active_regs() == regs_before);
        assert(mock_alloc_count > allocs_before);
        for (size_t ai = allocs_before; ai < mock_alloc_count; ai++) {
            assert(!mock_allocs[ai].live && mock_allocs[ai].frees == 1U);
        }
        mock_waiter_rc = 0;
    }

    /* 10. Destroy frees the 0x00da handle FIRST (purging RM callbacks) and releases all pending waiters. */
    {
        struct nv_rs_kms_semsurf_waiter *pending4[4];
        int pending_idx[4];
        int ss_idx = mock_alloc_find_range(ss, sizeof(*ss));
        int vals_idx = mock_alloc_find_range(ss->values, sizeof(u64));
        u32 expected_ss_handle = ss->rm_semsurf_handle;
        u32 expected_sem_mem = ss->rm_sem_mem_handle;
        u32 expected_max_mem = ss->rm_max_mem_handle;
        u32 free_log_before_destroy = mock_free_log_n;
        assert(ss_idx >= 0 && mock_allocs[ss_idx].live);
        assert(vals_idx >= 0 && mock_allocs[vals_idx].live);
        for (int i = 0; i < 4; i++) {
            assert(kms_semsurf_register_waiter(ss, 0, 500 + (u64)i, on_waiter_fired,
                                               (void *)(uintptr_t)(0x100 + i), &pending4[i]) == 0);
            pending_idx[i] = mock_alloc_find_range(last_rm_kcb_ptr, sizeof(struct nv_rs_rm_kernel_cb_ex));
            assert(pending_idx[i] >= 0 && mock_allocs[pending_idx[i]].live);
        }
        kms_semsurf_destroy(&dev, ss);
        assert(!mock_allocs[ss_idx].live && mock_allocs[ss_idx].frees == 1U);
        assert(!mock_allocs[vals_idx].live && mock_allocs[vals_idx].frees == 1U);
        for (int i = 0; i < 4; i++) {
            assert(!mock_allocs[pending_idx[i]].live && mock_allocs[pending_idx[i]].frees == 1U);
        }
        assert(mock_rm_active_regs() == 0U);
        assert(mock_free_log_n == free_log_before_destroy + 3U);
        assert(mock_free_log[free_log_before_destroy + 0].root == dev.h_client &&
               mock_free_log[free_log_before_destroy + 0].parent == NV_KMS_H_SUBDEVICE &&
               mock_free_log[free_log_before_destroy + 0].obj == expected_ss_handle);
        assert(mock_free_log[free_log_before_destroy + 1].root == dev.h_client &&
               mock_free_log[free_log_before_destroy + 1].parent == NV_KMS_H_DEVICE &&
               mock_free_log[free_log_before_destroy + 1].obj == expected_max_mem);
        assert(mock_free_log[free_log_before_destroy + 2].root == dev.h_client &&
               mock_free_log[free_log_before_destroy + 2].parent == NV_KMS_H_DEVICE &&
               mock_free_log[free_log_before_destroy + 2].obj == expected_sem_mem);
    }
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "semsurf_rm_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_drm_probe_orders_connectors_before_color_mgmt_and_checks_ctm(self) -> None:
        drm_text = DRM_SOURCE.read_text(encoding="utf-8")
        setup_fn = extract_function(drm_text, "static int nv_rs_setup_kms_objects(")
        q_idx = setup_fn.index("nv_kms.query_connectors(")
        c_idx = setup_fn.index("drm_crtc_enable_color_mgmt(")
        self.assertLess(q_idx, c_idx, "query_connectors() must populate has_physical_connectors before color mgmt gating")
        # Extract and execute the legacy 1024-entry gamma-store initialization from
        # nv_rs_setup_kms_objects() and check all three channels (including 255, 256, 1023).
        gamma_start = setup_fn.index("if (drm_mode_crtc_set_gamma_size(")
        depth = 0
        pos = gamma_start
        seen_else = False
        gamma_end = -1
        while pos < len(setup_fn):
            ch = setup_fn[pos]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    rest = setup_fn[pos + 1 :].lstrip()
                    if not seen_else and rest.startswith("else"):
                        seen_else = True
                    else:
                        gamma_end = pos + 1
                        break
            pos += 1
        self.assertGreater(gamma_end, gamma_start, "failed to extract gamma_store init block")
        gamma_block = setup_fn[gamma_start:gamma_end]
        gamma_harness = (
            "#include <assert.h>\n"
            "#include <stdint.h>\n"
            "#include <stdlib.h>\n"
            "typedef uint16_t u16; typedef uint32_t u32;\n"
            "#define NV_RS_KMS_LUT_MAX_ENTRIES 1024U\n"
            "#define pr_warn(...) ((void)0)\n"
            "struct drm_crtc { u32 gamma_size; u16 *gamma_store; };\n"
            "struct nv_rs_drm_crtc { struct drm_crtc base; };\n"
            "struct nv_rs_drm_device { struct nv_rs_drm_crtc crtcs[1]; };\n"
            "static int drm_mode_crtc_set_gamma_size(struct drm_crtc *crtc, int gamma_size) {\n"
            "    u32 j;\n"
            "    crtc->gamma_size = (u32)gamma_size;\n"
            "    crtc->gamma_store = calloc(3U * (size_t)gamma_size, sizeof(u16));\n"
            "    assert(crtc->gamma_store != NULL);\n"
            "    /* Mirror Linux drm_mode_crtc_set_gamma_size() default (j << 8) wrap at 256. */\n"
            "    for (j = 0; j < (u32)gamma_size; j++) {\n"
            "        crtc->gamma_store[j] = (u16)(j << 8);\n"
            "        crtc->gamma_store[gamma_size + j] = (u16)(j << 8);\n"
            "        crtc->gamma_store[2 * gamma_size + j] = (u16)(j << 8);\n"
            "    }\n"
            "    return 0;\n"
            "}\n"
            "int main(void) {\n"
            "    struct nv_rs_drm_device nv_dev_obj = { 0 };\n"
            "    struct nv_rs_drm_device *nv_dev = &nv_dev_obj;\n"
            "    u32 i = 0U;\n"
            + gamma_block
            + "\n"
            "    {\n"
            "        const u16 *r = nv_dev->crtcs[0].base.gamma_store;\n"
            "        const u16 *g = r + 1024U;\n"
            "        const u16 *b = g + 1024U;\n"
            "        assert(nv_dev->crtcs[0].base.gamma_size == 1024U);\n"
            "        for (u32 j = 0; j < 1024U; j++) {\n"
            "            u16 exp = (u16)((j * 65535U + 511U) / 1023U);\n"
            "            assert(r[j] == exp && g[j] == exp && b[j] == exp);\n"
            "        }\n"
            "        assert(r[0] == 0U && g[0] == 0U && b[0] == 0U);\n"
            "        assert(r[255] == 16336U && g[255] == 16336U && b[255] == 16336U);\n"
            "        assert(r[256] == 16400U && g[256] == 16400U && b[256] == 16400U);\n"
            "        assert(r[1023] == 65535U && g[1023] == 65535U && b[1023] == 65535U);\n"
            "        free(nv_dev->crtcs[0].base.gamma_store);\n"
            "    }\n"
            "    return 0;\n"
            "}\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "gamma_init_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=gamma_harness,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

        reg_fn = extract_function(drm_text, "static int nv_rs_drm_register_gpu(")
        s_idx = reg_fn.index("nv_rs_setup_kms_objects(")
        r_idx = reg_fn.index("drm_dev_register(")
        self.assertLess(s_idx, r_idx, "nv_rs_setup_kms_objects() must run before drm_dev_register()")

        atomic_chk = extract_function(drm_text, "static int nv_rs_crtc_atomic_check(")
        self.assertIn("nv_rs_drm_ctm_to_csc(", atomic_chk)

        modeset_text = MODESET_SOURCE.read_text(encoding="utf-8")
        init_luts = extract_function(modeset_text, "static void kms_init_head_luts(")
        self.assertIn("kms_alloc_memory_internal(dev, 65536ULL, 0, 0, 0,", init_luts)
        self.assertIn("kms_rm_free_status(h_client, NV_KMS_H_DEVICE", init_luts)
        self.assertIn("if (rm_clean)", init_luts)
        alloc_fn = extract_function(modeset_text, "static struct nv_rs_kms_memory *\nkms_alloc_memory_internal(")
        self.assertIn("out_retained_vram_token", alloc_fn)
        self.assertIn("kms_rm_free_confirmed", alloc_fn)

    def test_modeset_init_head_luts_vidmem_and_fallback(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static void kms_release_lut_vidmem_entry("),
                extract_function(source, "static void kms_init_head_luts("),
            ]
        )
        harness = r"""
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
#define __force
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 2
#define NV_RS_KMS_LUT_SURFACE_BYTES (1029U * 8U)
#define NV_RS_KMS_ILUT_OFF 0x0000U
#define NV_RS_KMS_OLUT_OFF 0x2100U
#define NV_RS_KMS_LUT_BUF_SIZE 0x5000U
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_SUBDEVICE 0x80002U
#define NV_KMS_H_CORE_CH 0x80020U
#define NV_KMS_H_WIN_CH_BASE 0x80030U
#define NV_KMS_H_LUT_MEM_BASE 0x80060U
#define NV_KMS_H_LUT_CTX_BASE 0x80068U
#define kzalloc(sz, fl) calloc(1, (sz))
#define kfree free
#define kvzalloc(sz, fl) calloc(1, (sz))
#define kvfree free
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define wmb() ((void)0)
#define dma_wmb() ((void)0)
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}

struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; void *os_handle; };
struct nv_rs_modeset_parked_vram { u32 gpu_id; u32 h_client; u64 token; struct list_head link; };
struct nv_rs_kms_memory {
    u64 size; u8 is_vidmem; u64 vram_offset; u64 vram_token; u64 bar1_phys; u64 bar1_cookie;
    void *kmap_addr; u32 rm_mem_handle; u32 rm_ctxdma_handle;
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; struct nv_rs_modeset_parked_vram *vram_park; };
/* #1272 dynamic BAR1 hooks referenced by the extracted code. */
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
struct nv_rs_kms_retained_luts {
    struct list_head link; u32 gpu_id; u32 h_client;
    struct nv_rs_modeset_dma_buf bufs[NV_RS_KMS_MAX_HEADS];
    u64 vram_tokens[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_parked_vram *vram_parks[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_vram_list;
};
struct nv_rs_kms_gpu_caps { u32 core_channel_class; u32 window_channel_class; u64 bar1_phys; };
struct nv_rs_kms_head_state {
    struct nv_rs_modeset_dma_buf lut_buf;
    struct nv_rs_kms_memory *lut_mem;
    void *lut_bar1_va;
    u64 lut_vram_token;
    struct nv_rs_modeset_parked_vram *lut_vram_park;
    bool lut_rm_retained;
    u8 *lut_shadow;
    u32 lut_ctxdma;
    bool lut_ready;
};
struct nv_rs_kms_device {
    u32 gpu_id, h_client, num_heads;
    bool rm_open, rm_disp_ready, hw_channels_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
    struct nv_rs_kms_retained_luts *lut_retention;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    struct list_head retained_vram_list;
};

static int nv_rs_kms_lock = 0;
static u8 mock_vram_bar1[NV_RS_KMS_LUT_BUF_SIZE];
static u8 mock_sysmem_dma[NV_RS_KMS_LUT_BUF_SIZE];
static bool mock_vidmem_ok = true;
static bool mock_ioremap_ok = true;
static u64 mock_vram_token_val = 0ULL;
static u64 mock_failed_alloc_retained_tok = 0ULL;
static u32 mock_rm_free_rc = 0U;
static int mock_vidmem_alloc_calls = 0;
static int mock_dma_alloc_calls = 0;
static int mock_alloc_seq[8]; /* 1 = vidmem attempt, 2 = sysmem dma alloc */
static int mock_alloc_seq_n = 0;
static int mock_vram_free_calls = 0;
static int mock_bar1_reads = 0;

static void memcpy_toio(void *dst, const void *src, size_t n) { memcpy(dst, src, n); }
static u32 readl(const void *p) { (void)p; mock_bar1_reads++; return 0; }
static void *ioremap_wc(u64 phys, size_t sz) { (void)phys; (void)sz; return mock_ioremap_ok ? mock_vram_bar1 : NULL; }
static void iounmap(void *p) { (void)p; }
static struct nv_rs_kms_memory *kms_alloc_memory_internal(struct nv_rs_kms_device *d, u64 sz, u8 bl, u8 cmp, u32 fl, bool static_bar1_only, u64 *out_retained, struct nv_rs_modeset_parked_vram **out_park) {
    (void)bl; (void)cmp; (void)fl;
    mock_vidmem_alloc_calls++;
    if (mock_alloc_seq_n < 8) mock_alloc_seq[mock_alloc_seq_n++] = 1;
    /* LUT ioremaps have no BAR1 revoker: never accept a dynamic BAR1 window. */
    assert(static_bar1_only);
    if (out_retained) *out_retained = 0ULL;
    if (out_park) *out_park = NULL;
    if (!mock_vidmem_ok) {
        if (out_retained) *out_retained = mock_failed_alloc_retained_tok;
        if (out_park && mock_failed_alloc_retained_tok != 0ULL)
            *out_park = calloc(1, sizeof(**out_park));
        return NULL;
    }
    struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));
    INIT_LIST_HEAD(&e->link);
    e->mem.size = sz; e->mem.is_vidmem = 1; e->mem.vram_offset = 0x400000ULL; e->mem.bar1_phys = 0xf0000000ULL;
    e->mem.vram_token = mock_vram_token_val;
    if (mock_vram_token_val != 0ULL)
        e->vram_park = calloc(1, sizeof(*e->vram_park));
    e->mem.rm_mem_handle = 0x00090042U;
    e->mem.rm_ctxdma_handle = 0x000a0042U;
    list_add_tail(&e->link, &d->mem_list);
    return &e->mem;
}
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {
    (void)d; free(e);
}
static void nv_rs_modeset_vram_free(u32 id, u64 tok) { (void)id; (void)tok; mock_vram_free_calls++; }
static int nv_rs_modeset_dma_alloc(u32 id, u64 sz, struct nv_rs_modeset_dma_buf *b) {
    (void)id; mock_dma_alloc_calls++;
    if (mock_alloc_seq_n < 8) mock_alloc_seq[mock_alloc_seq_n++] = 2;
    b->cpu_va = mock_sysmem_dma; b->dma_addr = 0x100000ULL; b->size = sz; b->os_handle = (void *)0x1;
    return 0;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) { memset(b, 0, sizeof(*b)); }
static int nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 h, u32 cl, u64 a, u64 s, u32 k, u32 f) {
    (void)g;(void)c;(void)d;(void)h;(void)cl;(void)a;(void)s;(void)k;(void)f; return 0;
}
static int nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 s, u32 h, u32 m, u32 f, u64 o, u64 l) {
    (void)g;(void)c;(void)d;(void)s;(void)h;(void)m;(void)f;(void)o;(void)l; return 0;
}
static int nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 h) {
    (void)g;(void)c;(void)ch;(void)h; return 0;
}
static u32 kms_rm_free_status(u32 c, u32 p, u32 h) { (void)c;(void)p;(void)h; return mock_rm_free_rc; }
static int nv_rs_drm_pack_ilut_direct10(const void *e, u32 n, u8 *out, u32 len) {
    assert(e == NULL && n == 0 && len >= NV_RS_KMS_LUT_SURFACE_BYTES);
    out[32] = 0x55U; return 0;
}
static int nv_rs_drm_pack_olut_direct10(const void *e, u32 n, u8 *out, u32 len) {
    assert(e == NULL && n == 0 && len >= NV_RS_KMS_LUT_SURFACE_BYTES);
    out[32] = 0xaaU; return 0;
}
"""
        cases = r"""
int main(void) {
    struct nv_rs_kms_device dev;

    /* 1. Discrete Ada (C77D, bar1_phys != 0): allocates VIDMEM LUT + preallocates lut_retention,
     * pre-packs identity ILUT/OLUT, flushes BAR1 WC with readl, and NEVER allocates sysmem 0x003e! */
    memset(&dev, 0, sizeof(dev));
    INIT_LIST_HEAD(&dev.mem_list);
    memset(mock_vram_bar1, 0, sizeof(mock_vram_bar1));
    dev.gpu_id = 0x100; dev.h_client = 0xc1d00001U; dev.num_heads = 1;
    dev.rm_open = true; dev.rm_disp_ready = true; dev.hw_channels_ready = true;
    dev.win_ready[0] = true; dev.caps.core_channel_class = 0xc77dU; dev.caps.window_channel_class = 0xc77eU; dev.caps.bar1_phys = 0xe0000000ULL;
    mock_vidmem_ok = true; mock_ioremap_ok = true; mock_vram_token_val = 0ULL; mock_dma_alloc_calls = 0; mock_bar1_reads = 0;
    kms_init_head_luts(&dev);
    assert(dev.heads[0].lut_ready && dev.heads[0].lut_mem != NULL && dev.heads[0].lut_bar1_va == mock_vram_bar1);
    assert(dev.lut_retention != NULL && dev.heads[0].lut_ctxdma == 0x000a0042U && dev.heads[0].lut_buf.os_handle == NULL);
    assert(mock_dma_alloc_calls == 0 && mock_bar1_reads == 1);
    assert(mock_vram_bar1[NV_RS_KMS_ILUT_OFF + 32] == 0x55U && mock_vram_bar1[NV_RS_KMS_OLUT_OFF + 32] == 0xaaU);
    kms_release_lut_vidmem_entry(&dev, &dev.heads[0], dev.heads[0].lut_mem, false);
    free(dev.heads[0].lut_shadow); free(dev.lut_retention);

    /* 1b. Allocator-backed VIDMEM LUT (vram_token != 0) whose ioremap fails AND child RM free fails:
     * MUST NOT return vram_token to allocator yet; retains it on hs->lut_vram_token for close/root-free! */
    memset(&dev, 0, sizeof(dev));
    INIT_LIST_HEAD(&dev.mem_list);
    dev.gpu_id = 0x100; dev.h_client = 0xc1d00001U; dev.num_heads = 1;
    dev.rm_open = true; dev.rm_disp_ready = true; dev.hw_channels_ready = true;
    dev.win_ready[0] = true; dev.caps.core_channel_class = 0xc77dU; dev.caps.window_channel_class = 0xc77eU; dev.caps.bar1_phys = 0xe0000000ULL;
    mock_vidmem_ok = true; mock_ioremap_ok = false; mock_vram_token_val = 0x7777ULL; mock_rm_free_rc = 0x56U;
    mock_vram_free_calls = 0; mock_dma_alloc_calls = 0;
    kms_init_head_luts(&dev);
    assert(!dev.heads[0].lut_ready && mock_vram_free_calls == 0 && dev.heads[0].lut_vram_token == 0x7777ULL);
    assert(dev.heads[0].lut_vram_park != NULL);
    assert(dev.lut_retention != NULL);
    free(dev.heads[0].lut_vram_park);
    free(dev.lut_retention);
    mock_ioremap_ok = true; mock_vram_token_val = 0ULL; mock_rm_free_rc = 0U;

    /* 2. Discrete Ada VRAM failure MUST NOT fall back to sysmem 0x003e (prevents Xid 56 0x44/0x20),
     * and if kms_alloc_memory_internal retained a VRAM token after RM child-free failure (C147O),
     * kms_init_head_luts preserves it on hs->lut_vram_token for close/root-free retirement! */
    memset(&dev, 0, sizeof(dev));
    INIT_LIST_HEAD(&dev.mem_list);
    dev.gpu_id = 0x100; dev.h_client = 0xc1d00001U; dev.num_heads = 1;
    dev.rm_open = true; dev.rm_disp_ready = true; dev.hw_channels_ready = true;
    dev.win_ready[0] = true; dev.caps.core_channel_class = 0xc77dU; dev.caps.window_channel_class = 0xc77eU; dev.caps.bar1_phys = 0xe0000000ULL;
    mock_vidmem_ok = false; mock_failed_alloc_retained_tok = 0x8888ULL; mock_dma_alloc_calls = 0;
    kms_init_head_luts(&dev);
    assert(!dev.heads[0].lut_ready && mock_dma_alloc_calls == 0 && dev.heads[0].lut_vram_token == 0x8888ULL);
    assert(dev.heads[0].lut_vram_park != NULL);
    free(dev.heads[0].lut_vram_park); dev.heads[0].lut_vram_park = NULL;
    mock_failed_alloc_retained_tok = 0ULL;

    /* 3. Blackwell (C97D/C97E) fresh device fallback when VRAM alloc fails (returning no retained
     * token) MUST allocate BOTH the sysmem LUT and a fresh lut_retention container! */
    free(dev.lut_retention);
    memset(&dev, 0, sizeof(dev));
    INIT_LIST_HEAD(&dev.mem_list);
    dev.gpu_id = 0x100; dev.h_client = 0xc1d00001U; dev.num_heads = 1;
    dev.rm_open = true; dev.rm_disp_ready = true; dev.hw_channels_ready = true;
    dev.win_ready[0] = true; dev.caps.core_channel_class = 0xc97dU; dev.caps.window_channel_class = 0xc97eU; dev.caps.bar1_phys = 0xe0000000ULL;
    mock_vidmem_ok = false; mock_failed_alloc_retained_tok = 0ULL;
    mock_vidmem_alloc_calls = 0; mock_dma_alloc_calls = 0; mock_alloc_seq_n = 0;
    assert(dev.lut_retention == NULL && dev.heads[0].lut_vram_token == 0ULL);
    kms_init_head_luts(&dev);
    assert(mock_vidmem_alloc_calls == 1 && mock_dma_alloc_calls == 1 &&
           mock_alloc_seq_n == 2 && mock_alloc_seq[0] == 1 && mock_alloc_seq[1] == 2);
    assert(dev.heads[0].lut_ready && dev.lut_retention != NULL && dev.heads[0].lut_vram_token == 0ULL);
    assert(mock_sysmem_dma[NV_RS_KMS_ILUT_OFF + 32] == 0x55U && mock_sysmem_dma[NV_RS_KMS_OLUT_OFF + 32] == 0xaaU);
    free(dev.lut_retention);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_init_head_luts_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_revoke_bar1_unmaps_static_lut_only_on_permanent_removal(self) -> None:
        """PRRT_kwDOV-kH5s7FWdD8: permanent GPU removal (`include_static == true`) must
        unmap and clear each head's static LUT BAR1 mapping under `dev->commit_lock`,
        while dynamic-only revocation (`include_static == false`) preserves it."""
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static bool kms_head_lut_backed("),
                extract_function(source, "static int kms_validate_color_locked("),
                extract_function(source, "static int kms_stage_color_locked("),
                extract_function(source, "static u32 kms_get_head_features_locked("),
                extract_function(source, "static noinline int kms_set_lut("),
                extract_function(source, "static void kms_revoke_bar1("),
            ]
        )
        harness = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;
#define __iomem
#define noinline
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_LUT_MAX_ENTRIES 1024U
#define NV_RS_KMS_LUT_SURFACE_BYTES 0x2080U
#define NV_RS_KMS_ILUT_OFF 0x0000U
#define NV_RS_KMS_OLUT_OFF 0x2100U
#define NV_RS_KMS_LUT_BUF_SIZE 0x5000U
#define NV_RS_KMS_HEAD_FEAT_COLOR_MGMT (1U << 0)
#define NV_RS_KMS_HEAD_FEAT_VRR        (1U << 1)
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define NVDISP_CORE_HEAD_BASE   0x2000U
#define NVDISP_CORE_UPDATE      0x0200U
#define NVDISP_WIN_SET_CONTROL  0x0208U
#define NVDISP_WIN_UPDATE       0x0200U
#define kvzalloc(sz, fl) calloc(1, (sz))
#define wmb() ((void)0)
#define dma_wmb() ((void)0)

#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))

static int nv_rs_kms_lock = 0;
static int nv_rs_kms_open_lock = 0;
static int open_lock_acquires = 0;
static int lock_event_log[32];
static int lock_event_n = 0;
/* Event codes: 1 = open_lock unlock, 2 = kms_lock lock */
#define mutex_lock(m) do { \
    if ((m) == &nv_rs_kms_open_lock) open_lock_acquires++; \
    if ((m) == &nv_rs_kms_lock && lock_event_n < 32) lock_event_log[lock_event_n++] = 2; \
    (*(m))++; \
} while (0)
#define mutex_unlock(m) do { \
    assert(*(m) > 0); \
    if ((m) == &nv_rs_kms_open_lock && lock_event_n < 32) lock_event_log[lock_event_n++] = 1; \
    (*(m))--; \
} while (0)

struct nv_rs_kms_lut_entry { u16 red, green, blue, reserved; };
struct nv_rs_kms_color_state {
    u32 head;
    u8 degamma_enabled, gamma_enabled, ctm_enabled, pad;
    u32 degamma_len, gamma_len;
    const struct nv_rs_kms_lut_entry *degamma_lut;
    const struct nv_rs_kms_lut_entry *gamma_lut;
    s32 ctm_csc[3][4];
};
struct nv_rs_modeset_dma_buf { void *cpu_va; };
struct nv_rs_kms_memory {
    u64 handle_id;
    u8 is_vidmem;
    u64 bar1_phys;
    u64 bar1_cookie;
    bool bar1_zap_done;
    u32 refcount;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    void *bar1_va;
    bool bar1_is_static;
    bool bar1_revoked;
    u32 bar1_revoke_refs;
};
struct nv_rs_kms_head_state {
    bool hw_active;
    bool hw_switch_pending;
    struct nv_rs_modeset_dma_buf lut_buf;
    struct nv_rs_kms_memory *lut_mem;
    void *lut_bar1_va;
    bool lut_bar1_revoked;
    u8 *lut_shadow;
    bool lut_ready;
    bool color_programmed;
    bool hw_win_color_dirty;
    bool color_degamma_en, color_gamma_en, color_ctm_en;
    s32 color_ctm_csc[3][4];
    u32 lut_seq;
};
struct nv_rs_kms_device {
    struct list_head link;
    u32 gpu_id;
    u32 refcount;
    u64 bar1_revoke_epoch;
    u32 num_heads;
    bool has_physical_connectors, hw_channels_ready, is_placeholder;
    struct { u8 display_present; u32 core_channel_class, window_channel_class; } caps;
    u8 *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    int commit_lock;
};

static LIST_HEAD(nv_rs_kms_devices);
static int iounmap_calls = 0;
static void *last_iounmap_va = NULL;
static int iounmap_commit_lock_held = 0;
static int iounmap_kms_lock_held = -1;
static struct nv_rs_kms_device *active_test_dev = NULL;
static int bar1_touch_calls = 0;

static void iounmap(void *va) {
    iounmap_calls++;
    last_iounmap_va = va;
    if (active_test_dev)
        iounmap_commit_lock_held = active_test_dev->commit_lock;
    iounmap_kms_lock_held = nv_rs_kms_lock;
}
static void memcpy_toio(void *dst, const void *src, size_t n) {
    bar1_touch_calls++;
    memcpy(dst, src, n);
}
static u32 readl(const void *p) { (void)p; return 0U; }
static int nv_rs_drm_pack_ilut_direct10(const struct nv_rs_kms_lut_entry *e, u32 n, u8 *dst, u32 sz) {
    (void)e; (void)n; memset(dst, 0x11, sz); return 0;
}
static int nv_rs_drm_pack_olut_direct10(const struct nv_rs_kms_lut_entry *e, u32 n, u8 *dst, u32 sz) {
    (void)e; (void)n; memset(dst, 0x22, sz); return 0;
}
static bool nvdisp_pb_has_room(void *c, u32 put, u32 n, bool *w) { (void)c; (void)put; (void)n; if (w) *w = false; return true; }
static void nvdisp_pb_apply_wrap(void *c, struct nv_rs_modeset_dma_buf *pb, u32 *put, bool w) { (void)c; (void)pb; (void)put; (void)w; }
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 m, u32 d) { (void)pb; (void)m; (void)d; *put += 8U; }
static void nvdisp_pb_kickoff(void *c, u32 put) { (void)c; (void)put; }
static void kms_hw_push_olut_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_kms_head_state *hs) { (void)d; (void)hb; (void)hs; }
static void kms_hw_push_win_color(struct nv_rs_kms_device *d, u32 h, const struct nv_rs_kms_head_state *hs) { (void)d; (void)h; (void)hs; }
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static void kms_free_memory(struct nv_rs_kms_device *d, struct nv_rs_kms_memory *m) { (void)d; (void)m; }
static void kms_close_device(struct nv_rs_kms_device *d) { assert(d->refcount > 0U); d->refcount--; }
static u32 kms_get_head_features_locked(const struct nv_rs_kms_device *dev, u32 head);
"""
        cases = r"""
int main(void) {
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_color_state col;
    u8 bar0[0x20000];
    u8 core_pb_buf[4096], win_pb_buf[4096], lut_bar1_buf[NV_RS_KMS_LUT_BUF_SIZE];

    memset(&dev, 0, sizeof(dev));
    memset(&col, 0, sizeof(col));
    memset(bar0, 0, sizeof(bar0));
    INIT_LIST_HEAD(&dev.mem_list);
    dev.gpu_id = 0x200U;
    dev.refcount = 1U;
    dev.num_heads = 1U;
    dev.has_physical_connectors = true;
    dev.hw_channels_ready = true;
    dev.caps.display_present = 1;
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;
    dev.disp_bar0 = bar0;
    dev.core_pb.cpu_va = core_pb_buf;
    dev.win_pb[0].cpu_va = win_pb_buf;
    dev.win_ready[0] = true;
    dev.heads[0].lut_bar1_va = lut_bar1_buf;
    dev.heads[0].lut_ready = true;
    list_add_tail(&dev.link, &nv_rs_kms_devices);
    active_test_dev = &dev;

    /* 1. Dynamic-only revocation (suspend/resume) leaves static LUT BAR1 mapping intact. */
    kms_revoke_bar1(0x200U, false);
    assert(iounmap_calls == 0 && open_lock_acquires == 0);
    assert(dev.heads[0].lut_bar1_va == lut_bar1_buf && dev.heads[0].lut_ready);
    assert(dev.refcount == 1U && nv_rs_kms_lock == 0 && dev.commit_lock == 0);
    col.head = 0U;
    /* PRRT_kwDOV-kH5s7GZsV_: switch-pending physical head must return -EBUSY before staging color,
     * while virtual heads and confirmed active/inactive physical heads still succeed. */
    dev.heads[0].hw_switch_pending = true;
    assert(kms_set_lut(&dev, &col) == -EBUSY && bar1_touch_calls == 0);
    dev.has_physical_connectors = false;
    dev.is_placeholder = true;
    assert(kms_set_lut(&dev, &col) == 0 && bar1_touch_calls == 1);
    dev.is_placeholder = false;
    dev.has_physical_connectors = true;
    dev.heads[0].hw_switch_pending = false;
    assert(kms_set_lut(&dev, &col) == 0 && bar1_touch_calls == 2);

    /* 2. Permanent GPU removal (`include_static == true`) drains nv_rs_kms_open_lock BEFORE the
     * first nv_rs_kms_lock device scan, unmaps & clears lut_bar1_va under dev->commit_lock (with
     * nv_rs_kms_lock dropped), and subsequent kms_set_lut fails closed with -EOPNOTSUPP! */
    lock_event_n = 0;
    kms_revoke_bar1(0x200U, true);
    assert(open_lock_acquires == 1 && nv_rs_kms_open_lock == 0);
    assert(lock_event_n >= 2 && lock_event_log[0] == 1 && lock_event_log[1] == 2);
    assert(iounmap_calls == 1 && last_iounmap_va == lut_bar1_buf);
    assert(iounmap_commit_lock_held == 1 && iounmap_kms_lock_held == 0);
    assert(dev.heads[0].lut_bar1_va == NULL && !dev.heads[0].lut_ready && dev.heads[0].lut_bar1_revoked);
    assert(dev.refcount == 1U && nv_rs_kms_lock == 0 && dev.commit_lock == 0);
    assert(kms_set_lut(&dev, &col) == -EOPNOTSUPP && bar1_touch_calls == 2);

    /* 3. Second permanent revoke is a safe no-op (no double-iounmap). */
    kms_revoke_bar1(0x200U, true);
    assert(iounmap_calls == 1 && dev.refcount == 1U);

    free(dev.heads[0].lut_shadow);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_revoke_bar1_lut_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_hw_color_mgmt_and_vrr_pushbuffer_emission(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        nv0073_macros = "\n".join(
            line
            for line in source.splitlines()
            if line.startswith("#define NV0073_CMD_")
            or line.startswith("#define NV0073_CONN_TYPE_")
            or line.startswith("#define NV_KMS_H_DISP_COMMON ")
        )
        struct_start = source.index("struct nv0073_get_supported_params {")
        struct_end = source.index("struct nv0073_dfp_get_info_params {")
        nv0073_structs = source[struct_start:struct_end]
        funcs = "\n".join(
            [
                extract_function(source, "static bool nvdisp_pb_has_room("),
                extract_function(source, "static inline void nvdisp_pb_apply_wrap("),
                extract_function(source, "static bool nvdisp_pb_make_room("),
                extract_function(source, "static noinline bool kms_dp_auxch_xfer_1byte_ex("),
                extract_function(source, "static noinline bool kms_dp_auxch_xfer_1byte(struct nv_rs_kms_device *dev,\n\t\t\t\t\t     u32 dpy_id, u32 addr,\n\t\t\t\t\t     bool is_write, u8 *val)\n{"),
                extract_function(source, "static u32 kms_map_nv0073_connector_type("),
                extract_function(source, "static int kms_query_connectors("),
                extract_function(source, "static noinline bool kms_vrr_set_dp_ignore_msa_gsp_ex("),
                extract_function(source, "static noinline bool kms_vrr_set_dp_ignore_msa_gsp(struct nv_rs_kms_device *dev,\n\t\t\t\t\t\t   u32 dpy_id, bool enable)\n{"),
                extract_function(source, "static noinline bool kms_vrr_tell_rm_display_info_gsp_ex("),
                extract_function(source, "static noinline bool kms_vrr_tell_rm_display_info_gsp(struct nv_rs_kms_device *dev,\n\t\t\t\t\t\t      u32 dpy_id, bool addition)\n{"),
                extract_function(source, "static noinline void kms_vrr_clear_elv_block_gsp("),
                extract_function(source, "static noinline void kms_vrr_arm_lwsv_gsp("),
                extract_function(source, "static noinline bool kms_vrr_config_pstate_switch_gsp("),
                extract_function(source, "static noinline void kms_hw_push_vrr_core("),
                extract_function(source, "static bool kms_head_needs_quiesce("),
                extract_function(source, "static void ca_independent_core_update("),
                extract_function(source, "static bool ca_dp_route_matches("),
                extract_function(source, "static u32 ca_possible_heads("),
                extract_function(source, "static int ca_check_route("),
                extract_function(source, "static bool ca_use_rgb8("),
                extract_function(source, "static int ca_secondary_tile("),
                extract_struct(source, "struct ca_boot_state {"),
                extract_function(source, "static void ca_restore_boot("),
                extract_function(source, "static bool kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head)\n{"),
                extract_function(source, "static bool kms_head_lut_backed("),
                extract_function(source, "static void kms_head_lut_c9_addr("),
                extract_function(source, "static noinline void kms_hw_push_olut_core("),
                extract_function(source, "static noinline void kms_hw_push_win_color("),
                extract_function(source, "static int kms_validate_color_locked("),
                extract_function(source, "static int kms_stage_color_locked("),
                extract_function(source, "static noinline u8 kms_vrr_teardown_rm_and_dp_steps(\n\tstruct nv_rs_kms_device *dev, u32 dpy_id, u32 sor_proto,\n\tconst struct nv_rs_kms_mode_timings *mode, u8 want_steps)\n{"),
                extract_function(source, "static bool kms_vrr_slot_in_use("),
                extract_function(source, "static int kms_vrr_dpy_head_ownership("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_find_pending_cleanup("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_alloc_cleanup_slot("),
                extract_function(source, "static u32 kms_vrr_count_free_cleanup_slots("),
                extract_function(source, "static u32 kms_vrr_count_reserved_head_slots("),
                extract_function(source, "static bool kms_vrr_has_free_cleanup_slot("),
                extract_function(source, "static bool kms_vrr_has_cleanup_slots_for_commit("),
                extract_function(source, "static void kms_vrr_clear_slot_keep_park("),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup_steps_mode(\n\tstruct nv_rs_kms_device *dev, u32 dpy_id, u32 sor_proto,\n\tconst struct nv_rs_kms_mode_timings *mode, bool power_off,\n\tbool fresh_power_off, u32 head, u8 vrr_steps)\n{"),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup_steps(\n\tstruct nv_rs_kms_device *dev, u32 dpy_id, u32 sor_proto,\n\tconst struct nv_rs_kms_mode_timings *mode, bool power_off,\n\tu32 head, u8 vrr_steps)\n{"),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup(struct nv_rs_kms_device *dev,\n\t\t\t\t\t   u32 dpy_id, u32 sor_proto,\n\t\t\t\t\t   const struct nv_rs_kms_mode_timings *mode,\n\t\t\t\t\t   bool power_off, u32 head)\n{"),
                extract_function(source, "static bool kms_hw_quiesce_heads_for_enable("),
                extract_function(source, "static bool kms_vrr_record_pending_power_off_mode(struct nv_rs_kms_device *dev,\n\t\t\t\t\t\t  u32 dpy_id, u32 head,\n\t\t\t\t\t\t  bool fresh_power_off)\n{"),
                extract_function(source, "static bool kms_vrr_record_pending_power_off(struct nv_rs_kms_device *dev,\n\t\t\t\t\t     u32 dpy_id, u32 head)\n{"),
                extract_function(source, "static void kms_vrr_cancel_pending_power_off("),
                extract_function(source, "static void kms_retained_session_free_if_empty_locked("),
                extract_function(source, "static void kms_vrr_cancel_pending_power_off_locked("),
                extract_function(source, "static bool kms_vrr_drain_slot("),
                extract_function(source, "static bool kms_dp_drain_head_pending_mask("),
                extract_function(source, "static bool kms_vrr_has_retained_dpy_locked("),
                extract_function(source, "static int kms_vrr_drain_dpy_vrr_only("),
                extract_function(source, "static bool kms_vrr_drain_head_cleanups("),
                extract_function(source, "static void kms_vrr_retry_head_power_off_only("),
                extract_function(source, "static noinline int kms_vrr_setup_rm_and_dp("),
                extract_function(source, "static noinline int kms_hw_apply_vrr_transition("),
                extract_function(source, "static bool kms_hw_cursor_imm_move("),
                extract_function(source, "static int nvdisp_win_resolve_src_rect("),
                extract_function(source, "static int kms_hw_commit_head("),
                extract_function(source, "static int kms_commit_head("),
                extract_function(source, "static u32 kms_get_head_features_locked("),
                extract_function(source, "static noinline int kms_set_lut("),
                extract_function(source, "static long nv_rs_modeset_set_dpy_attribute("),
            ]
        )
        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;
typedef int64_t  s64;
#define __iomem
#define __user
#define noinline
#define GFP_KERNEL 0
#define wmb() ((void)0)
#define dma_wmb() ((void)0)
#define memcpy_toio(dst, src, n) memcpy((dst), (src), (n))
#define kvzalloc(sz, fl) calloc(1, (sz))
#define kvfree free
#define mutex_lock(m) do { (*(m))++; } while (0)
#define mutex_unlock(m) do { assert(*(m) > 0); (*(m))--; } while (0)
#define div_u64(a, b) ((a) / (b))
#define U32_MAX (~0U)
#define U64_MAX (~0ULL)
#define BIT(n) (1U << (n))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define NV_RS_KMS_EDID_MAX_BYTES 512U
#define WRITE_ONCE(x, val) ((x) = (val))
#define NVDISP_PB_PUT_LIMIT 4048U
#define NVDISP_PB_JUMP_0    0x20000000U
static u32 aux_msleep_total = 0, aux_usleep_count = 0;
static void msleep(u32 ms) { aux_msleep_total += ms; }
static void usleep_range(unsigned long lo, unsigned long hi) {
    (void)lo; (void)hi; aux_usleep_count++;
}
static void udelay(unsigned long us) { (void)us; }
static int nv_rs_kms_lock = 0;
#define pr_info_ratelimited(...) ((void)0)
#define pr_warn_ratelimited(...) ((void)0)

#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_CONNECTORS 16
#define NV_RS_KMS_MAX_RETAINED_VRR 32U
#define KMS_VRR_STEP_RM  (1U << 0)
#define KMS_VRR_STEP_AUX (1U << 1)
#define KMS_VRR_STEP_ALL (KMS_VRR_STEP_RM | KMS_VRR_STEP_AUX)
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member), \
         n = container_of(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, __typeof__(*n), member))
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void kfree(void *p) { free(p); }
#define NV_RS_KMS_LUT_MAX_ENTRIES 1024U
#define NV_RS_KMS_ELD_MAX_BYTES    96U
#define NV_RS_KMS_HEAD_FEAT_COLOR_MGMT (1U << 0)
#define NV_RS_KMS_HEAD_FEAT_VRR        (1U << 1)
#define NV_ERR_TIMEOUT         0x00000065U
#define NV_ERR_TIMEOUT_RETRY   0x00000066U
#define NV_RS_KMS_CONN_UNKNOWN 0
#define NV_RS_KMS_CONN_DP      1
#define NV_RS_KMS_CONN_HDMI    2
#define NV_RS_KMS_CONN_EDP     3
#define NV_RS_KMS_CONN_DVI     4
#define NV_RS_KMS_CONN_VGA     5
#define NV_RS_KMS_DP_MSA_FALSE   0U
#define NV_RS_KMS_DP_MSA_TRUE    1U
#define NV_RS_KMS_DP_MSA_UNKNOWN 2U

"""
            + nv0073_macros
            + "\n"
            + nv0073_structs
            + r"""

struct nv_rs_kms_connector_info {
    u32 dpy_id, physical_index, sor_index, possible_heads;
    u8 type, dp_msa_timing_par_ignored, reserved[2], connected, is_dp_mst, internal, display_type;
};

#define NV_UDISP_CHANNEL_STRIDE        0x1000U
#define NVDISP_CORE_UPDATE             0x0200U
#define NVDISP_CORE_SOR_SET_CTRL_BASE  0x0300U
#define NVDISP_CORE_WIN_SET_CTRL_BASE  0x1000U
#define NVDISP_CORE_WIN_FMT_BOUNDS_OFF 0x0004U
#define NVDISP_CORE_WIN_MAX_SCALE_OFF  0x000cU
#define NVDISP_CORE_WIN_USAGE_BOUNDS_OFF 0x0010U
#define NVDISP_CORE_HEAD_BASE          0x2000U
#define NVDISP_HEAD_SET_CONTROL_OR     0x0004U
#define NVDISP_HEAD_SET_CONTROL        0x0008U
#define NVDISP_HEAD_SET_PCLK_FREQ      0x000cU
#define NVDISP_HEAD_SET_OUTPUT_SCALER  0x0014U
#define NVDISP_HEAD_SET_PCLK_CFG       0x001cU
#define NVDISP_HEAD_SET_DISPLAY_ID0    0x0020U
#define NVDISP_HEAD_SET_PCLK_MAX       0x0028U
#define NVDISP_HEAD_SET_MAX_OUT_SCALE  0x002cU
#define NVDISP_HEAD_SET_USAGE_BOUNDS   0x0030U
#define NVDISP_HEAD_SET_STALL_LOCK     0x0034U
#define NVDISP_HEAD_SET_VP_POINT_IN    0x0048U
#define NVDISP_HEAD_SET_VP_SIZE_IN     0x004cU
#define NVDISP_HEAD_SET_VP_SIZE_OUT    0x0058U
#define NVDISP_HEAD_SET_VP_OUT_ADJUST  0x005cU
#define NVDISP_HEAD_SET_RASTER_SIZE    0x0064U
#define NVDISP_HEAD_SET_RASTER_SYNC    0x0068U
#define NVDISP_HEAD_SET_RASTER_BLK_END 0x006cU
#define NVDISP_HEAD_SET_RASTER_BLK_ST  0x0070U
#define NVDISP_HEAD_SET_CTRL_CURSOR    0x009cU
#define NVDISP_HEAD_SET_PCLK_FREQ_HI   0x00c0U
#define NVDISP_HEAD_SET_PCLK_MAX_HI    0x00c4U
#define NVDISP_HEAD_SET_SURF_HI_OLUT   0x0158U
#define NVDISP_HEAD_SET_SURF_LO_OLUT   0x015cU
#define NVDISP_HEAD_SET_CONTEXT_DMA_CRC 0x0180U
#define NVDISP_HEAD_SET_CRC_CONTROL    0x0184U
#define NVDISP_HEAD_SET_DISPLAY_RATE   0x01a8U
#define NVDISP_HEAD_SET_MIN_FRAME_IDLE 0x0218U
#define NVDISP_HEAD_SET_OLUT_CONTROL   0x0280U
#define NVDISP_HEAD_SET_OLUT_FP_NORM   0x0284U
#define NVDISP_HEAD_SET_CTX_DMA_OLUT   0x0288U
#define NVDISP_HEAD_SET_OFFSET_OLUT    0x028cU
#define NVDISP_HEAD_SET_HBLANK_DELAY   0x0364U
#define NVDISP_SCALE_FACTOR_1X_XY      0x04000400U
#define NVDISP_SOR_PROTO_DP_A          0x8U
#define NVDISP_SOR_PROTO_DP_B          0x9U
#define NVDISP_SOR_PROTO_HDMI_FRL      0xcU
#define NVDISP_WIN_UPDATE              0x0200U
#define NVDISP_WIN_SET_SIZE            0x0224U
#define NVDISP_WIN_SET_STORAGE         0x0228U
#define NVDISP_WIN_SET_PARAMS          0x022cU
#define NVDISP_WIN_SET_PLANAR_STRG0    0x0230U
#define NVDISP_WIN_SET_CTX_DMA_ISO0    0x0240U
#define NVDISP_WIN_SET_OFFSET_ISO0     0x0260U
#define NVDISP_WIN_SET_POINT_IN0       0x0290U
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0298U
#define NVDISP_WIN_SET_SIZE_OUT        0x02a4U
#define NVDISP_WIN_SET_CONTROL         0x0308U
#define NVDISP_WIN_PRESENT_CTRL_NON_TEARING 0x00000001U
#define NVDISP_WIN_PRESENT_CTRL_IMMEDIATE   (1U << 4)
#define NVDISP_WIN_SET_ILUT_CONTROL    0x0440U
#define NVDISP_WIN_SET_CTX_DMA_ILUT    0x0444U
#define NVDISP_WIN_SET_OFFSET_ILUT     0x0448U
#define NVDISP_WIN_SET_CSC11_CONTROL   0x059cU
#define NVDISP_WIN_SET_CSC11_COEFF_C00 0x05a0U
#define NVDISP_WIN_SET_SURF_HI_ISO0    0x0658U
#define NVDISP_WIN_SET_SURF_LO_ISO0    0x0670U
#define NVDISP_WIN_SET_SURF_HI_ILUT    0x0688U
#define NVDISP_WIN_SET_SURF_LO_ILUT    0x068cU
#define NV_RS_KMS_LUT_SURFACE_BYTES    (1029U * 8U)
#define NV_RS_KMS_ILUT_OFF             0x0000U
#define NV_RS_KMS_OLUT_OFF             0x2100U
#define NV_RS_KMS_LUT_BUF_SIZE         0x5000U
#define NVDISP_OLUT_CTRL_DIRECT10      ((1029U << 8) | (2U << 2) | 1U)
#define NVDISP_ILUT_CTRL_DIRECT10      ((1029U << 8) | (2U << 2))
#define NVDISP_OLUT_FP_NORM_DEFAULT    0xffffffffU

struct nv_rs_kms_mode_timings {
    u32 pixel_clock_khz, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct nv_rs_kms_memory {
    u64 handle_id; u8 block_linear, is_vidmem; u64 vram_offset; u32 rm_ctxdma_handle;
};
struct nv_rs_kms_color_state;
struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing, vrr_enabled, out_applied, out_scanout_applied, out_color_applied;
    u16 vrr_min_hz;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format;
    u64 fb_modifier;
    u32 fb_offset;
    u32 src_x, src_y, src_w, src_h;
    struct nv_rs_kms_memory *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
    u8 audio_eld[NV_RS_KMS_ELD_MAX_BYTES];
    u8 audio_eld_len, audio_max_freq;
    const struct nv_rs_kms_color_state *color;
};
struct nv_rs_kms_lut_entry { u16 red, green, blue, reserved; };
struct nv_rs_kms_color_state {
    u32 head;
    u8 degamma_enabled, gamma_enabled, ctm_enabled, pad;
    u32 degamma_len, gamma_len;
    const struct nv_rs_kms_lut_entry *degamma_lut;
    const struct nv_rs_kms_lut_entry *gamma_lut;
    s32 ctm_csc[3][4];
};
struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; void *os_handle; };
struct nv_rs_kms_gpu_caps {
    u8 display_present, max_sors;
    u32 core_channel_class, window_channel_class, cursor_channel_class;
};
struct nv_rs_dp_dsc_plan { u32 dsc_enabled; };
struct nv_rs_kms_head_state {
    u32 head;
    u8 active;
    u32 dpy_id, flip_seq, lut_seq;
    struct nv_rs_kms_mode_timings mode;
    bool hw_active;
    bool hw_detach_pending;
    bool hw_detach_power_off_pending;
    bool hw_switch_pending;
    bool hw_boot_route_restored;
    bool hw_disable_cleanup_pending;
    u32 hw_pending_cleanup_dpy_mask;
    bool hw_dsc_enabled;
    struct nv_rs_dp_dsc_plan hw_dsc_plan, pending_dsc_plan;
    u32 hw_dpy_id, hw_sor, hw_sor_proto;
    u64 hw_cursor_handle_id;
    u32 hw_cursor_w, hw_fb_format;
    bool hw_vrr_enabled;
    bool hw_vrr_dirty;
    u16 hw_vrr_min_hz;
    u8 vrr_enabled;
    struct nv_rs_kms_mode_timings hw_mode;
    u32 crc_notifier_ctxdma;
    bool crc_notifier_ready;
    struct nv_rs_modeset_dma_buf lut_buf;
    struct nv_rs_kms_memory *lut_mem;
    void *lut_bar1_va;
    u8 *lut_shadow;
    u32 lut_ctxdma;
    bool lut_ready;
    bool color_programmed;
    bool hw_win_color_dirty;
    bool last_commit_color_applied;
    bool color_degamma_en, color_gamma_en, color_ctm_en;
    s32 color_ctm_csc[3][4];
    bool hw_audio_active;
    u32 hw_audio_dpy_id, hw_audio_conn_type, hw_audio_cleanup_mask, hw_audio_cleanup_dpy_id, hw_audio_cleanup_conn_type;
    u8 hw_audio_eld[NV_RS_KMS_ELD_MAX_BYTES];
    u8 hw_audio_eld_len, hw_audio_max_freq;
};
struct nv_rs_modeset_parked_vrr {
    u32 gpu_id; u32 h_client; u32 head; u32 vrr_head; u32 dpy_id; u32 sor_proto;
    u8 vrr_pending; u8 power_off_pending; u8 has_vrr_head; u8 pad;
    struct nv_rs_kms_mode_timings mode;
    struct list_head link;
};
struct nv_rs_kms_vrr_cleanup {
    bool vrr_pending;
    bool power_off_pending;
    bool has_vrr_head;
    u8 vrr_steps;
    u32 vrr_head;
    u32 head;
    u32 dpy_id;
    u32 sor_proto;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_modeset_parked_vrr *park;
};
struct nv_rs_kms_retained_vrr_cleanup {
    bool active;
    u32 gpu_id;
    struct nv_rs_kms_vrr_cleanup entry;
};
struct nv_rs_modeset_parked_root;
struct nv_rs_kms_retained_session {
    struct list_head link;
    bool retiring;
    u32 gpu_id;
    u32 h_client;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    u32 quiesced_vrr_dpy_mask;
    u32 unquiesced_vrr_count;
    struct nv_rs_kms_vrr_cleanup unquiesced_vrr[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_modeset_parked_vrr *dsc_park;
    struct nv_rs_modeset_parked_root *root_park;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_mem_list;
};
static struct nv_rs_kms_retained_vrr_cleanup nv_rs_retained_vrr_cleanups[NV_RS_KMS_MAX_RETAINED_VRR];
static LIST_HEAD(nv_rs_retained_session_list);
struct nv_rs_kms_device {
    u32 gpu_id;
    u32 h_client;
    bool rm_disp_ready, hw_channels_ready, has_physical_connectors, connector_probe_ok, is_placeholder;
    bool dp_manual_enabled;
    u32 ca_boot_dpy, ca_boot_head, ca_boot_sor;
    struct nv_rs_kms_gpu_caps caps;
    u8 *disp_bar0;
    struct nv_rs_modeset_dma_buf core_pb;
    u32 core_put;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    bool cursor_ready[NV_RS_KMS_MAX_HEADS];
    u32 num_heads;
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_disconnected_mask, vrr_aux_retired_mask, vrr_power_off_retired_mask;
    u32 dsc_pending_power_off_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_vrr_cleanup vrr_pending_cleanups[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    int conn_probe_lock;
    int commit_lock;
};
static u32 mock_conn_supported_mask = 0x300U;
static u32 mock_conn_connected_mask = 0x300U;
static u32 aux_dpcd7_read_mask = 0U;
static u32 kms_virtual_connector_count(struct nv_rs_kms_device *d) { (void)d; return 0U; }
static inline bool nvdisp_core_is_c9_plus(const struct nv_rs_kms_device *dev) {
    return dev->caps.core_channel_class >= 0xc97dU;
}
static inline void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool p) {
    (void)d; (void)hs; (void)p;
}
static inline void kms_audio_enable_head(struct nv_rs_kms_device *d, u32 h, struct nv_rs_kms_head_state *hs, const struct nv_rs_kms_head_commit *c) {
    (void)d; (void)h; (void)hs; (void)c;
}
static u32 kms_get_head_features_locked(const struct nv_rs_kms_device *dev, u32 head);

/* Pushbuffer & RM control event recorders. */
struct pb_rec { u32 off; u32 val; };
static struct pb_rec core_log[256];
static u32 core_log_n = 0;
static struct pb_rec win_log[256];
static u32 win_log_n = 0;
static bool pb_room_fail = false;
static bool pb_core_room_fail = false;
static bool pb_win_room_fail = false;
static u32 mock_core_get = 0U, mock_win_get = 0U;
static u32 core_get_reads = 0U;
static bool pb_wait_idle_ok = true;
static int pb_wait_idle_fail_on_call = 0;
static int pb_wait_idle_calls = 0;
static const void *last_win_kick_ctrl = NULL;
static u32 last_win_kick_put = 0U;
static const struct nv_rs_kms_device *g_dev_for_lock_check = NULL;
static bool pb_wait_idle_fail_matching_win = false;
static bool pb_wait_idle_matched_win_unlocked = false;
static u32 rm_vrr_info_add = 0, rm_vrr_info_rem = 0, rm_clear_elv = 0;
static u32 rm_last_clear_elv_dpy = 0, rm_last_vrr_rem_dpy = 0, rm_last_pstate_off_dpy = 0;
static u32 rm_lwsv_arm = 0, rm_lwsv_disarm = 0, rm_pstate_on = 0, rm_pstate_off = 0;
static u32 rm_last_pstate_max_ext = 0;
static int rm_pstate_fail_mode = 0; /* 1: fail first pstate-on only (restore succeeds); 2: fail all pstate-on */
static int rm_pstate_fail_count = 0;
static u8 dpcd_107_dpy1 = 0x10U, dpcd_107_dpy2 = 0x10U;
static u32 aux_write_calls = 0, aux_dpy1_calls = 0;
static int aux_inject_mode = 0; /* 1: NACK, 2: short read, 3: DEFER->ACK, 4: BUSY_RETRY->ACK, 5: write NACK, 6: write NACK on dpy1 only, 7: allow first write then NACK subsequent writes, 8: NV_ERR_TIMEOUT(0x65)->ACK, 9: write NV_ERR_TIMEOUT(0x65) */
static int rm_vrr_info_add_rc = 0;
static int aux_inject_count = 0;
static u32 cur_update_val = 0xffffffffU;
static u32 dp_train_calls = 0;
static bool dp_train_fail = false;
static u32 core_kickoff_calls = 0, core_last_kickoff_put = 0, win_kickoff_calls = 0;
struct vrr_order_ev { u32 kind; u32 arg; }; /* kind 1=CLEAR_ELV, 2=CORE_KICKOFF */
static struct vrr_order_ev vrr_order_log[32];
static u32 vrr_order_log_n = 0;
static u32 monitor_power_off_calls = 0, monitor_power_off_last_dpy = 0;
static u32 monitor_power_off_attempts = 0, monitor_power_off_attempt_last_dpy = 0;
static int mock_monitor_power_off_rc = 0;
static u32 monitor_power_on_calls = 0, monitor_power_on_last_dpy = 0;
static int mock_monitor_power_on_rc = 0;
static bool monitor_power_on_saw_pending_intent = false;
static u32 bar1_lut_read_flushes = 0;
static const u8 *g_lut_bar1_base = NULL;
static int lut_ev[16]; /* 1 = BAR1 flush readl, 2 = Core kickoff, 3 = Win kickoff */
static int lut_ev_n = 0;

static u8 *dpcd_slot_for(u32 dpy_id) {
    return (dpy_id == 0x200U) ? &dpcd_107_dpy2 : &dpcd_107_dpy1;
}

static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *p, u32 sz) {
    u8 *b = (u8 *)p;
    u32 dpy_id = 0;
    (void)hc; (void)ho;
    if (cmd == NV0073_CMD_SYSTEM_GET_SUPPORTED) {
        assert(sz == sizeof(struct nv0073_get_supported_params));
        ((struct nv0073_get_supported_params *)p)->display_mask = mock_conn_supported_mask;
        return 0;
    }
    if (cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE) {
        assert(sz == sizeof(struct nv0073_get_connect_state_params));
        ((struct nv0073_get_connect_state_params *)p)->display_mask = mock_conn_connected_mask;
        return 0;
    }
    if (cmd == NV0073_CMD_SPECIFIC_GET_TYPE) {
        assert(sz == sizeof(struct nv0073_specific_get_type_params));
        ((struct nv0073_specific_get_type_params *)p)->display_type = 2U;
        return 0;
    }
    if (cmd == NV0073_CMD_SPECIFIC_GET_CONNECTOR) {
        struct nv0073_specific_get_connector_data_params *cd = p;
        assert(sz == sizeof(*cd));
        cd->count = 1;
        cd->data[0].index = (cd->display_id == 0x200U) ? 1U : 0U;
        cd->data[0].type = NV0073_CONN_TYPE_DP_EXT;
        return 0;
    }
    memcpy(&dpy_id, b + 0x04, 4);
    if (cmd == NV0073_CMD_SYSTEM_VRR_DISPLAY_INFO) {
        assert(sz == 12);
        if (b[8]) {
            rm_vrr_info_add++;
            if (rm_vrr_info_add_rc != 0)
                return (u32)rm_vrr_info_add_rc;
        } else {
            rm_vrr_info_rem++;
            rm_last_vrr_rem_dpy = dpy_id;
        }
    } else if (cmd == NV0073_CMD_SYSTEM_CLEAR_ELV_BLOCK) {
        assert(sz == 8);
        rm_clear_elv++;
        rm_last_clear_elv_dpy = dpy_id;
        if (vrr_order_log_n < 32) {
            vrr_order_log[vrr_order_log_n].kind = 1U;
            vrr_order_log[vrr_order_log_n].arg = dpy_id;
            vrr_order_log_n++;
        }
    } else if (cmd == NV0073_CMD_SYSTEM_ARM_LWSV) {
        assert(sz == 20);
        if (b[8]) rm_lwsv_arm++; else rm_lwsv_disarm++;
    } else if (cmd == NV0073_CMD_SYSTEM_CONFIG_VRR_PSTATE) {
        assert(sz == 24);
        if (b[10] && b[8]) {
            if (rm_pstate_fail_mode == 1 && rm_pstate_fail_count == 0) {
                rm_pstate_fail_count++;
                return 0x56U;
            }
            if (rm_pstate_fail_mode == 2 || rm_pstate_fail_mode == 3)
                return 0x56U;
            memcpy(&rm_last_pstate_max_ext, b + 0x0c, 4);
            rm_pstate_on++;
        } else {
            if (rm_pstate_fail_mode == 3)
                return 0x56U;
            rm_pstate_off++;
            rm_last_pstate_off_dpy = dpy_id;
        }
    } else if (cmd == NV0073_CMD_DP_AUXCH_CTRL) {
        u32 aux_cmd, aux_addr, ret_sz = 1U, reply = 0U, retry_ms = 0U;
        assert(sz == 48);
        memcpy(&aux_cmd, b + 0x0c, 4);
        memcpy(&aux_addr, b + 0x10, 4);
        if (aux_addr == 0x00007U && aux_cmd == 0x09U) {
            aux_dpcd7_read_mask |= dpy_id;
            if ((mock_conn_connected_mask & dpy_id) == 0U) {
                reply = 1U; ret_sz = 0U; /* Disconnected sink must not ACK DPCD 0x07 */
                memcpy(b + 0x24, &ret_sz, 4);
                memcpy(b + 0x28, &reply, 4);
                memcpy(b + 0x2c, &retry_ms, 4);
                return 0;
            }
            b[0x14] = 0x41U;
            memcpy(b + 0x24, &ret_sz, 4);
            memcpy(b + 0x28, &reply, 4);
            memcpy(b + 0x2c, &retry_ms, 4);
            return 0;
        }
        if (dpy_id == 0x100U)
            aux_dpy1_calls++;
        assert(aux_addr == 0x107U);
        /* PRRT_kwDOV-kH5s7FAtmU: require exact native DP AUX opcodes (0x09 read, 0x08 write). */
        assert(aux_cmd == 0x09U || aux_cmd == 0x08U);
        if (aux_cmd == 0x09U) {
            if (aux_inject_mode == 1) {
                reply = 1U; ret_sz = 0U; /* NACK with st=0 */
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0;
            }
            if (aux_inject_mode == 2) {
                reply = 0U; ret_sz = 0U; /* short read (0 bytes) with st=0 */
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0;
            }
            if (aux_inject_mode == 3 && aux_inject_count == 0) {
                aux_inject_count++;
                reply = 2U; ret_sz = 0U; /* DEFER on attempt 0 */
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0;
            }
            if (aux_inject_mode == 4 && aux_inject_count == 0) {
                aux_inject_count++;
                retry_ms = 7U; reply = 2U; ret_sz = 0U;
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                memcpy(b + 0x2c, &retry_ms, 4);
                return 0x03U; /* NV_ERR_BUSY_RETRY */
            }
            if (aux_inject_mode == 8 && aux_inject_count == 0) {
                aux_inject_count++;
                reply = 0U; ret_sz = 0U;
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0x65U; /* NV_ERR_TIMEOUT */
            }
            b[0x14] = *dpcd_slot_for(dpy_id);
        } else {
            if (aux_inject_mode == 5 || (aux_inject_mode == 6 && dpy_id == 0x100U)) {
                reply = 1U; ret_sz = 0U; /* Write NACK */
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0;
            }
            if (aux_inject_mode == 9) {
                /* Simulate a write that actually reached the sink before GSP timed out. */
                aux_write_calls++;
                *dpcd_slot_for(dpy_id) = b[0x14];
                reply = 0U; ret_sz = 0U;
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0x65U;
            }
            if (aux_inject_mode == 7) {
                if (aux_inject_count > 0) {
                    reply = 1U; ret_sz = 0U; /* Fail rollback write */
                    memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                    return 0;
                }
                aux_inject_count++;
            }
            aux_write_calls++;
            *dpcd_slot_for(dpy_id) = b[0x14];
        }
        memcpy(b + 0x24, &ret_sz, 4);
        memcpy(b + 0x28, &reply, 4);
        memcpy(b + 0x2c, &retry_ms, 4);
    }
    return 0;
}
static bool nvdisp_pb_wait_idle(void *c, u32 put) {
    pb_wait_idle_calls++;
    if (pb_wait_idle_fail_matching_win &&
        c == last_win_kick_ctrl && put == last_win_kick_put) {
        assert(g_dev_for_lock_check != NULL && g_dev_for_lock_check->commit_lock == 0);
        pb_wait_idle_matched_win_unlocked = true;
        return false;
    }
    if (pb_wait_idle_fail_on_call > 0 && pb_wait_idle_calls == pb_wait_idle_fail_on_call)
        return false;
    return pb_wait_idle_ok;
}
static const u8 *g_bar0_base = NULL;
static void nvdisp_pb_kickoff(void *c, u32 put) {
    if ((const u8 *)c == g_bar0_base) {
        core_kickoff_calls++;
        core_last_kickoff_put = put;
        if (vrr_order_log_n < 32) {
            vrr_order_log[vrr_order_log_n].kind = 2U;
            vrr_order_log[vrr_order_log_n].arg = put;
            vrr_order_log_n++;
        }
        if (lut_ev_n < 16) lut_ev[lut_ev_n++] = 2;
    } else {
        win_kickoff_calls++;
        last_win_kick_ctrl = c;
        last_win_kick_put = put;
        if (win_log_n < 256) {
            win_log[win_log_n].off = 0xffff0001U; /* sentinel: Window kickoff */
            win_log[win_log_n].val = put;
            win_log_n++;
        }
        if (lut_ev_n < 16) lut_ev[lut_ev_n++] = 3;
    }
}
static struct nv_rs_modeset_dma_buf *g_core_pb_ptr = NULL;
static void nvdisp_pb_push1(struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 off, u32 val) {
    *put += 8U;
    if (pb == g_core_pb_ptr) {
        if (core_log_n < 256) core_log[core_log_n++] = (struct pb_rec){ off, val };
    } else {
        if (win_log_n < 256) win_log[win_log_n++] = (struct pb_rec){ off, val };
    }
}
static u32 readl(const void *p) {
    if (g_lut_bar1_base && (const u8 *)p == g_lut_bar1_base) {
        bar1_lut_read_flushes++;
        if (lut_ev_n < 16) lut_ev[lut_ev_n++] = 1;
        return 0U;
    }
    uintptr_t off = (uintptr_t)((const u8 *)p - g_bar0_base);
    if (off >= 0x58000U) return 4U; /* CursorImm free FIFO slots */
    if (pb_room_fail) return 0xffffffffU;
    if (off >= 0x10000U) {
        if (pb_win_room_fail) return 0xffffffffU;
        return mock_win_get;
    }
    if (off >= 0x300U && off < 0x10000U) {
        u32 v = 0U;
        memcpy(&v, p, sizeof(v));
        return v;
    }
    core_get_reads++;
    if (pb_core_room_fail) return 0xffffffffU;
    return mock_core_get;
}
static void writel(u32 v, void *p) {
    uintptr_t off = (uintptr_t)((const u8 *)p - g_bar0_base);
    if ((off & 0xfffU) == 0x200U) cur_update_val = v;
}
static u32 nvdisp_cursor_ctrl_disabled(struct nv_rs_kms_device *d) { (void)d; return 0; }
static bool nvdisp_fourcc_is_10bpc(u32 f) { (void)f; return false; }
static u32 nvdisp_fourcc_to_hw_fmt(u32 c, u32 f) { (void)c; (void)f; return 0xcf00U; }
static u32 kms_assign_sor_gsp(struct nv_rs_kms_device *d, u32 id, u32 fb) { (void)d; (void)id; return fb; }
static u32 kms_query_or_protocol_gsp(struct nv_rs_kms_device *d, u32 id, u32 t, u64 hz) {
    (void)d; (void)id; (void)t; (void)hz; return NVDISP_SOR_PROTO_DP_A;
}
static void kms_enable_hdmi_gsp(struct nv_rs_kms_device *d, u32 id, bool en) { (void)d; (void)id; (void)en; }
static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *d, u32 id, u64 hz) { (void)d; (void)id; (void)hz; return true; }
#define pr_warn(...) ((void)0)
#ifndef pr_warn_ratelimited
#define pr_warn_ratelimited pr_warn
#endif
static bool ca_multi, ca_rgb8;
static bool dp_train_enable_dsc = false;
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 id, u32 s, u32 h,
                                  u32 proto, const struct nv_rs_kms_mode_timings *m,
                                  u64 hz, bool b, bool prev_dsc,
                                  struct nv_rs_dp_dsc_plan *plan) {
    (void)d; (void)id; (void)s; (void)h; (void)proto; (void)m; (void)hz; (void)b; (void)prev_dsc;
    if (plan) {
        memset(plan, 0, sizeof(*plan));
        if (dp_train_enable_dsc)
            plan->dsc_enabled = 1U;
    }
    dp_train_calls++;
    return !dp_train_fail;
}
static int kms_validate_mode_locked(struct nv_rs_kms_device *d, u32 id, u32 ct, u32 sor,
                                    const struct nv_rs_kms_mode_timings *m, u32 fmt) {
    (void)d; (void)id; (void)ct; (void)sor; (void)m; (void)fmt; return 0;
}
static bool kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *dev, u32 head, u32 new_dpy_id, bool *out_submitted);
static bool nvdisp_pb_make_room(void __iomem *ctrl, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 bytes);
static u32 mock_core_parked_dpy = 0U;
static bool nv_rs_modeset_vrr_has_parked_dpy(u32 gpu_id, u32 dpy_id) {
    (void)gpu_id;
    return mock_core_parked_dpy != 0U && dpy_id == mock_core_parked_dpy;
}
static void nv_rs_modeset_vrr_cancel_power_off(u32 gpu_id, u32 dpy_id) {
    (void)gpu_id; (void)dpy_id;
}
static void kms_vrr_reclaim_parked_locked(struct nv_rs_kms_device *d, u32 g) { (void)d; (void)g; }
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *dev, u32 head);
static bool mock_dsc_teardown_ok = true;
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) {
    return d->dsc_teardown_sink_mask | d->dsc_teardown_fec_mask | d->dsc_teardown_fec_ready_mask;
}
static bool kms_dp_is_disconnected(const struct nv_rs_kms_device *d, u32 dpy_id) {
    return (d->dsc_disconnected_mask & dpy_id) != 0U;
}
static bool kms_vrr_is_aux_retired(const struct nv_rs_kms_device *d, u32 dpy_id) {
    return ((d->dsc_disconnected_mask | d->vrr_aux_retired_mask) & dpy_id) != 0U;
}
static void kms_vrr_clear_aux_retired(struct nv_rs_kms_device *d, u32 dpy_id) {
    d->vrr_aux_retired_mask &= ~dpy_id;
    d->dsc_teardown_gen++;
}
static bool kms_vrr_is_power_off_retired(const struct nv_rs_kms_device *d, u32 dpy_id) {
    return ((d->dsc_disconnected_mask | d->vrr_power_off_retired_mask) & dpy_id) != 0U;
}
static void kms_vrr_clear_power_off_retired(struct nv_rs_kms_device *d, u32 dpy_id) {
    d->vrr_power_off_retired_mask &= ~dpy_id;
    d->dsc_teardown_gen++;
}
static void kms_dp_clear_disconnected(struct nv_rs_kms_device *d, u32 dpy_id) {
    d->dsc_disconnected_mask &= ~dpy_id;
    d->vrr_power_off_retired_mask &= ~dpy_id;
    d->dsc_teardown_gen++;
}
static bool kms_dp_has_pending_power_off(const struct nv_rs_kms_device *d, u32 dpy_id) {
    return (d->dsc_pending_power_off_mask & dpy_id) != 0U;
}
static void kms_dp_set_pending_power_off(struct nv_rs_kms_device *d, u32 dpy_id, bool bump_gen) {
    if ((d->dsc_disconnected_mask & dpy_id) == 0U) {
        d->dsc_pending_power_off_mask |= dpy_id;
        if (bump_gen)
            d->dsc_teardown_gen++;
    }
}
static void kms_dp_clear_pending_power_off(struct nv_rs_kms_device *d, u32 dpy_id) {
    d->dsc_pending_power_off_mask &= ~dpy_id;
}
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {
    d->dsc_teardown_sink_mask |= a;
    d->dsc_teardown_fec_mask |= b;
    d->dsc_teardown_fec_ready_mask |= c;
}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 id) {
    if (!mock_dsc_teardown_ok)
        return false;
    d->dsc_teardown_sink_mask &= ~id;
    d->dsc_teardown_fec_mask &= ~id;
    d->dsc_teardown_fec_ready_mask &= ~id;
    return true;
}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 id, bool on);
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 skip);
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 id) {
    (void)d; (void)hs; (void)id;
}
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) { (void)d; }
static void kms_vrr_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) { (void)d; }
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_dp_dsc_plan *p) {
    (void)d; (void)hb; (void)p;
}
static bool kms_has_pending_power_off_for(const struct nv_rs_kms_device *d, u32 id) {
    if ((d->dsc_pending_power_off_mask & id) != 0U)
        return true;
    for (u32 i = 0; i < NV_RS_KMS_MAX_CONNECTORS; i++) {
        if (d->vrr_pending_cleanups[i].dpy_id == id &&
            d->vrr_pending_cleanups[i].power_off_pending)
            return true;
    }
    for (u32 h = 0; h < NV_RS_KMS_MAX_HEADS; h++) {
        if ((d->heads[h].hw_detach_pending || d->heads[h].hw_switch_pending) &&
            d->heads[h].hw_detach_power_off_pending &&
            d->heads[h].hw_dpy_id == id)
            return true;
    }
    return false;
}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 id, bool on) {
    if (!on) {
        monitor_power_off_attempts++;
        monitor_power_off_attempt_last_dpy = id;
        if (mock_monitor_power_off_rc != 0)
            return mock_monitor_power_off_rc;
        monitor_power_off_calls++;
        monitor_power_off_last_dpy = id;
    } else {
        monitor_power_on_saw_pending_intent = kms_has_pending_power_off_for(d, id);
        if (mock_monitor_power_on_rc != 0)
            return mock_monitor_power_on_rc;
        monitor_power_on_calls++;
        monitor_power_on_last_dpy = id;
    }
    return 0;
}
static void kms_hw_push_cursor_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_kms_head_commit *c) {
    (void)d; (void)hb; (void)c;
}
static int nv_rs_drm_pack_olut_direct10(const void *e, u32 n, u8 *out, u32 len) {
    if (!out || len < NV_RS_KMS_LUT_SURFACE_BYTES || (n > 0 && !e)) return -EINVAL;
    memset(out, 0, 32);
    if (n > 0) memcpy(out + 32, e, sizeof(struct nv_rs_kms_lut_entry));
    else { out[32] = 0xeeU; out[33] = 0x11U; } /* Identity OLUT marker */
    return 0;
}
static int nv_rs_drm_pack_ilut_direct10(const void *e, u32 n, u8 *out, u32 len) {
    if (!out || len < NV_RS_KMS_LUT_SURFACE_BYTES || (n > 0 && !e)) return -EINVAL;
    memset(out, 0, 32);
    out[32] = (n > 0) ? 0x3cU : 0x22U; /* Custom vs Identity ILUT marker */
    return 0;
}
static u8 nv_rs_drm_csc_is_identity(const s32 *m) {
    for (int i = 0; i < 12; i++) {
        s32 exp = (i == 0 || i == 5 || i == 10) ? 0x10000 : 0;
        if (m[i] != exp) return 0;
    }
    return 1;
}
static u32 nv_rs_drm_vrr_stall_lock_word(u8 en) { return en ? 0x00001005U : 0x00001000U; }
static u32 nv_rs_drm_vrr_display_rate_word(u8 en, u16 min_hz) {
    if (!en) return 0U;
    u32 us = min_hz ? (1000000U / min_hz) : 0U;
    return 1U | (us ? ((1U << 2) | (us << 4)) : 0U);
}
static u32 nv_rs_drm_vrr_max_vblank_ext_lines(u32 pclk, u32 ht, u32 vt, u16 min_hz) {
    (void)ht; (void)vt; return min_hz ? (pclk / 100U + min_hz) : 0U;
}

static int log_find(const struct pb_rec *log, u32 n, u32 off, u32 val) {
    for (u32 i = 0; i < n; i++)
        if (log[i].off == off && log[i].val == val) return (int)i;
    return -1;
}
static int log_find_off(const struct pb_rec *log, u32 n, u32 off) {
    for (u32 i = 0; i < n; i++)
        if (log[i].off == off) return (int)i;
    return -1;
}
static bool log_has(const struct pb_rec *log, u32 n, u32 off, u32 val) {
    return log_find(log, n, off, val) >= 0;
}
/* Minimal mocks for exercising production nv_rs_modeset_set_dpy_attribute() DPMS-on path (PRRT_kwDOV-kH5s7E1M9Q). */
struct nv_rs_kms_ioctl_params { u64 address; u32 size; u32 cmd; };
struct nv_rs_nvkms_attr_valid_values { u32 flags; s64 min_or_mask; s64 max_val; };
struct nv_rs_kms_device_slot { u32 rm_device_id; struct nv_rs_kms_device *kms_dev; };
struct nv_rs_modeset_file { int lock; struct nv_rs_kms_device_slot slot; };
static int nv_rs_modeset_owner_lock = 0;
static unsigned long copy_from_user(void *to, const void *from, unsigned long n) { memcpy(to, from, n); return 0; }
static unsigned long copy_to_user(void *to, const void *from, unsigned long n) { memcpy(to, from, n); return 0; }
static int nv_rs_nvkms_validate_set_dpy_attribute(u64 a, u32 s, u32 d, u32 di, u32 dpy) { (void)a;(void)s;(void)d;(void)di;(void)dpy; return 0; }
static bool nv_rs_modeset_find_conn_type(struct nv_rs_modeset_file *f, u32 dh, u32 disp, u32 dpy, u32 *rm_id, u32 *ct) {
    (void)f;(void)dh;(void)disp;(void)dpy; if (rm_id) *rm_id = 0; if (ct) *ct = 0; return true;
}
static int nv_rs_nvkms_dpy_attr_valid(u32 attr, struct nv_rs_nvkms_attr_valid_values *vv) {
    (void)attr; vv->flags = 2U; vv->min_or_mask = 0; vv->max_val = 2; return 0;
}
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 dh) { (void)dh; return &f->slot; }
static bool nv_rs_modeset_is_owner_locked(struct nv_rs_modeset_file *f, struct nv_rs_kms_device_slot *s) { (void)f;(void)s; return true; }
static bool nv_rs_nvkms_perm_has(u64 f, u32 r, u32 p) { (void)f;(void)r;(void)p; return false; }
static int nv_rs_nvkms_dpy_attr_set(u32 r, u32 dpy, u32 attr, s64 val) { (void)r;(void)dpy;(void)attr;(void)val; return 0; }
static void kms_dp_cancel_pending_power_off_locked(struct nv_rs_kms_device *d, u32 dpy) {
    d->dsc_pending_power_off_mask &= ~dpy;
}
static long nv_rs_modeset_set_dpy_attribute(struct nv_rs_modeset_file *f,
                                            const struct nv_rs_kms_ioctl_params *p);
static void test_dpms_on_prod(struct nv_rs_kms_device *d, u32 dpy_id) {
    struct nv_rs_modeset_file mf;
    struct { u32 dh, disp, dpy, attr; s64 val; u32 status; u32 pad; } req;
    struct nv_rs_kms_ioctl_params ip;
    u32 on_before = monitor_power_on_calls;

    assert(kms_has_pending_power_off_for(d, dpy_id));
    memset(&mf, 0, sizeof(mf));
    mf.slot.kms_dev = d;
    memset(&req, 0, sizeof(req));
    req.dh = 1U; req.disp = 1U; req.dpy = dpy_id; req.attr = 29U; req.val = 0; req.status = 0xdeadU;
    ip.address = (u64)(uintptr_t)&req;
    ip.size = 32U;
    ip.cmd = 0U;

    /* PRRT_kwDOV-kH5s7E14Rb: failed DPMS-on MUST return -EIO and preserve pending power-off intent. */
    mock_monitor_power_on_rc = -EIO;
    monitor_power_on_saw_pending_intent = false;
    assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == -EIO && req.status == 0xdeadU);
    assert(monitor_power_on_saw_pending_intent && monitor_power_on_calls == on_before);
    assert(kms_has_pending_power_off_for(d, dpy_id));

    /* Successful DPMS-on MUST power on while intent is still pending, then clear the intent. */
    mock_monitor_power_on_rc = 0;
    monitor_power_on_saw_pending_intent = false;
    assert(nv_rs_modeset_set_dpy_attribute(&mf, &ip) == 0 && req.status == 0U);
    assert(monitor_power_on_saw_pending_intent);
    assert(monitor_power_on_calls == on_before + 1U && monitor_power_on_last_dpy == dpy_id);
    assert(!kms_has_pending_power_off_for(d, dpy_id));
}
"""
        )
        cases = r"""
int main(void) {
    static u8 bar0_mem[0x60000];
    static u32 core_pb_mem[0x1000 / sizeof(u32)];
    static u8 win_pb_mem[0x1000];
    static u8 win_pb_mem1[0x1000];
    static u8 lut_mem[NV_RS_KMS_LUT_BUF_SIZE];
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_memory fb_mem = { .handle_id = 1, .is_vidmem = 1, .vram_offset = 0x100000, .rm_ctxdma_handle = 0x90001U };
    struct nv_rs_kms_memory cur_mem = { .handle_id = 2, .is_vidmem = 1 };
    struct nv_rs_kms_memory lut_vid_mem = { .handle_id = 3, .is_vidmem = 1, .vram_offset = 0x400000ULL, .rm_ctxdma_handle = 0x80068U };
    struct nv_rs_kms_head_commit c;
    struct nv_rs_kms_color_state col;
    struct nv_rs_kms_lut_entry lut1[1] = { { 0x1234, 0x5678, 0x9abc, 0 } };

    memset(&dev, 0, sizeof(dev));
    g_core_pb_ptr = &dev.core_pb;
    g_bar0_base = bar0_mem;
    g_lut_bar1_base = lut_mem;
    dev.h_client = 0xc1d00001U;
    dev.rm_disp_ready = true;
    dev.hw_channels_ready = true;
    dev.has_physical_connectors = true;
    dev.connector_probe_ok = true;
    dev.caps.display_present = 1;
    dev.caps.max_sors = 4;
    dev.caps.core_channel_class = 0xc77dU;   /* Ada RTX 4090 */
    dev.caps.window_channel_class = 0xc67eU;
    dev.caps.cursor_channel_class = 0xc67aU;
    dev.disp_bar0 = bar0_mem;
    dev.core_pb.cpu_va = core_pb_mem;
    dev.win_pb[0].cpu_va = win_pb_mem;
    dev.win_pb[1].cpu_va = win_pb_mem1;
    dev.win_ready[0] = true;
    dev.win_ready[1] = true;
    dev.cursor_ready[0] = true;
    dev.num_heads = 2;
    dev.heads[0].head = 0;
    dev.heads[1].head = 1;
    /* Discrete Ada head uses VIDMEM BAR1 LUT (lut_buf.cpu_va == NULL)! */
    dev.heads[0].lut_mem = &lut_vid_mem;
    dev.heads[0].lut_bar1_va = lut_mem;
    dev.heads[0].lut_ctxdma = 0x80068U;
    dev.heads[0].lut_ready = true;

    /* 1. Ada C77D reports both COLOR_MGMT and VRR; pre-C57D (Volta C37D) drops COLOR_MGMT. */
    assert(kms_get_head_features_locked(&dev, 0) == (NV_RS_KMS_HEAD_FEAT_COLOR_MGMT | NV_RS_KMS_HEAD_FEAT_VRR));
    dev.caps.core_channel_class = 0xc37dU;
    assert(kms_get_head_features_locked(&dev, 0) == NV_RS_KMS_HEAD_FEAT_VRR);
    memset(&col, 0, sizeof(col));
    assert(kms_set_lut(&dev, &col) == -EOPNOTSUPP);
    dev.caps.core_channel_class = 0xc77dU;

    /* 2. Initial modeset with VRR disabled (vrr_enabled=0). */
    memset(&c, 0, sizeof(c));
    c.head = 0; c.dpy_id = 0x100U; c.connector_type = NV_RS_KMS_CONN_DP; c.enable = 1;
    c.mode.pixel_clock_khz = 580000; c.mode.hdisplay = 2560; c.mode.hsync_start = 2608;
    c.mode.hsync_end = 2640; c.mode.htotal = 2720; c.mode.vdisplay = 1440;
    c.mode.vsync_start = 1443; c.mode.vsync_end = 1448; c.mode.vtotal = 1481;
    c.primary_mem = &fb_mem; c.fb_width = 2560; c.fb_height = 1440; c.fb_pitch = 2560 * 4;
    c.cursor_mem = &cur_mem; c.cursor_w = 64; c.cursor_h = 64;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(dp_train_calls == 1 && !dev.heads[0].hw_vrr_enabled);
    assert(log_has(core_log, core_log_n, 0x2034U, 0x1000U)); /* STALL_LOCK disabled */
    assert(log_has(core_log, core_log_n, 0x21a8U, 0x0000U)); /* DISPLAY_RATE continuous */
    assert(log_has(win_log, win_log_n, NVDISP_WIN_UPDATE, 1U)); /* #1181 always sets UPDATE pending bit */
    assert(cur_update_val == 0U);
    assert((dpcd_107_dpy1 & 0x80U) == 0U);

    /* 3. VRR-only enable (0 -> 1) WITHOUT mode change: no DP retrain, programs HW VRR + DPCD 0x107 bit 7! */
    core_log_n = win_log_n = 0;
    c.vrr_enabled = 1;
    c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(dp_train_calls == 1); /* NO full modeset / link retrain! */
    assert(dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_min_hz == 48);
    assert(rm_vrr_info_add == 1 && rm_pstate_on == 1 && rm_lwsv_arm == 1 && rm_lwsv_disarm == 1);
    assert(dpcd_107_dpy1 == 0x90U); /* Preserved SPREAD_AMP (0x10) | MSA_TIMING_PAR_IGNORE_EN (0x80)! */
    assert(log_has(core_log, core_log_n, 0x2034U, 0x1005U)); /* STALL_LOCK ONE_SHOT */
    assert(log_has(core_log, core_log_n, 0x21a8U, nv_rs_drm_vrr_display_rate_word(1, 48)));
    assert(log_has(core_log, core_log_n, NVDISP_CORE_UPDATE, 1U)); /* RELEASE_ELV_TRUE */
    assert(log_has(win_log, win_log_n, NVDISP_WIN_UPDATE, 1U)); /* Flip RELEASE_ELV_TRUE */
    assert(cur_update_val == 1U); /* CursorImm RELEASE_ELV_TRUE */

    /* 4. Real HW Color Mgmt on active head: emits Core OLUT + Window ILUT + Window CSC11! */
    core_log_n = win_log_n = 0;
    col.head = 0;
    col.degamma_enabled = 1; col.degamma_len = 1; col.degamma_lut = lut1;
    col.gamma_enabled = 1; col.gamma_len = 1; col.gamma_lut = lut1;
    col.ctm_enabled = 1;
    col.ctm_csc[0][0] = 0x200000; /* +32.0 overflows CSC11 21-bit signed range -> rejected -EINVAL! */
    assert(kms_set_lut(&dev, &col) == -EINVAL);
    assert(dev.heads[0].lut_seq == 0 && lut_mem[NV_RS_KMS_OLUT_OFF + 32] == 0);

    col.ctm_csc[0][0] = 0x10000; col.ctm_csc[1][1] = 0x0c000; col.ctm_csc[2][2] = 0x08000;
    /* -EBUSY fails BEFORE mutating LUT DMA buffer or lut_seq! */
    pb_room_fail = true;
    assert(kms_set_lut(&dev, &col) == -EBUSY);
    assert(dev.heads[0].lut_seq == 0 && lut_mem[NV_RS_KMS_OLUT_OFF + 32] == 0);
    pb_room_fail = false;

    /* Core wrap check + Window -EBUSY MUST NOT leave Core wrap unpublished (core_put stays 4000)! */
    u32 saved_core_put = dev.core_put;
    dev.core_put = 4000U;
    mock_core_get = 4000U;
    core_pb_mem[4000U / sizeof(u32)] = 0xaaaaaaaaU;
    pb_win_room_fail = true;
    assert(kms_set_lut(&dev, &col) == -EBUSY);
    assert(dev.core_put == 4000U && core_pb_mem[4000U / sizeof(u32)] == 0xaaaaaaaaU);
    pb_win_room_fail = false;
    dev.core_put = saved_core_put;
    mock_core_get = 0U;

    bar1_lut_read_flushes = 0;
    lut_ev_n = 0;
    assert(kms_set_lut(&dev, &col) == 0 && dev.heads[0].lut_seq == 1);
    assert(bar1_lut_read_flushes == 1);
    /* BAR1 WC flush readl MUST occur strictly before BOTH Core and Window kickoffs! */
    assert(lut_ev_n == 3 && lut_ev[0] == 1 && lut_ev[1] == 2 && lut_ev[2] == 3);
    assert(lut_mem[NV_RS_KMS_ILUT_OFF + 32] == 0x3c);
    assert(lut_mem[NV_RS_KMS_OLUT_OFF + 32] == 0x34 && lut_mem[NV_RS_KMS_OLUT_OFF + 33] == 0x12);
    assert(log_has(core_log, core_log_n, 0x2280U, NVDISP_OLUT_CTRL_DIRECT10));
    assert(log_has(core_log, core_log_n, 0x2288U, 0x80068U));
    assert(log_has(core_log, core_log_n, 0x228cU, NV_RS_KMS_OLUT_OFF >> 8));
    assert(log_has(core_log, core_log_n, 0x2284U, NVDISP_OLUT_FP_NORM_DEFAULT));
    /* Window forces NON_TEARING (0x1U) before touching ILUT! */
    assert(win_log_n >= 4 && win_log[0].off == NVDISP_WIN_SET_CONTROL && win_log[0].val == 0x1U);
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_ILUT_CONTROL, NVDISP_ILUT_CTRL_DIRECT10));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_CTX_DMA_ILUT, 0x80068U));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_CSC11_CONTROL, 1U));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_CSC11_COEFF_C00 + 20, 0x0c000U));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_CSC11_COEFF_C00 + 40, 0x08000U));

    /* 4b. Clearing GAMMA_LUT/DEGAMMA_LUT/CTM on active Ada C77D/C67E packs identity LUTs
     * and keeps OLUT/ILUT armed with VIDMEM CtxDMA (never writing 0), while disabling CSC11! */
    core_log_n = win_log_n = 0;
    lut_ev_n = 0;
    memset(&col, 0, sizeof(col));
    col.head = 0;
    assert(kms_set_lut(&dev, &col) == 0 && dev.heads[0].lut_seq == 2);
    assert(lut_ev_n == 3 && lut_ev[0] == 1 && lut_ev[1] == 2 && lut_ev[2] == 3);
    assert(lut_mem[NV_RS_KMS_ILUT_OFF + 32] == 0x22U); /* Identity ILUT packed */
    assert(lut_mem[NV_RS_KMS_OLUT_OFF + 32] == 0xeeU && lut_mem[NV_RS_KMS_OLUT_OFF + 33] == 0x11U);
    assert(log_has(core_log, core_log_n, 0x2288U, 0x80068U)); /* OLUT still armed! */
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_CTX_DMA_ILUT, 0x80068U)); /* ILUT still armed! */
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_CSC11_CONTROL, 0U));

    /* 4c. On Blackwell C97D/C97E with VIDMEM LUT, emits LOCAL_FB|ENABLE (0x5U); NULL clears to 0. */
    dev.caps.core_channel_class = 0xc97dU;
    dev.caps.window_channel_class = 0xc97eU;
    core_log_n = win_log_n = 0;
    col.degamma_enabled = 1; col.degamma_len = 1; col.degamma_lut = lut1;
    col.gamma_enabled = 1; col.gamma_len = 1; col.gamma_lut = lut1;
    assert(kms_set_lut(&dev, &col) == 0);
    assert(log_has(core_log, core_log_n, 0x215cU, (0x400000U + NV_RS_KMS_OLUT_OFF) | 0x5U));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_SURF_LO_ILUT, (0x400000U + NV_RS_KMS_ILUT_OFF) | 0x5U));
    core_log_n = win_log_n = 0;
    memset(&col, 0, sizeof(col));
    assert(kms_set_lut(&dev, &col) == 0);
    assert(log_has(core_log, core_log_n, 0x215cU, 0U));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_SET_SURF_LO_ILUT, 0U));
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;

    /* 5. VRR-only disable (1 -> 0) timeout (!idle_ok) preserves RM/DP state; retry completes teardown! */
    pb_wait_idle_calls = 0;
    pb_wait_idle_fail_on_call = 2; /* Pre-sync succeeds, post-kickoff wait times out */
    c.vrr_enabled = 0;
    c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY);
    assert(dev.heads[0].hw_vrr_enabled); /* Not desynced */
    assert(rm_vrr_info_rem == 0 && rm_pstate_off == 0 && dpcd_107_dpy1 == 0x90U);
    assert(rm_lwsv_arm == 2 && rm_lwsv_disarm == 2);
    pb_wait_idle_fail_on_call = 0;

    core_log_n = win_log_n = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(dp_train_calls == 1 && !dev.heads[0].hw_vrr_enabled);
    assert(rm_clear_elv == 2 && rm_vrr_info_rem == 1 && rm_pstate_off == 1);
    assert(rm_lwsv_arm == 3 && rm_lwsv_disarm == 3);
    assert(dpcd_107_dpy1 == 0x10U);
    assert(log_has(core_log, core_log_n, 0x2034U, 0x1000U));
    assert(log_has(core_log, core_log_n, 0x21a8U, 0x0000U));
    assert(log_has(win_log, win_log_n, NVDISP_WIN_UPDATE, 1U));
    assert(cur_update_val == 0U);

    /* 6. VRR-only enable (0 -> 1) post-kickoff timeout (!idle_ok) leaves Core/RM/DP armed
     * (never tearing down DPCD 0x107 while Core may still flip to VRR!) and marks
     * hw_vrr_dirty so a subsequent disable (want_vrr=0 matching cached false) STILL
     * reprograms Core and completes teardown! */
    pb_wait_idle_calls = 0;
    pb_wait_idle_fail_on_call = 2;
    u32 rem_before_en_to = rm_vrr_info_rem;
    u32 pstate_off_before_en_to = rm_pstate_off;
    c.vrr_enabled = 1;
    c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EBUSY);
    assert(!dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_dirty);
    assert(dpcd_107_dpy1 == 0x90U); /* Kept armed while Core enable is in flight! */
    assert(rm_vrr_info_rem == rem_before_en_to && rm_pstate_off == pstate_off_before_en_to);
    pb_wait_idle_fail_on_call = 0;

    core_log_n = 0;
    u32 kickoffs_before = core_kickoff_calls;
    c.vrr_enabled = 0;
    c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(!dev.heads[0].hw_vrr_enabled && !dev.heads[0].hw_vrr_dirty);
    assert(log_has(core_log, core_log_n, 0x2034U, 0x1000U)); /* Reprogrammed Core despite cached false! */
    assert(core_kickoff_calls == kickoffs_before + 1 && core_last_kickoff_put == dev.core_put);

    /* 7. DP AUX failure propagates -EIO BEFORE publishing VRR state (read NACK & write NACK)! */
    c.vrr_enabled = 1;
    c.vrr_min_hz = 48;
    core_log_n = 0;
    aux_inject_mode = 1; /* Read NACK */
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(!dev.heads[0].hw_vrr_enabled && dpcd_107_dpy1 == 0x10U && core_log_n == 0);
    aux_inject_mode = 5; /* Write NACK */
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(!dev.heads[0].hw_vrr_enabled && dpcd_107_dpy1 == 0x10U && core_log_n == 0);
    aux_inject_mode = 0;

    /* 7b. DP AUX safety: NACK & short-read never clobber DPCD 0x107; DEFER & BUSY_RETRY retry cleanly! */
    aux_write_calls = 0;
    aux_inject_mode = 1; /* NACK */
    assert(!kms_vrr_set_dp_ignore_msa_gsp(&dev, 0x100U, true));
    assert(aux_write_calls == 0 && dpcd_107_dpy1 == 0x10U);
    aux_inject_mode = 2; /* short read (ret_size == 0) */
    assert(!kms_vrr_set_dp_ignore_msa_gsp(&dev, 0x100U, true));
    assert(aux_write_calls == 0 && dpcd_107_dpy1 == 0x10U);
    aux_inject_mode = 3; aux_inject_count = 0; aux_usleep_count = 0; /* DEFER -> ACK */
    assert(kms_vrr_set_dp_ignore_msa_gsp(&dev, 0x100U, true));
    assert(aux_usleep_count == 1 && aux_write_calls == 1 && dpcd_107_dpy1 == 0x90U);
    aux_inject_mode = 4; aux_inject_count = 0; aux_msleep_total = 0; /* BUSY_RETRY(7ms) -> ACK */
    assert(kms_vrr_set_dp_ignore_msa_gsp(&dev, 0x100U, false));
    assert(aux_msleep_total == 7U && aux_write_calls == 2 && dpcd_107_dpy1 == 0x10U);
    /* PRRT_kwDOV-kH5s7FCGVc: plain NV_ERR_TIMEOUT (0x65) retries cleanly on 1-byte AUX xfer! */
    aux_inject_mode = 8; aux_inject_count = 0; aux_usleep_count = 0; /* TIMEOUT(0x65) -> ACK */
    assert(kms_vrr_set_dp_ignore_msa_gsp(&dev, 0x100U, true));
    assert(aux_usleep_count == 1 && aux_write_calls == 3 && dpcd_107_dpy1 == 0x90U);
    aux_inject_mode = 0;
    assert(kms_vrr_set_dp_ignore_msa_gsp(&dev, 0x100U, false));
    assert(dpcd_107_dpy1 == 0x10U);

    /* 8. Modeset while VRR stays ON (same dpy): clears ELV block before Core modeset! */
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled && dpcd_107_dpy1 == 0x90U);
    u32 elv_before = rm_clear_elv;
    vrr_order_log_n = 0;
    c.mode.pixel_clock_khz = 590000; /* Force modeset on same dpy 0x100 with VRR still ON */
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
    assert(rm_clear_elv == elv_before + 1 && rm_last_clear_elv_dpy == 0x100U);
    {
        int elv_pos = -1, kickoff_pos = -1;
        for (u32 k = 0; k < vrr_order_log_n; k++) {
            if (vrr_order_log[k].kind == 1U && vrr_order_log[k].arg == 0x100U && elv_pos < 0)
                elv_pos = (int)k;
            if (vrr_order_log[k].kind == 2U && kickoff_pos < 0)
                kickoff_pos = (int)k;
        }
        assert(elv_pos >= 0 && kickoff_pos >= 0 && elv_pos < kickoff_pos);
    }
    assert(dpcd_107_dpy1 == 0x90U);

    /* 8b. Major 3: VRR min_hz update failure while VRR is ALREADY active restores prior RM/DP
     * state (never tearing down to disabled!); if restoration also fails, marks hw_vrr_dirty. */
    u32 rem_before_upd = rm_vrr_info_rem;
    rm_pstate_fail_mode = 1; /* fail 60 Hz update, succeed on 48 Hz restore */
    rm_pstate_fail_count = 0;
    c.vrr_min_hz = 60;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_min_hz == 48 && !dev.heads[0].hw_vrr_dirty);
    assert(rm_vrr_info_rem == rem_before_upd && dpcd_107_dpy1 == 0x90U); /* NOT torn down! */
    rm_pstate_fail_mode = 2; /* both update and restore fail -> keeps hw_vrr_dirty */
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_dirty && dpcd_107_dpy1 == 0x90U);
    rm_pstate_fail_mode = 0;
    c.vrr_min_hz = 48; /* Requesting cached rate MUST reconcile because hw_vrr_dirty is set! */
    kickoffs_before = core_kickoff_calls;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_vrr_dirty);
    assert(core_kickoff_calls == kickoffs_before + 1);

    /* 8c. Minor 6 + PRRT_kwDOV-kH5s7EyRFF: Active-VRR mode-change setup failure restores prev_mode
     * (not failing new mode) and keeps hw_vrr_dirty set while hw_active is cleared! */
    rm_pstate_fail_mode = 1; /* fail new mode 295000 kHz, succeed on rollback to prev_mode 590000 kHz */
    rm_pstate_fail_count = 0;
    rm_last_pstate_max_ext = 0;
    c.mode.pixel_clock_khz = 295000;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(rm_last_pstate_max_ext == (590000U / 100U + 48U));
    assert(dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_dirty);
    rm_pstate_fail_mode = 0;
    c.mode.pixel_clock_khz = 590000;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_vrr_enabled);

    /* 9. Modeset switching dpy (0x100 -> 0x200) while VRR stays ON tears down old dpy 0x100! */
    elv_before = rm_clear_elv;
    c.dpy_id = 0x200U;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_dpy_id == 0x200U);
    assert(rm_clear_elv == elv_before + 1 && rm_last_clear_elv_dpy == 0x100U);
    assert(rm_last_vrr_rem_dpy == 0x100U && rm_last_pstate_off_dpy == 0x100U);
    assert(dpcd_107_dpy1 == 0x10U); /* Old dpy 0x100 torn down! */
    assert(dpcd_107_dpy2 == 0x90U); /* New dpy 0x200 enabled! */

    /* 9b. Major 1 + Minor 2: Switch from VRR dpy 0x100 -> non-VRR dpy 0x200 when teardown of
     * 0x100 fails -> returns -EIO to KAPI caller while preserving committed switch state
     * (hw_dpy_id=0x200, hs->dpy_id=0x200) AND records 0x100 in device-wide vrr_pending_cleanups!
     * Head 1 is BLOCKED (-EIO) from reusing 0x100 until 0x100's pending cleanup drains;
     * once AUX recovers, Head 1 drains 0x100 BEFORE enabling VRR on 0x100 so Head 0's later
     * commits on 0x200 NEVER clobber Head 1's active VRR on 0x100! */
    c.dpy_id = 0x100U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_dpy_id == 0x100U && dpcd_107_dpy1 == 0x90U);
    aux_inject_mode = 6; /* Write NACK on 0x100 only */
    c.dpy_id = 0x200U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EIO && c.out_applied == 1);
    assert(dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x200U && dev.heads[0].dpy_id == 0x200U);
    assert(!dev.heads[0].hw_vrr_enabled && kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL);
    assert(dpcd_107_dpy1 == 0x90U); /* Teardown of 0x100 failed and is still pending! */

    /* Cross-head guard: Head 1 trying to reuse 0x100 (fixed-rate OR VRR) MUST fail -EIO! */
    struct nv_rs_kms_head_commit c1 = c;
    c1.head = 1; c1.dpy_id = 0x100U; c1.vrr_enabled = 0; c1.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c1) == -EIO && c1.out_applied == 0 && !dev.heads[1].hw_active);
    c1.vrr_enabled = 1; c1.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c1) == -EIO && c1.out_applied == 0 && !dev.heads[1].hw_active);
    /* Head 0 targeting 0x100 also blocked; commits on unrelated 0x200 MUST NOT touch 0x100 AUX! */
    c.dpy_id = 0x100U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EIO);
    u32 dpy1_aux_before = aux_dpy1_calls;
    c.dpy_id = 0x200U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
    assert(aux_dpy1_calls == dpy1_aux_before); /* ZERO unrelated AUX stalls under nv_rs_kms_lock! */
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL);

    /* Once 0x100 AUX recovers, Head 1 drains 0x100 FIRST and cleanly activates VRR on 0x100;
     * Head 0's subsequent commit on 0x200 leaves Head 1's active VRR on 0x100 intact! */
    aux_inject_mode = 0;
    c1.head = 1; c1.dpy_id = 0x100U; c1.vrr_enabled = 1; c1.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c1) == 0 && dev.heads[1].hw_active && dev.heads[1].hw_vrr_enabled);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL && dpcd_107_dpy1 == 0x90U);
    assert(kms_commit_head(&dev, &c) == 0 && dpcd_107_dpy1 == 0x90U);
    /* Cleanly disable Head 1 on 0x100 before step 10. */
    c1.enable = 0;
    assert(kms_commit_head(&dev, &c1) == 0 && !dev.heads[1].hw_active && dpcd_107_dpy1 == 0x10U);

    /* Re-verify Head 0 on 0x200 with VRR ON for step 10 disable tests. */
    c.dpy_id = 0x200U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled && dpcd_107_dpy2 == 0x90U);

    /* 10. Head disable pre-submit room failure leaves out_applied=0, whereas submitted detach timeout
     * (!idle_ok) sets out_applied=1 (distinguishing kickoff submission) while preserving active state
     * and deferring RM/DP teardown until Core confirms completion! */
    pb_room_fail = true;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 0U);
    assert(dev.heads[0].active == 1U && dev.heads[0].hw_active);
    pb_room_fail = false;

    pb_wait_idle_ok = false;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(dev.heads[0].active == 1U && !dev.heads[0].hw_active && dev.heads[0].hw_detach_pending &&
           dev.heads[0].hw_dpy_id == 0x200U && dev.heads[0].hw_vrr_enabled && dpcd_107_dpy2 == 0x90U);
    pb_wait_idle_ok = true;

    core_log_n = 0;
    u32 pwroff_before = monitor_power_off_calls;
    aux_inject_mode = 5; /* Fail DP AUX write during teardown */
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(!dev.heads[0].hw_active && !dev.heads[0].active && dev.heads[0].hw_dpy_id == 0U && !dev.heads[0].hw_vrr_enabled);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    assert(dpcd_107_dpy2 == 0x90U && monitor_power_off_calls == pwroff_before);
    assert(log_has(core_log, core_log_n, 0x2034U, 0x1000U));
    assert(log_has(core_log, core_log_n, 0x2288U, 0U)); /* OLUT disabled */

    /* 10a. If VRR teardown succeeds on disable retry BUT RM rejects monitor power-off (-EIO),
     * retain a power-off-only record (vrr_pending=false, power_off_pending=true) and retry
     * ONLY monitor power-off on next disable without repeating VRR teardown! */
    aux_inject_mode = 0;
    mock_monitor_power_off_rc = -EIO;
    u32 vrr_rem_before_pwr = rm_vrr_info_rem;
    u32 aux_w_before_pwr = aux_write_calls;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(rm_vrr_info_rem == vrr_rem_before_pwr &&
           aux_write_calls == aux_w_before_pwr + 1U && dpcd_107_dpy2 == 0x10U);
    assert(monitor_power_off_calls == pwroff_before);
    struct nv_rs_kms_vrr_cleanup *pwr_slot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
    assert(pwr_slot != NULL && !pwr_slot->vrr_pending && pwr_slot->power_off_pending);

    mock_monitor_power_off_rc = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(rm_vrr_info_rem == vrr_rem_before_pwr &&
           aux_write_calls == aux_w_before_pwr + 1U); /* Did NOT repeat VRR or AUX teardown! */
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);

    /* 10b. Failed reclamation (Head 1 hits Window -EBUSY after draining VRR teardown of 0x200)
     * MUST keep power_off_pending intact so Head 0's disable retry still powers off 0x200!
     * Conversely, a successful reclamation cancels power_off_pending so Head 0 won't power it off! */
    c.enable = 1; c.dpy_id = 0x200U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
    aux_inject_mode = 5;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == -EIO && kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    aux_inject_mode = 0;
    pwroff_before = monitor_power_off_calls;
    pb_win_room_fail = true;
    c1.enable = 1; c1.head = 1; c1.dpy_id = 0x200U; c1.vrr_enabled = 1; c1.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c1) == -EBUSY && !dev.heads[1].hw_active);
    pb_win_room_fail = false;
    pwr_slot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
    assert(pwr_slot != NULL && !pwr_slot->vrr_pending && pwr_slot->power_off_pending);
    assert(kms_commit_head(&dev, &c) == 0); /* Head 0 finishes deferred power-off of unreclaimed 0x200! */
    assert(monitor_power_off_calls == pwroff_before + 1 && kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);

    /* Now test successful reclamation by Head 1 -> cancels Head 0's deferred power-off! */
    c.enable = 1; c.dpy_id = 0x200U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
    aux_inject_mode = 5;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == -EIO && kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    aux_inject_mode = 0;
    pwroff_before = monitor_power_off_calls;
    assert(kms_commit_head(&dev, &c1) == 0 && dev.heads[1].hw_active && dev.heads[1].hw_dpy_id == 0x200U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    assert(kms_commit_head(&dev, &c) == 0); /* Head 0 disable retry is a clean no-op */
    assert(c.out_applied == 0U); /* Inactive no-op disable did NOT submit HW work */
    assert(monitor_power_off_calls == pwroff_before); /* NEVER powers off Head 1's active 0x200! */

    /* 10c. Same-display VRR disable (1->0) with new FB when DP AUX VRR teardown fails AFTER Core
     * applies MUST still finish submitting the Window flip with the new FB surface and set
     * out_applied=1 (while preserving -EIO + pending cleanup), whereas a pre-submit VRR enable
     * failure MUST leave out_applied=0 and NOT submit Window flip! */
    struct nv_rs_kms_memory fb_mem2 = { .handle_id = 4, .is_vidmem = 1, .vram_offset = 0x2340000ULL, .rm_ctxdma_handle = 0x90004U };
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 1U && dev.heads[0].hw_vrr_enabled);
    u32 win_k_before = win_kickoff_calls;
    win_log_n = 0;
    aux_inject_mode = 6; /* Fail DP AUX write on dpy1 (0x100) during same-display VRR disable */
    c.vrr_enabled = 0; c.vrr_min_hz = 0;
    c.primary_mem = &fb_mem2;
    c.fb_offset = 0x1200U;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(c.out_applied == 1U && c.out_scanout_applied == 1U); /* Core + Window BOTH submitted before returning -EIO! */
    assert(win_kickoff_calls == win_k_before + 1);
    {
        int idx_ctx = log_find(win_log, win_log_n, NVDISP_WIN_SET_CTX_DMA_ISO0, 0x90004U);
        int idx_off = log_find(win_log, win_log_n, NVDISP_WIN_SET_OFFSET_ISO0, 0x1200U >> 8);
        int idx_upd = log_find(win_log, win_log_n, NVDISP_WIN_UPDATE, 1U);
        int idx_kick = log_find_off(win_log, win_log_n, 0xffff0001U);
        assert(idx_ctx >= 0 && idx_off >= 0 && idx_upd >= 0 && idx_kick >= 0);
        assert(idx_ctx < idx_upd && idx_off < idx_upd && idx_upd < idx_kick);
    }
    assert(!dev.heads[0].hw_vrr_enabled && kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL);
    c.primary_mem = &fb_mem;
    c.fb_offset = 0U;

    /* Pre-submit failure on same-display VRR enable (0->1) while pending cleanup fails to drain
     * MUST NOT submit Window flip and MUST leave out_applied=0! */
    win_k_before = win_kickoff_calls;
    c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(c.out_applied == 0U && win_kickoff_calls == win_k_before);
    aux_inject_mode = 0;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 1U && dev.heads[0].hw_vrr_enabled);

    /* 10d. out_applied distinguishes actual HW submission from logical no-op (physical GPU
     * without BAR0: out_applied=0, out_scanout_applied=0; virtual headless: out_applied=0,
     * out_scanout_applied=1); a primary-surface flip when win_ready=false fails with -EIO,
     * whereas a Core-only commit without a primary surface still applies active head state
     * and sets out_applied=1 and out_scanout_applied=1! */
    u8 *saved_bar0 = dev.disp_bar0;
    dev.disp_bar0 = NULL;
    u32 seq_before = dev.heads[0].flip_seq;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 0U && c.out_scanout_applied == 0U);
    assert(dev.heads[0].flip_seq == seq_before + 1);
    dev.has_physical_connectors = false;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 0U && c.out_scanout_applied == 1U);
    dev.has_physical_connectors = true;
    dev.disp_bar0 = saved_bar0;

    /* #1181 rejects a primary-surface flip when win_ready=false with -EIO (neither
     * Core nor Window applied); a Core-only commit without a primary surface still
     * applies active head state and sets out_applied=1 and out_scanout_applied=1. */
    dev.win_ready[0] = false;
    c.mode.pixel_clock_khz = 591000;
    assert(kms_commit_head(&dev, &c) == -EIO && c.out_applied == 0U && c.out_scanout_applied == 0U);
    {
        struct nv_rs_kms_head_commit core_only = c;
        core_only.primary_mem = NULL;
        core_only.primary_dma_addr = 0;
        core_only.fb_width = 0;
        core_only.fb_height = 0;
        assert(kms_commit_head(&dev, &core_only) == 0 && core_only.out_applied == 1U &&
               core_only.out_scanout_applied == 1U);
    }
    dev.win_ready[0] = true;
    c.mode.pixel_clock_khz = 590000;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 1U && c.out_scanout_applied == 1U);

    /* PRRT_kwDOV-kH5s7Ez90j + PRRT_kwDOV-kH5s7E0bts: on pre-C97E (Ada C67E), a non-async flip to
     * a single-segment PRIME surface with no ContextDMA (primary_mem == NULL, primary_dma_addr != 0)
     * MUST fail with -EINVAL without pushing a Window UPDATE, advancing flip_seq, or claiming
     * out_scanout_applied=1 (which would drop the old scanout FB ref). */
    {
        struct nv_rs_kms_head_commit prime_no_ctx = c;
        u32 win_put_before = dev.win_put[0];
        u64 seq_before_prime = dev.heads[0].flip_seq;

        prime_no_ctx.primary_mem = NULL;
        prime_no_ctx.primary_dma_addr = 0x80000000ULL;
        prime_no_ctx.tearing = 0;
        assert(kms_commit_head(&dev, &prime_no_ctx) == -EINVAL);
        assert(dev.win_put[0] == win_put_before && dev.heads[0].flip_seq == seq_before_prime &&
               prime_no_ctx.out_scanout_applied == 0U);
    }

    /* C147k: C57D/C57E must NOT advertise COLOR_MGMT until C57D usage bounds allow OLUT/ILUT. */
    dev.caps.core_channel_class = 0xc57dU;
    dev.caps.window_channel_class = 0xc57eU;
    assert((kms_get_head_features_locked(&dev, 0U) & NV_RS_KMS_HEAD_FEAT_COLOR_MGMT) == 0U);
    dev.caps.core_channel_class = 0xc67dU;
    dev.caps.window_channel_class = 0xc67eU;
    assert((kms_get_head_features_locked(&dev, 0U) & NV_RS_KMS_HEAD_FEAT_COLOR_MGMT) != 0U);
    dev.caps.core_channel_class = 0xc77dU;
    dev.caps.window_channel_class = 0xc67eU;

    /* 10d2. Enabled-commit Core kickoffs whose wait_idle times out (-EBUSY) MUST still report
     * out_applied=1 (submitted) without publishing head state (flip_seq unchanged), while
     * pre-submit idle failure reports out_applied=0! */
    dev.core_put = 0; dev.win_put[0] = 0;
    /* Pre-submit VRR-only wait_idle fails on call #1 -> out_applied=0. */
    seq_before = dev.heads[0].flip_seq;
    pb_wait_idle_calls = 0; pb_wait_idle_fail_on_call = 1;
    c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 0U);
    assert(dev.heads[0].flip_seq == seq_before && dev.heads[0].hw_vrr_enabled);
    /* Post-kickoff VRR-only wait_idle fails on call #2 -> out_applied=1, flip_seq unchanged! */
    pb_wait_idle_calls = 0; pb_wait_idle_fail_on_call = 2;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(dev.heads[0].flip_seq == seq_before && dev.heads[0].hw_vrr_dirty);
    pb_wait_idle_fail_on_call = 0;
    c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled && !dev.heads[0].hw_vrr_dirty);

    /* Post-kickoff modeset (VRR 0x100 -> VRR 0x200) wait_idle fails -> out_applied=1,
     * incoming 0x200 VRR stays armed (dpcd_107_dpy2 == 0x90U) while outgoing 0x100 is deferred
     * in vrr_pending_cleanups (dpcd_107_dpy1 == 0x90U) without leaking! */
    seq_before = dev.heads[0].flip_seq;
    pb_wait_idle_ok = false;
    c.dpy_id = 0x200U; c.mode.pixel_clock_khz = 595000; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(dev.heads[0].flip_seq == seq_before && !dev.heads[0].hw_active && dev.heads[0].hw_vrr_dirty);
    assert(dev.heads[0].hw_dpy_id == 0x200U && dev.heads[0].hw_vrr_enabled);
    assert(dpcd_107_dpy2 == 0x90U && dpcd_107_dpy1 == 0x90U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL);
    /* C147T: Reusing 0x100 while Core is still busy returns -EBUSY (retryable by DRM), not -EIO! */
    c.dpy_id = 0x100U; c.mode.pixel_clock_khz = 590000; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 0U);
    pb_wait_idle_ok = true;
    /* Drain 0x100 teardown and reconcile 0x200 modeset back to 0x100 VRR. */
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_vrr_enabled);
    assert(dpcd_107_dpy2 == 0x10U && dpcd_107_dpy1 == 0x90U);

    /* Post-kickoff modeset (VRR 0x100 -> non-VRR mode change) wait_idle fails -> out_applied=1! */
    seq_before = dev.heads[0].flip_seq;
    pb_wait_idle_ok = false;
    c.mode.pixel_clock_khz = 595000; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(dev.heads[0].flip_seq == seq_before && !dev.heads[0].hw_active && dev.heads[0].hw_vrr_dirty);
    pb_wait_idle_ok = true;
    c.mode.pixel_clock_khz = 590000; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_vrr_enabled);

    /* 10f. Re-enabling a head after a detach timeout with identical dpy_id/mode/bpc MUST NOT
     * skip Core window attach; switching to a different dpy_id waits for Core detach idle BEFORE
     * powering off or tearing down VRR on the detached display, and refuses (-EBUSY) if still busy! */
    dev.core_put = 0; dev.win_put[0] = 0;
    c.enable = 0;
    pb_wait_idle_ok = false;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(!dev.heads[0].hw_active && dev.heads[0].hw_detach_pending);
    pb_wait_idle_ok = true;
    core_log_n = 0;
    c.enable = 1; /* Identical dpy_id=0x100, mode, fb_format, vrr_enabled=1 */
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending);
    assert(log_has(core_log, core_log_n, NVDISP_CORE_WIN_SET_CTRL_BASE, 0U));

    c.enable = 0;
    pb_wait_idle_ok = false;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(!dev.heads[0].hw_active && dev.heads[0].hw_detach_pending && dpcd_107_dpy1 == 0x90U);
    u32 pwroff_10f = monitor_power_off_calls;
    u32 train_10f = dp_train_calls;
    c.enable = 1; c.dpy_id = 0x200U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    /* Core detach still busy -> pre-submit -EBUSY (out_applied=0), NO link train, NO power-off, NO VRR teardown! */
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 0U);
    assert(dev.heads[0].hw_detach_pending && dpcd_107_dpy1 == 0x90U);
    assert(monitor_power_off_calls == pwroff_10f && dp_train_calls == train_10f);
    pb_wait_idle_ok = true;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending);
    assert(dpcd_107_dpy1 == 0x10U);
    assert(monitor_power_off_calls == pwroff_10f + 1 && monitor_power_off_last_dpy == 0x100U);

    /* 10e. Reopened/adopted power_off_pending entry preserves valid head owner so:
     * (i) disabling that detached head retries power-off once RM recovers, AND
     * (ii) enabling display B on that head and then disabling B ALSO retries display A's
     *      pending power-off (even when A had vrr_pending+power_off_pending), while never
     *      powering off A if another head actively owns A! */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    memset(&dev.vrr_pending_cleanups[0], 0, sizeof(dev.vrr_pending_cleanups[0]));
    dev.vrr_pending_cleanups[0].power_off_pending = true;
    dev.vrr_pending_cleanups[0].head = 0U;
    dev.vrr_pending_cleanups[0].dpy_id = 0x100U;
    pwroff_before = monitor_power_off_calls;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 0U);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);

    /* Adopted A (0x100, head=1, vrr_pending + power_off_pending): Head 1 enables B (0x200)
     * without stalling on A, then disables B (0x200) -> MUST also retry and power off A! */
    c1.enable = 0; c1.head = 1;
    assert(kms_commit_head(&dev, &c1) == 0);
    memset(&dev.vrr_pending_cleanups[0], 0, sizeof(dev.vrr_pending_cleanups[0]));
    dev.vrr_pending_cleanups[0].vrr_pending = true;
    dev.vrr_pending_cleanups[0].power_off_pending = true;
    dev.vrr_pending_cleanups[0].head = 1U;
    dev.vrr_pending_cleanups[0].dpy_id = 0x100U;
    dev.vrr_pending_cleanups[0].sor_proto = NVDISP_SOR_PROTO_DP_A;
    dev.vrr_pending_cleanups[0].mode = c.mode;
    dpcd_107_dpy1 = 0x90U;
    c1.enable = 1; c1.head = 1; c1.dpy_id = 0x200U; c1.vrr_enabled = 0; c1.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c1) == 0 && dev.heads[1].hw_active);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL); /* Unrelated VRR AUX not stalled on enable B */
    pwroff_before = monitor_power_off_calls;
    c1.enable = 0;
    assert(kms_commit_head(&dev, &c1) == 0);
    assert(monitor_power_off_calls == pwroff_before + 2); /* Both B (0x200) AND adopted A (0x100) powered off! */
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL && dpcd_107_dpy1 == 0x10U);

    /* Power-off-only A (0x100, head=1) while Head 0 actively owns A: disabling B on Head 1
     * MUST NOT power off Head 0's active display A! */
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
    c1.enable = 1; c1.head = 1; c1.dpy_id = 0x200U; c1.vrr_enabled = 0;
    assert(kms_commit_head(&dev, &c1) == 0 && dev.heads[1].hw_active);
    memset(&dev.vrr_pending_cleanups[0], 0, sizeof(dev.vrr_pending_cleanups[0]));
    dev.vrr_pending_cleanups[0].power_off_pending = true;
    dev.vrr_pending_cleanups[0].head = 1U;
    dev.vrr_pending_cleanups[0].dpy_id = 0x100U;
    pwroff_before = monitor_power_off_calls;
    c1.enable = 0;
    assert(kms_commit_head(&dev, &c1) == 0);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U); /* ONLY B, NOT active A! */

    /* Finding 2 regression: unified detach emits guarded SOR_SET_CTRL=0 for BOTH fixed-rate
     * LUT-backed heads AND VRR heads before clearing hw_dpy_id/hw_sor, and skips SOR[0] when
     * hw_dpy_id == 0. */
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_sor == 2U);
    assert(dev.heads[0].lut_ready && !dev.heads[0].hw_vrr_enabled);
    core_log_n = 0;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0U && dev.heads[0].hw_sor == 0U);
    assert(log_has(core_log, core_log_n, NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U, 0U));
    assert(log_has(core_log, core_log_n, 0x2288U, 0U)); /* OLUT cleared */
    /* VRR head with assigned SOR=1 also clears SOR[1] in the same detach batch. */
    c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_sor == 1U);
    core_log_n = 0;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0U);
    assert(log_has(core_log, core_log_n, NVDISP_CORE_SOR_SET_CTRL_BASE + 1U * 0x20U, 0U));
    assert(log_has(core_log, core_log_n, 0x2034U, 0x1000U)); /* VRR disabled */
    /* Unassigned head (hw_dpy_id == 0, hw_vrr_dirty == true) must NOT write SOR[0]=0. */
    dev.heads[0].hw_dpy_id = 0U; dev.heads[0].hw_sor = 0U; dev.heads[0].hw_vrr_dirty = true;
    core_log_n = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(!log_has(core_log, core_log_n, NVDISP_CORE_SOR_SET_CTRL_BASE, 0U));

    /* Finding 1 regression: while a display's VRR teardown remains parked in core, kms_commit_head
     * refuses reuse of that display (-EIO) while keeping unrelated displays usable! */
    dev.gpu_id = 0x10U;
    mock_core_parked_dpy = 0x100U;
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EIO && !dev.heads[0].hw_active);
    c.dpy_id = 0x200U;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x200U);
    mock_core_parked_dpy = 0U;
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);

    /* PR #1233 r2 Finding 1 regression: while a display has a pending VRR or power-off record
     * in local retention (nv_rs_retained_vrr_cleanups[]) or overflow retained sessions,
     * a non-VRR fixed-rate commit to that display MUST fail with -EIO while unrelated displays succeed! */
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));
    nv_rs_retained_vrr_cleanups[0].active = true;
    nv_rs_retained_vrr_cleanups[0].gpu_id = 0x10U;
    nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x100U;
    nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EIO && !dev.heads[0].hw_active);
    /* Power-off-only local retention record also blocks reuse of dpy 0x100U. */
    nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = false;
    nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
    assert(kms_commit_head(&dev, &c) == -EIO && !dev.heads[0].hw_active);
    /* Unrelated display 0x200U still succeeds! */
    c.dpy_id = 0x200U;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x200U);
    c.enable = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

    /* Overflow retained session entry on nv_rs_retained_session_list also blocks reuse with -EIO! */
    struct nv_rs_kms_retained_session ovf_sess;
    memset(&ovf_sess, 0, sizeof(ovf_sess));
    INIT_LIST_HEAD(&ovf_sess.link);
    ovf_sess.gpu_id = 0x10U;
    ovf_sess.unquiesced_vrr_count = 1U;
    ovf_sess.unquiesced_vrr[0].dpy_id = 0x100U;
    ovf_sess.unquiesced_vrr[0].vrr_pending = true;
    list_add_tail(&ovf_sess.link, &nv_rs_retained_session_list);
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.vrr_enabled = 0;
    assert(kms_commit_head(&dev, &c) == -EIO && !dev.heads[0].hw_active);
    c.dpy_id = 0x200U;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x200U);
    list_del_init(&ovf_sess.link);

    /* PR #1233 r3 Finding 2 regression: failed first enable on head 1 whose DP MSA-ignore write
     * succeeded, P-state setup failed, and rollback AUX write failed records VRR-only cleanup
     * associated with head 1 without power_off_pending.
     * - Disabling unrelated head 0 MUST NOT drain head 1's rollback record.
     * - Disabling head 1 while AUX still fails returns -EIO without powering off the display.
     * - Once AUX recovers, disabling head 1 retries and clears MSA-ignore without powering off! */
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[1].hw_active);
    dpcd_107_dpy2 = 0x10U;
    rm_pstate_fail_mode = 2;
    aux_inject_mode = 7; aux_inject_count = 0;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(!dev.heads[1].hw_active && dev.heads[1].hw_dpy_id == 0U);
    assert((dpcd_107_dpy2 & 0x80U) != 0U); /* Sink still has MSA-ignore bit set! */
    {
        struct nv_rs_kms_vrr_cleanup *vslot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
        assert(vslot && vslot->vrr_pending && !vslot->power_off_pending &&
               vslot->has_vrr_head && vslot->vrr_head == 1U);
    }
    /* Disabling unrelated head 0 leaves head 1's VRR-only record untouched! */
    pwroff_before = monitor_power_off_calls;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    assert(monitor_power_off_calls == pwroff_before);
    /* Disabling head 1 while AUX still fails returns -EIO and does NOT power off 0x200U! */
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    assert(monitor_power_off_calls == pwroff_before);
    /* AUX recovers -> disabling head 1 drains the VRR-only rollback and clears MSA-ignore,
     * still WITHOUT sending monitor power-off to a display head 1 never acquired! */
    aux_inject_mode = 0; rm_pstate_fail_mode = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    assert((dpcd_107_dpy2 & 0x80U) == 0U);
    assert(monitor_power_off_calls == pwroff_before);

    /* Mixed-head check: head 0 owns deferred power_off_pending for 0x200U, head 1 fails
     * first-enable VRR rollback on 0x200U -> disabling head 1 clears ONLY vrr_pending without
     * powering off head 0's display; disabling head 0 then powers it off! */
    assert(kms_vrr_record_pending_power_off(&dev, 0x200U, 0U));
    dpcd_107_dpy2 = 0x10U;
    rm_pstate_fail_mode = 2;
    aux_inject_mode = 7; aux_inject_count = 0;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EIO);
    aux_inject_mode = 0; rm_pstate_fail_mode = 0;
    pwroff_before = monitor_power_off_calls;
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);
    assert((dpcd_107_dpy2 & 0x80U) == 0U);
    assert(monitor_power_off_calls == pwroff_before); /* Did NOT power off head 0's display! */
    {
        struct nv_rs_kms_vrr_cleanup *vslot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
        assert(vslot && !vslot->vrr_pending && vslot->power_off_pending && vslot->head == 0U);
    }
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);

    /* PR #1233 r3 Finding 3 end-to-end scenario: fixed-rate detach of A times out -> Core reaches
     * idle -> switch to B cannot power off A (records deferred power-off) -> link training for B
     * fails -> explicit DPMS-on for A cancels deferred power-off -> later successful modeset to B
     * MUST NOT power off A! */
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
    pb_wait_idle_ok = false;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_detach_pending);
    pb_wait_idle_ok = true;
    mock_monitor_power_off_rc = -EIO;
    dp_train_fail = true;
    c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0;
    assert(kms_commit_head(&dev, &c) == -EIO);
    {
        struct nv_rs_kms_vrr_cleanup *vslot = kms_vrr_find_pending_cleanup(&dev, 0x100U);
        assert(vslot && !vslot->vrr_pending && vslot->power_off_pending && vslot->head == 0U);
    }
    /* Explicit DPMS-on for A through production nv_rs_modeset_set_dpy_attribute() cancels the deferred VRR power-off record. */
    test_dpms_on_prod(&dev, 0x100U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
    /* Later successful modeset to B runs kms_vrr_retry_head_power_off_only -> zero power-off for A! */
    mock_monitor_power_off_rc = 0;
    dp_train_fail = false;
    pwroff_before = monitor_power_off_calls;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x200U);
    assert(monitor_power_off_calls == pwroff_before);
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);

    /* PR #1233 r4 Finding 1: protect an incoming display after an unconfirmed Core switch.
     * Head 0 is inactive with a power-off-only record for B (0x200U). Head 1 switches from
     * VRR display A (0x100U) to fixed-rate B (0x200U) and Core wait_idle times out.
     * Disabling head 0 MUST defer power-off (neither powering off B nor dropping the record)
     * while head 1 has hw_switch_pending on B. */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);
    memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));

    /* Branch 1a: confirm reclamation of B -> cancels B's deferred power-off, zero power-off sent. */
    assert(kms_vrr_record_pending_power_off(&dev, 0x200U, 0U));
    c.enable = 1; c.head = 1; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active && dev.heads[1].hw_vrr_enabled);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(!dev.heads[1].hw_active && !dev.heads[1].hw_vrr_dirty &&
           dev.heads[1].hw_switch_pending && dev.heads[1].hw_dpy_id == 0x200U);
    /* Head 0 disable while head 1's switch is unconfirmed MUST defer B's power-off. */
    pwroff_before = monitor_power_off_calls;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(monitor_power_off_calls == pwroff_before);
    {
        struct nv_rs_kms_vrr_cleanup *vslot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
        assert(vslot && !vslot->vrr_pending && vslot->power_off_pending && vslot->head == 0U);
    }
    /* While Core is still busy, retrying B on head 1 returns -EBUSY and preserves deferral. */
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 0U);
    assert(dev.heads[1].hw_switch_pending && kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    /* Core catches up and head 1 confirms fixed-rate B even if AUX writes fail (must NOT run
     * spurious VRR teardown on fixed-rate B!) -> cancels B's deferred power-off, zero power-off! */
    pb_wait_idle_ok = true;
    aux_inject_mode = 5;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active &&
           !dev.heads[1].hw_switch_pending && !dev.heads[1].hw_vrr_dirty &&
           dev.heads[1].hw_dpy_id == 0x200U);
    aux_inject_mode = 0;
    assert(monitor_power_off_calls == pwroff_before);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 1b: switch to B abandoned via head 1 disable -> retries and powers off B! */
    assert(kms_vrr_record_pending_power_off(&dev, 0x200U, 0U));
    c.enable = 1; c.head = 1; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[1].hw_switch_pending);
    pwroff_before = monitor_power_off_calls;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0 && monitor_power_off_calls == pwroff_before);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    pb_wait_idle_ok = true;
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[1].hw_switch_pending);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);

    /* Branch 1c: switch to B abandoned via head 1 modeset to display C (0x300U) -> powers off B! */
    assert(kms_vrr_record_pending_power_off(&dev, 0x200U, 0U));
    c.enable = 1; c.head = 1; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[1].hw_switch_pending);
    pwroff_before = monitor_power_off_calls;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0 && monitor_power_off_calls == pwroff_before);
    pb_wait_idle_ok = true;
    c.enable = 1; c.head = 1; c.dpy_id = 0x300U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active &&
           !dev.heads[1].hw_switch_pending && dev.heads[1].hw_dpy_id == 0x300U);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 1c-timeout: first Core wait (prior switch to B) succeeds, second Core wait (after
     * B's detach kickoff in kms_hw_detach_head_core) times out -> must return -EBUSY, keep B
     * powered on with cleanup record intact, and power off B once on retry after detach settles! */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    assert(kms_vrr_record_pending_power_off(&dev, 0x200U, 0U));
    c.enable = 1; c.head = 1; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[1].hw_switch_pending);
    pwroff_before = monitor_power_off_calls;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0 && monitor_power_off_calls == pwroff_before);
    pb_wait_idle_ok = true;
    pb_wait_idle_calls = 0;
    pb_wait_idle_fail_on_call = 2; /* Call 1: pre-detach idle OK; Call 2: B detach kickoff wait times out */
    c.enable = 1; c.head = 1; c.dpy_id = 0x300U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(pb_wait_idle_calls == 2);
    assert(!dev.heads[1].hw_switch_pending && dev.heads[1].hw_detach_pending &&
           dev.heads[1].hw_dpy_id == 0x200U);
    assert(monitor_power_off_calls == pwroff_before);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) != NULL);
    /* Core completes detach -> retry commit to C powers off B exactly once and clears record! */
    pb_wait_idle_fail_on_call = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active &&
           !dev.heads[1].hw_detach_pending && !dev.heads[1].hw_switch_pending &&
           dev.heads[1].hw_dpy_id == 0x300U);
    assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 1d: cross-head quiesce fails BEFORE submitting a detach (Core push buffer full) ->
     * exercise the real kms_hw_quiesce_heads_for_enable() (failing only Core reservation while
     * Window reservation succeeds), assert detach was attempted without a kickoff, and verify
     * oh->hw_switch_pending stays set with oh->hw_detach_pending clear so a later modeset on
     * head 1 still submits Core detach before tearing down / powering off B! */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    assert(kms_vrr_record_pending_power_off(&dev, 0x200U, 0U));
    c.enable = 1; c.head = 1; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[1].hw_switch_pending);
    pb_wait_idle_ok = true;
    {
        u32 reads_before = core_get_reads;
        u32 kickoffs_before = core_kickoff_calls;
        u32 put_before = dev.core_put;
        pb_core_room_fail = true;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        pb_core_room_fail = false;
        assert(core_get_reads > reads_before);
        assert(core_kickoff_calls == kickoffs_before);
        assert(dev.core_put == put_before);
        assert(dev.heads[1].hw_switch_pending && !dev.heads[1].hw_detach_pending);
    }
    /* Subsequent head 1 modeset to C must still submit Core detach (core_kickoff_calls increments
     * for detach + modeset) before powering off B! */
    {
        u32 kickoffs_before = core_kickoff_calls;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 1; c.dpy_id = 0x300U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active &&
               !dev.heads[1].hw_switch_pending && dev.heads[1].hw_dpy_id == 0x300U);
        assert(core_kickoff_calls >= kickoffs_before + 2);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);
    }
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 1e (PR #1233 r6 Finding 2): Head 0 switches VRR A (0x100U) -> VRR B (0x200U) and
     * Core wait_idle times out (hw_switch_pending && hw_vrr_enabled && hw_vrr_dirty on B).
     * When Head 1 takes over B at fixed rate, cross-head quiesce MUST tear down B's VRR setup
     * (or record it in vrr_pending_cleanups and block takeover if teardown fails) rather than
     * silently leaking B's RM/DP VRR state! */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
    dpcd_107_dpy1 = 0x10U; dpcd_107_dpy2 = 0x10U;
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dpcd_107_dpy1 == 0x90U);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending &&
           dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_dirty && dpcd_107_dpy2 == 0x90U);
    /* Subcase 1e-fail: AUX NACK during cross-head quiesce VRR teardown records B for retry (preserving
     * B's pending-switch power-off intent while takeover is failed, PRRT_kwDOV-kH5s7FS09A) and blocks
     * with ZERO power-off attempts across both the failure and successful reclamation (PRRT_kwDOV-kH5s7FTVMt)! */
    {
        u32 attempts_before_1e = monitor_power_off_attempts;
        pb_wait_idle_ok = true;
        aux_inject_mode = 5;
        c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && !dev.heads[1].hw_active);
        assert(monitor_power_off_attempts == attempts_before_1e);
        {
            struct nv_rs_kms_vrr_cleanup *vslot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
            assert(vslot && vslot->vrr_pending && vslot->power_off_pending);
        }
        assert(dpcd_107_dpy2 == 0x90U);
        /* Subcase 1e-recover: AUX recovers -> retrying Head 1 fixed-rate B drains B's VRR, cancels
         * B's deferred power-off without powering B off, and activates B! */
        aux_inject_mode = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active &&
               dev.heads[1].hw_dpy_id == 0x200U && !dev.heads[1].hw_vrr_enabled);
        assert(monitor_power_off_attempts == attempts_before_1e);
    }
    assert(dpcd_107_dpy2 == 0x10U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);
    /* Subcase 1e-clean: healthy AUX tears down B's VRR directly during cross-head quiesce in one call! */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
    dpcd_107_dpy1 = 0x10U; dpcd_107_dpy2 = 0x10U;
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
    pb_wait_idle_ok = false;
    c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending && dpcd_107_dpy2 == 0x90U);
    pb_wait_idle_ok = true;
    c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[1].hw_active &&
           dev.heads[1].hw_dpy_id == 0x200U && !dev.heads[1].hw_vrr_enabled &&
           !dev.heads[0].hw_vrr_enabled && !dev.heads[0].hw_vrr_dirty);
    assert(dpcd_107_dpy2 == 0x10U);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
    c.enable = 0; c.head = 1;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 1f: Core switch timeout MUST record the incoming display's planned DSC state
     * so close, cross-head quiesce, and retries observe hw_dsc_enabled/hw_dsc_plan. */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
    dp_train_enable_dsc = false;
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && !dev.heads[0].hw_dsc_enabled);
    pb_wait_idle_ok = false;
    dp_train_enable_dsc = true;
    c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY && c.out_applied == 1U);
    assert(dev.heads[0].hw_switch_pending && dev.heads[0].hw_dpy_id == 0x200U &&
           dev.heads[0].hw_dsc_enabled && dev.heads[0].hw_dsc_plan.dsc_enabled == 1U);
    dp_train_enable_dsc = false;
    pb_wait_idle_ok = true;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_dsc_enabled);

    /* PR #1233 r4 Finding 2: cancel deferred power-off intent on a pending detach when explicit
     * DPMS-on succeeds before any cleanup record exists, while preserving retry without DPMS-on
     * and preserving VRR teardown state. */
    /* Branch 2a: fixed-rate detach times out + RM rejects power-off -> DPMS-on cancels intent ->
     * Core catches up + modeset to B sends ZERO power-off to A. */
    dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
    pb_wait_idle_ok = false;
    mock_monitor_power_off_rc = -EIO;
    {
        u32 attempts_before = monitor_power_off_attempts;
        pwroff_before = monitor_power_off_calls;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(monitor_power_off_attempts == attempts_before + 1 &&
               monitor_power_off_attempt_last_dpy == 0x100U);
        assert(monitor_power_off_calls == pwroff_before);
    }
    assert(dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending);
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
    /* Explicit DPMS-on for A through production nv_rs_modeset_set_dpy_attribute() clears pending-detach power-off intent without clearing hw_detach_pending. */
    test_dpms_on_prod(&dev, 0x100U);
    assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_detach_power_off_pending);
    pb_wait_idle_ok = true;
    mock_monitor_power_off_rc = 0;
    {
        u32 attempts_before = monitor_power_off_attempts;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active &&
               !dev.heads[0].hw_detach_pending && dev.heads[0].hw_dpy_id == 0x200U);
        assert(monitor_power_off_attempts == attempts_before);
        assert(monitor_power_off_calls == pwroff_before);
    }
    assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 2b: same fixed-rate detach timeout + RM power-off failure WITHOUT intervening DPMS-on ->
     * Core catches up + modeset to B retries and powers off A. */
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
    pb_wait_idle_ok = false;
    mock_monitor_power_off_rc = -EIO;
    {
        u32 attempts_before = monitor_power_off_attempts;
        pwroff_before = monitor_power_off_calls;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(monitor_power_off_attempts == attempts_before + 1 &&
               monitor_power_off_attempt_last_dpy == 0x100U);
        assert(monitor_power_off_calls == pwroff_before);
    }
    assert(dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending);
    pb_wait_idle_ok = true;
    mock_monitor_power_off_rc = 0;
    {
        u32 attempts_before = monitor_power_off_attempts;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active &&
               !dev.heads[0].hw_detach_pending && !dev.heads[0].hw_detach_power_off_pending);
        assert(monitor_power_off_attempts == attempts_before + 1 &&
               monitor_power_off_attempt_last_dpy == 0x100U);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
    }
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);

    /* Branch 2c: VRR detach times out -> explicit DPMS-on cancels power-off intent WITHOUT clearing
     * hw_detach_pending or VRR teardown -> modeset to B still clears DPCD 0x107 without power-off. */
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dpcd_107_dpy1 == 0x90U);
    pb_wait_idle_ok = false;
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == -EBUSY);
    assert(dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending &&
           dev.heads[0].hw_vrr_dirty);
    test_dpms_on_prod(&dev, 0x100U);
    assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_detach_power_off_pending &&
           dev.heads[0].hw_vrr_dirty && dpcd_107_dpy1 == 0x90U);
    pb_wait_idle_ok = true;
    pwroff_before = monitor_power_off_calls;
    c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active &&
           !dev.heads[0].hw_detach_pending && !dev.heads[0].hw_vrr_dirty);
    assert(dpcd_107_dpy1 == 0x10U);
    assert(monitor_power_off_calls == pwroff_before);
    c.enable = 0; c.head = 0;
    assert(kms_commit_head(&dev, &c) == 0);

    /* PRRT_kwDOV-kH5s7E0btm: DSC disable whose Core detach succeeds but DSC teardown fails (-EBUSY)
     * MUST still report out_scanout_applied=1 (both on the initial detach and on a cleanup-only retry)
     * so DRM releases hw_scanout_fb on the detached Window. */
    {
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
        dev.heads[0].hw_dsc_enabled = true;
        mock_dsc_teardown_ok = false;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(c.out_scanout_applied == 1U && dev.heads[0].hw_disable_cleanup_pending);
        /* Cleanup-only retry while DSC teardown still fails also keeps out_scanout_applied=1. */
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(c.out_scanout_applied == 1U && dev.heads[0].hw_disable_cleanup_pending);
        mock_dsc_teardown_ok = true;
        assert(kms_commit_head(&dev, &c) == 0 && c.out_scanout_applied == 1U &&
               !dev.heads[0].hw_disable_cleanup_pending);
    }

    /* PRRT_kwDOV-kH5s7E0btk: when kms_hw_quiesce_heads_for_enable confirms a pending DSC detach
     * with hw_detach_power_off_pending=true and the incoming enable fails link training, deferred
     * power-off for the old display MUST be preserved in dsc_pending_power_off_mask +
     * hw_pending_cleanup_dpy_mask so a subsequent commit powers off the old display. */
    {
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
        dev.heads[0].hw_dsc_enabled = true;
        pb_wait_idle_ok = false;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending &&
               dev.heads[0].hw_dsc_enabled);

        /* Core catches up, incoming re-enable on 0x100 fails DP link training -> kms_hw_quiesce_heads_for_enable
         * confirms detach and preserves power-off for 0x100! */
        pb_wait_idle_ok = true;
        mock_monitor_power_off_rc = 0;
        dp_train_fail = true;
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U;
        assert(kms_commit_head(&dev, &c) == -EIO);
        assert(!dev.heads[0].hw_detach_pending && !dev.heads[0].hw_detach_power_off_pending);
        assert((dev.dsc_pending_power_off_mask & 0x100U) != 0U);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & 0x100U) != 0U);

        /* Subsequent enable on 0x200 with link training working -> drains and powers off 0x100! */
        dp_train_fail = false;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x200U);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
        assert((dev.dsc_pending_power_off_mask & 0x100U) == 0U);
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);
    }

    /* PRRT_kwDOV-kH5s7E72r_: DSC+VRR disable retry must transfer power-off ownership to the VRR
     * cleanup slot and clear dsc_pending_power_off_mask so no separate DSC power-off pass can
     * power off the display while VRR teardown is still pending. */
    {
        struct nv_rs_kms_vrr_cleanup *slot;
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_vrr_enabled);
        dev.heads[0].hw_dsc_enabled = true;

        /* Pass 1: Core detaches, DSC teardown fails -> dsc_pending_power_off_mask set, returns -EBUSY. */
        mock_dsc_teardown_ok = false;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(dev.heads[0].hw_disable_cleanup_pending);
        assert((dev.dsc_pending_power_off_mask & 0x100U) != 0U);

        /* Pass 2: DSC teardown succeeds, VRR teardown fails -> power-off moves to VRR slot and
         * dsc_pending_power_off_mask bit 0x100U is cleared! */
        mock_dsc_teardown_ok = true;
        aux_inject_mode = 5;
        pwroff_before = monitor_power_off_calls;
        assert(kms_commit_head(&dev, &c) == -EIO);
        assert(monitor_power_off_calls == pwroff_before);
        assert((dev.dsc_pending_power_off_mask & 0x100U) == 0U);
        slot = kms_vrr_find_pending_cleanup(&dev, 0x100U);
        assert(slot && slot->vrr_pending && slot->power_off_pending);

        /* Pass 3: VRR teardown succeeds -> drains VRR and powers off 0x100U once. */
        aux_inject_mode = 0;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        assert((dev.dsc_pending_power_off_mask & 0x100U) == 0U);
    }

    /* PRRT_kwDOV-kH5s7E8oFC: Inactive head with BOTH a DSC power-off bit and a VRR-only cleanup
     * slot for the same dpy must keep power-off blocked while VRR teardown fails, yet still reach
     * the VRR drain and complete power-off once AUX recovers! */
    {
        struct nv_rs_kms_vrr_cleanup *slot;
        dev.dsc_pending_power_off_mask |= 0x100U;
        dev.heads[0].hw_pending_cleanup_dpy_mask |= 0x100U;
        slot = kms_vrr_alloc_cleanup_slot(&dev, 0x100U);
        assert(slot != NULL);
        slot->dpy_id = 0x100U;
        slot->vrr_pending = true;
        slot->has_vrr_head = true;
        slot->vrr_head = 0U;
        slot->power_off_pending = false;
        slot->sor_proto = 8U;

        /* While AUX fails, disable retry keeps power-off blocked and returns -EBUSY/-EIO. */
        aux_inject_mode = 5;
        pwroff_before = monitor_power_off_calls;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) != 0);
        assert(monitor_power_off_calls == pwroff_before);
        assert((dev.dsc_pending_power_off_mask & 0x100U) != 0U);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL);

        /* Once AUX recovers, disable retry drains VRR AND powers off 0x100U cleanly! */
        aux_inject_mode = 0;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
        assert((dev.dsc_pending_power_off_mask & 0x100U) == 0U);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & 0x100U) == 0U);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
    }

    /* PRRT_kwDOV-kH5s7E_-01: fresh-enable CONFIG_VRR_PSTATE failure MUST attempt P-state disable
     * during rollback (vrr_enabled=false, vrr_dirty=true); when that disable succeeds rollback is
     * clean, and when that disable also fails it sets out_rollback_failed so a pending VRR cleanup
     * record is retained for retry. */
    {
        u32 pstate_off_before = rm_pstate_off;
        rm_pstate_fail_mode = 2;
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == -EIO);
        assert(rm_pstate_off == pstate_off_before + 1U && rm_last_pstate_off_dpy == 0x100U);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);

        rm_pstate_fail_mode = 3;
        assert(kms_commit_head(&dev, &c) == -EIO);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL &&
               kms_vrr_find_pending_cleanup(&dev, 0x100U)->vrr_pending);
        rm_pstate_fail_mode = 0;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
    }

    /* PRRT_kwDOV-kH5s7E_-05: fixed-rate head disable MUST still detach Core even when all 16 VRR
     * cleanup slots are occupied by other displays, powering off immediately when unowned (owner=0)
     * and preserving deferred power-off in dsc_pending_power_off_mask + hw_pending_cleanup_dpy_mask
     * when another head has an unconfirmed switch/detach on the same display (owner=1). */
    {
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
        for (u32 si = 0U; si < NV_RS_KMS_MAX_CONNECTORS; si++) {
            dev.vrr_pending_cleanups[si].dpy_id = 0x10000U << si;
            dev.vrr_pending_cleanups[si].vrr_pending = true;
            dev.vrr_pending_cleanups[si].has_vrr_head = true;
            dev.vrr_pending_cleanups[si].vrr_head = 1U;
        }
        pwroff_before = monitor_power_off_calls;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);

        /* Owner=1 with full 16-slot VRR table: detach succeeds and falls back to dsc_pending_power_off_mask! */
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
        dev.heads[1].hw_dpy_id = 0x100U;
        dev.heads[1].hw_switch_pending = true;
        pwroff_before = monitor_power_off_calls;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);
        assert(monitor_power_off_calls == pwroff_before);
        assert((dev.dsc_pending_power_off_mask & 0x100U) != 0U);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & 0x100U) != 0U);

        /* Clean up synthetic 16-slot table & head 1 switch flag and verify deferred power-off drains. */
        dev.heads[1].hw_switch_pending = false;
        dev.heads[1].hw_dpy_id = 0U;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        assert(kms_commit_head(&dev, &c) == 0);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
        assert((dev.dsc_pending_power_off_mask & 0x100U) == 0U);
        assert((dev.heads[0].hw_pending_cleanup_dpy_mask & 0x100U) == 0U);
        dev.core_put = 0U; dev.win_put[0] = 0U; dev.win_put[1] = 0U;
        core_log_n = 0U; win_log_n = 0U;
    }

    /* PRRT_kwDOV-kH5s7FAtla: Confirmed DP disconnect retires absent-sink AUX DPCD 0x107 teardown
     * while keeping RM-side VRR teardown retryable; connected sinks still require AUX confirmation. */
    {
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_vrr_enabled);
        /* (a) Confirmed disconnect before disable: RM teardown succeeds, failing AUX is retired -> rc == 0! */
        dev.dsc_disconnected_mask |= 0x100U;
        dev.vrr_aux_retired_mask |= 0x100U;
        aux_inject_mode = 5; /* Would NACK if attempted */
        int aux_before = aux_dpy1_calls;
        int pstate_off_before = rm_pstate_off;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_active);
        assert(rm_pstate_off == pstate_off_before + 1 && aux_dpy1_calls == aux_before);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        aux_inject_mode = 0;
        dev.dsc_disconnected_mask &= ~0x100U;
        dev.vrr_aux_retired_mask &= ~0x100U;

        /* (b) Connected sink: RM succeeds + AUX fails -> returns -EIO with ONLY KMS_VRR_STEP_AUX pending;
         *     subsequent confirmed disconnect retires AUX without re-running RM! */
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
        aux_inject_mode = 5;
        pstate_off_before = rm_pstate_off;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EIO);
        assert(rm_pstate_off == pstate_off_before + 1);
        {
            struct nv_rs_kms_vrr_cleanup *sl = kms_vrr_find_pending_cleanup(&dev, 0x100U);
            assert(sl != NULL && sl->vrr_pending && sl->vrr_steps == KMS_VRR_STEP_AUX);
        }
        dev.dsc_disconnected_mask |= 0x100U;
        dev.vrr_aux_retired_mask |= 0x100U;
        aux_before = aux_dpy1_calls;
        pstate_off_before = rm_pstate_off;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(rm_pstate_off == pstate_off_before && aux_dpy1_calls == aux_before);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        aux_inject_mode = 0;
        dev.dsc_disconnected_mask &= ~0x100U;
        dev.vrr_aux_retired_mask &= ~0x100U;

        /* (c) Disconnected sink with RM failure: AUX retired, RM-side stays retryable until RM succeeds! */
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
        dev.dsc_disconnected_mask |= 0x100U;
        dev.vrr_aux_retired_mask |= 0x100U;
        rm_pstate_fail_mode = 3;
        aux_inject_mode = 5;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EIO);
        {
            struct nv_rs_kms_vrr_cleanup *sl = kms_vrr_find_pending_cleanup(&dev, 0x100U);
            assert(sl != NULL && sl->vrr_pending && sl->vrr_steps == KMS_VRR_STEP_RM);
        }
        rm_pstate_fail_mode = 0;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        aux_inject_mode = 0;
        dev.dsc_disconnected_mask &= ~0x100U;
        dev.vrr_aux_retired_mask &= ~0x100U;

        /* (d) PRRT_kwDOV-kH5s7FCGVV + PRRT_kwDOV-kH5s7FDQw- + PRRT_kwDOV-kH5s7FD8in:
         *     Fail BOTH RM and AUX teardown on first disable (so BOTH steps + power_off_pending
         *     are pending), then drive disconnect AND reconnect through production
         *     kms_query_connectors() before retry -> disconnect retires both AUX and power-off
         *     (probing DPCD 0x07 only on connected 0x200), reconnect clears dsc_disconnected_mask
         *     (probing DPCD 0x07 on both 0x100 and 0x200) while preserving BOTH retirement masks,
         *     and cleanup retry completes RM teardown for 0x100 with 0 DPCD 0x107 AUX transactions
         *     and 0 monitor power-off attempts! */
        {
            struct nv_rs_kms_connector_info conns[4];
            u32 conn_cnt = 0U;
            u32 pwroff_attempts_before;

            c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
            assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
            rm_pstate_fail_mode = 3;
            aux_inject_mode = 5;
            pwroff_before = monitor_power_off_calls;
            pwroff_attempts_before = monitor_power_off_attempts;
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == -EIO);
            assert(monitor_power_off_attempts == pwroff_attempts_before &&
                   monitor_power_off_calls == pwroff_before);
            {
                struct nv_rs_kms_vrr_cleanup *sl = kms_vrr_find_pending_cleanup(&dev, 0x100U);
                assert(sl != NULL && sl->vrr_pending &&
                       sl->vrr_steps == KMS_VRR_STEP_ALL && sl->power_off_pending);
            }
            /* Production connector probe observes 0x100U disconnected -> retires AUX & power-off,
             * and reads DPCD 0x07 ONLY for connected 0x200U. */
            mock_conn_supported_mask = 0x300U;
            mock_conn_connected_mask = 0x200U;
            aux_dpcd7_read_mask = 0U;
            assert(kms_query_connectors(&dev, conns, 4, &conn_cnt) == 0 && conn_cnt == 2U);
            assert(aux_dpcd7_read_mask == 0x200U);
            assert(conns[0].dpy_id == 0x100U && !conns[0].connected &&
                   conns[1].dpy_id == 0x200U && conns[1].connected);
            assert(kms_dp_is_disconnected(&dev, 0x100U) &&
                   kms_vrr_is_aux_retired(&dev, 0x100U) &&
                   kms_vrr_is_power_off_retired(&dev, 0x100U));
            /* Production connector probe observes 0x100U reconnected -> reads DPCD 0x07 on BOTH
             * 0x100U and 0x200U, clears dsc_disconnected_mask, and keeps BOTH retirement masks! */
            mock_conn_connected_mask = 0x300U;
            aux_dpcd7_read_mask = 0U;
            assert(kms_query_connectors(&dev, conns, 4, &conn_cnt) == 0 && conn_cnt == 2U);
            assert(aux_dpcd7_read_mask == 0x300U);
            assert(conns[0].dpy_id == 0x100U && conns[0].connected &&
                   conns[1].dpy_id == 0x200U && conns[1].connected);
            assert(!kms_dp_is_disconnected(&dev, 0x100U) &&
                   kms_vrr_is_aux_retired(&dev, 0x100U) &&
                   kms_vrr_is_power_off_retired(&dev, 0x100U));
            rm_pstate_fail_mode = 0;
            rm_last_pstate_off_dpy = 0U;
            pstate_off_before = rm_pstate_off;
            aux_before = aux_dpy1_calls;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(rm_pstate_off == pstate_off_before + 1 && rm_last_pstate_off_dpy == 0x100U);
            assert(aux_dpy1_calls == aux_before); /* Unfinished AUX stayed retired after reconnect! */
            assert(monitor_power_off_attempts == pwroff_attempts_before &&
                   monitor_power_off_calls == pwroff_before); /* 0 power-off attempts! */
            assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
            aux_inject_mode = 0;
            dev.vrr_aux_retired_mask &= ~0x100U;
            dev.vrr_power_off_retired_mask &= ~0x100U;
        }
        dev.core_put = 0U; dev.win_put[0] = 0U; dev.win_put[1] = 0U;
        core_log_n = 0U; win_log_n = 0U;
    }

    /* PRRT_kwDOV-kH5s7FAtli + PRRT_kwDOV-kH5s7FAtlq (Major):
     * Display A has DSC + VRR active; disable confirms Core detach then DSC fails -> A stays on
     * cleanup-only head with hw_vrr_enabled=true & dsc_pending_power_off_mask |= A.
     * Same-head switch to B where DSC now succeeds, A's VRR teardown fails, AND B's link training
     * fails MUST:
     *   1) NOT power off A before A's VRR teardown succeeds (FAtli), AND
     *   2) Transfer A's VRR + power-off obligation into a display-scoped VRR cleanup slot BEFORE
     *      clearing hw_dpy_id so A remains retryable even after B fails link training (FAtlq)! */
    {
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_vrr_enabled);
        dev.heads[0].hw_dsc_enabled = true;
        mock_dsc_teardown_ok = false;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY);
        assert(!dev.heads[0].hw_active && dev.heads[0].hw_disable_cleanup_pending &&
               dev.heads[0].hw_dpy_id == 0x100U && dev.heads[0].hw_vrr_enabled &&
               (dev.dsc_pending_power_off_mask & 0x100U) != 0U);

        /* Switch head 0 to B (0x200U): DSC for A now succeeds, A's VRR teardown fails, B link fails! */
        mock_dsc_teardown_ok = true;
        rm_pstate_fail_mode = 3;
        dp_train_fail = true;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EIO);
        dp_train_fail = false;
        /* A must NOT have been powered off while VRR teardown failed, AND A's slot must survive! */
        assert(monitor_power_off_calls == pwroff_before);
        assert(dev.heads[0].hw_dpy_id == 0U);
        {
            struct nv_rs_kms_vrr_cleanup *sl = kms_vrr_find_pending_cleanup(&dev, 0x100U);
            assert(sl != NULL && sl->vrr_pending && sl->power_off_pending);
        }
        /* Once RM recovers, a subsequent head-0 disable drains A's VRR teardown AND powers off A! */
        rm_pstate_fail_mode = 0;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);
        assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x100U);
        dev.core_put = 0U; dev.win_put[0] = 0U; dev.win_put[1] = 0U;
        core_log_n = 0U; win_log_n = 0U;
    }

    /* PRRT_kwDOV-kH5s7E2_1A: virtual/synthetic platform device (gpu_id == 0 or is_placeholder,
     * caps.display_present == 1, has_physical_connectors == false) MUST advertise COLOR_MGMT,
     * while a physical display GPU (gpu_id != 0, !is_placeholder) without connectors MUST NOT. */
    {
        struct nv_rs_kms_device vdev;
        memset(&vdev, 0, sizeof(vdev));
        vdev.num_heads = 1U;
        vdev.caps.display_present = 1U;
        vdev.has_physical_connectors = false;
        vdev.gpu_id = 0U;
        assert((kms_get_head_features_locked(&vdev, 0U) & NV_RS_KMS_HEAD_FEAT_COLOR_MGMT) != 0U);
        vdev.gpu_id = 0x100U;
        vdev.is_placeholder = true;
        assert((kms_get_head_features_locked(&vdev, 0U) & NV_RS_KMS_HEAD_FEAT_COLOR_MGMT) != 0U);
        vdev.is_placeholder = false;
        assert((kms_get_head_features_locked(&vdev, 0U) & NV_RS_KMS_HEAD_FEAT_COLOR_MGMT) == 0U);
    }

    /* PRRT_kwDOV-kH5s7E1M8Y + PRRT_kwDOV-kH5s7E14Ri + PRRT_kwDOV-kH5s7E2_1Z: on C97E, non-VIDMEM
     * with primary_dma_addr==0 and nonzero fb_offset MUST be rejected with -EINVAL before any
     * Core/Window kickoff (never scanning out host physical address fb_offset), whereas a >4 GiB
     * primary_dma_addr emits exact HI/LO ISO0 + sysmem aperture words before WIN_UPDATE/kickoff. */
    {
        struct nv_rs_kms_memory sys_no_dma = { .handle_id = 99, .is_vidmem = 0, .rm_ctxdma_handle = 0U };
        struct nv_rs_kms_head_commit bad_c9 = c;
        u32 ck0 = core_kickoff_calls, wk0 = win_kickoff_calls;
        dev.caps.window_channel_class = 0xc97eU;
        bad_c9.enable = 1; bad_c9.head = 0; bad_c9.dpy_id = 0x100U; bad_c9.sor_index = 0U;
        bad_c9.fb_modifier = 0ULL;
        bad_c9.primary_mem = &sys_no_dma; bad_c9.primary_dma_addr = 0ULL; bad_c9.fb_offset = 0x1000U;
        assert(kms_commit_head(&dev, &bad_c9) == -EINVAL &&
               bad_c9.out_applied == 0U && bad_c9.out_scanout_applied == 0U &&
               core_kickoff_calls == ck0 && win_kickoff_calls == wk0);
        win_log_n = 0;
        bad_c9.primary_dma_addr = 0x180000000ULL;
        assert(kms_commit_head(&dev, &bad_c9) == 0 &&
               bad_c9.out_scanout_applied == 1U && win_kickoff_calls == wk0 + 1U);
        {
            int i_hi = log_find(win_log, win_log_n, NVDISP_WIN_SET_SURF_HI_ISO0, 0x00000001U);
            int i_lo = log_find(win_log, win_log_n, NVDISP_WIN_SET_SURF_LO_ISO0, 0x8000100dU);
            int i_upd = log_find(win_log, win_log_n, NVDISP_WIN_UPDATE, 0x1U);
            int i_kick = log_find_off(win_log, win_log_n, 0xffff0001U);
            assert(i_hi >= 0 && i_lo >= 0 && i_upd > i_hi && i_upd > i_lo && i_kick > i_upd);
        }
        bad_c9.enable = 0;
        assert(kms_commit_head(&dev, &bad_c9) == 0);
        dev.caps.window_channel_class = 0xc67eU;
    }

    /* PRRT_kwDOV-kH5s7E1M89 + PRRT_kwDOV-kH5s7E14Rm: submitted tearing flip whose VRR teardown
     * fails (-EIO) MUST still run the deferred Window idle wait (matching the submitted Window
     * kickoff ctrl+put, with commit_lock dropped) and return -ETIMEDOUT if that wait times out. */
    {
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        c.tearing = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
        aux_inject_mode = 5; /* Fail VRR teardown AUX write -> teardown_failed (-EIO) */
        g_dev_for_lock_check = &dev;
        pb_wait_idle_fail_matching_win = true;
        pb_wait_idle_matched_win_unlocked = false;
        c.vrr_enabled = 0; c.vrr_min_hz = 0; c.tearing = 1;
        assert(kms_commit_head(&dev, &c) == -ETIMEDOUT && c.out_scanout_applied == 1U);
        assert(pb_wait_idle_matched_win_unlocked && dev.commit_lock == 0);
        aux_inject_mode = 0;
        pb_wait_idle_fail_matching_win = false;
        g_dev_for_lock_check = NULL;
        c.tearing = 0; c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);
    }

    /* PRRT_kwDOV-kH5s7FR2Pi + PRRT_kwDOV-kH5s7FS09W + PRRT_kwDOV-kH5s7FS09H + PRRT_kwDOV-kH5s7FS09A:
     * abandoning a pending switch (hw_switch_pending) to display B (0x200U) when rebinding to a
     * distinct single-bit display C (0x400U) MUST preserve B's power-off intent across both
     * confirmed detach and submitted-but-timed-out detach, honor production DPMS-on cancellation
     * before and after detach timeout, preserve same-display reclamation, avoid requeuing retired
     * power-off when outgoing VRR RM teardown fails, and retain power-off across cross-head timeout. */
    {
        /* Subcase A: confirmed detach on rebind to C (0x400U) powers off B (even with no pre-existing record). */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_detach_power_off_pending &&
               dev.heads[0].hw_dpy_id == 0x200U && kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
        pb_wait_idle_ok = true;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x400U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x400U);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase B: submitted-but-timed-out detach on rebind to C carries hw_detach_power_off_pending
         * so the subsequent rebind retry still powers off B! */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending);
        pb_wait_idle_ok = true;
        pb_wait_idle_calls = 0;
        pb_wait_idle_fail_on_call = 2; /* Pre-detach wait succeeds, detach wait times out */
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x400U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && !dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_fail_on_call = 0;
        assert(monitor_power_off_calls == pwroff_before);
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active && dev.heads[0].hw_dpy_id == 0x400U);
        assert(monitor_power_off_calls == pwroff_before + 1 && monitor_power_off_last_dpy == 0x200U);
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase C1 (PRRT_kwDOV-kH5s7FS09W): production DPMS-on BEFORE detach timeout clears
         * hw_detach_power_off_pending while keeping hw_switch_pending; subsequent detach timeout
         * carries a cleared power-off flag, and retry commits C with ZERO power-off attempts! */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_ok = true;
        test_dpms_on_prod(&dev, 0x200U);
        assert(dev.heads[0].hw_switch_pending && !dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_calls = 0;
        pb_wait_idle_fail_on_call = 2;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x400U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && !dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_detach_pending && !dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_fail_on_call = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_dpy_id == 0x400U);
        assert(monitor_power_off_calls == pwroff_before);
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase C2 (PRRT_kwDOV-kH5s7FS09W): production DPMS-on AFTER detach timeout clears
         * hw_detach_power_off_pending while leaving hw_detach_pending set; retry commits C with
         * ZERO power-off attempts! */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending);
        pb_wait_idle_ok = true;
        pb_wait_idle_calls = 0;
        pb_wait_idle_fail_on_call = 2;
        c.enable = 1; c.head = 0; c.dpy_id = 0x400U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_detach_pending &&
               dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_fail_on_call = 0;
        test_dpms_on_prod(&dev, 0x200U);
        assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_detach_power_off_pending);
        pwroff_before = monitor_power_off_calls;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_dpy_id == 0x400U);
        assert(monitor_power_off_calls == pwroff_before);
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase D: same-display reclamation to B activates B with ZERO power-off attempts. */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending);
        pb_wait_idle_ok = true;
        pwroff_before = monitor_power_off_calls;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active &&
               dev.heads[0].hw_dpy_id == 0x200U && !dev.heads[0].hw_switch_pending);
        assert(monitor_power_off_calls == pwroff_before);
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase E (PRRT_kwDOV-kH5s7FS09H): when a switch-pending VRR display B has its power-off
         * retired (replacement sink reconnected under same dpy_id) and B's RM VRR teardown fails
         * on rebind to C, the retry slot MUST keep RM teardown retryable WITHOUT requeuing retired
         * power-off or clearing vrr_power_off_retired_mask! */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_ok = true;
        /* Drain outgoing A (0x100U) first so head 0's retry slot holds ONLY B (0x200U). */
        assert(kms_vrr_drain_slot(&dev, kms_vrr_find_pending_cleanup(&dev, 0x100U), false));
        dev.vrr_power_off_retired_mask |= 0x200U;
        dev.vrr_aux_retired_mask |= 0x200U;
        rm_pstate_fail_mode = 3;
        pwroff_before = monitor_power_off_calls;
        c.enable = 1; c.head = 0; c.dpy_id = 0x400U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_dpy_id == 0x400U);
        rm_pstate_fail_mode = 0;
        {
            struct nv_rs_kms_vrr_cleanup *vslot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
            assert(vslot && vslot->vrr_pending && vslot->vrr_steps == KMS_VRR_STEP_RM &&
                   !vslot->power_off_pending);
            assert((dev.vrr_power_off_retired_mask & 0x200U) != 0U);
            assert(monitor_power_off_calls == pwroff_before);
        }
        /* When RM recovers, draining head 0 sends exactly one RM P-state disable for B (0x200U)
         * and finishes B's RM VRR teardown with ZERO power-off attempts (PRRT_kwDOV-kH5s7FTVMw)! */
        {
            u32 pstate_off_before = rm_pstate_off;
            u32 attempts_before_e = monitor_power_off_attempts;
            rm_last_pstate_off_dpy = 0U;
            assert(kms_vrr_drain_head_cleanups(&dev, 0U, 0x400U));
            assert(rm_pstate_off == pstate_off_before + 1U && rm_last_pstate_off_dpy == 0x200U);
            assert(kms_vrr_find_pending_cleanup(&dev, 0x200U) == NULL);
            assert(monitor_power_off_attempts == attempts_before_e);
        }
        dev.vrr_power_off_retired_mask &= ~0x200U;
        dev.vrr_aux_retired_mask &= ~0x200U;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase F (PRRT_kwDOV-kH5s7FS09A + PRRT_kwDOV-kH5s7FTVM4): cross-head takeover of B
         * whose quiesce detach of head 0 times out MUST defer power-off (zero attempts on timeout)
         * and retain head 0's hw_detach_power_off_pending so rebind sends exactly one OFF for B! */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_detach_power_off_pending);
        {
            u32 attempts_before_f = monitor_power_off_attempts;
            /* Head 1 tries to take over B while detach wait_idle times out -> retains power-off, zero attempts! */
            c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
            assert(kms_commit_head(&dev, &c) == -EBUSY && !dev.heads[0].hw_switch_pending &&
                   dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending);
            assert(monitor_power_off_attempts == attempts_before_f);
            pb_wait_idle_ok = true;
            /* If Head 0 then rebinds to C (Head 1 never took over B), B gets exactly one OFF attempt! */
            c.enable = 1; c.head = 0; c.dpy_id = 0x400U; c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
            assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_dpy_id == 0x400U);
            assert(monitor_power_off_attempts == attempts_before_f + 1U &&
                   monitor_power_off_attempt_last_dpy == 0x200U);
        }
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase G (PRRT_kwDOV-kH5s7FTVMa + PRRT_kwDOV-kH5s7FTVMi): cross-head quiesce of a
         * switch-pending head whose power-off was retired MUST NOT copy OFF into dsc_pending_power_off_mask,
         * and kms_vrr_record_pending_cleanup_steps_mode(fresh_power_off=false) MUST preserve
         * vrr_power_off_retired_mask when carrying inherited OFF! */
        dev.core_put = 0; dev.win_put[0] = 0; dev.win_put[1] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_switch_pending &&
               dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_ok = true;
        /* Drain outgoing A (0x100U) first so head 0's retry slot holds ONLY B (0x200U). */
        assert(kms_vrr_drain_slot(&dev, kms_vrr_find_pending_cleanup(&dev, 0x100U), false));
        dev.heads[0].hw_dsc_enabled = true;
        dev.vrr_power_off_retired_mask |= 0x200U;
        {
            u32 attempts_before_dsc_g = monitor_power_off_attempts;
            dp_train_fail = true;
            c.enable = 1; c.head = 1; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
            assert(kms_commit_head(&dev, &c) == -EIO);
            dp_train_fail = false;
            assert((dev.dsc_pending_power_off_mask & 0x200U) == 0U);
            assert(monitor_power_off_attempts == attempts_before_dsc_g);
            dev.dsc_teardown_sink_mask &= ~0x200U;
            dev.dsc_teardown_fec_mask &= ~0x200U;
            dev.dsc_teardown_fec_ready_mask &= ~0x200U;
        }
        /* Verify inherited carry via kms_vrr_record_pending_cleanup_steps_mode(fresh=false)
         * preserves concurrent vrr_power_off_retired_mask while keeping RM teardown retryable! */
        dev.vrr_power_off_retired_mask |= 0x200U;
        assert(kms_vrr_record_pending_cleanup_steps_mode(
            &dev, 0x200U, 0x10U, &c.mode, true, false, 0U, KMS_VRR_STEP_RM));
        assert((dev.vrr_power_off_retired_mask & 0x200U) != 0U);
        {
            u32 attempts_before_g = monitor_power_off_attempts;
            u32 pstate_off_before_g = rm_pstate_off;
            assert(kms_vrr_drain_head_cleanups(&dev, 0U, 0U));
            assert(rm_pstate_off == pstate_off_before_g + 1U);
            assert(monitor_power_off_attempts == attempts_before_g);
        }
        dev.vrr_power_off_retired_mask &= ~0x200U;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase H (PRRT_kwDOV-kH5s7FWdEH): combined FB + CTM commit MUST apply the new CTM
         * in the SAME Window UPDATE as the new framebuffer, and when Window OR Core lacks room
         * MUST return -EBUSY without submitting the new framebuffer or mutating color state! */
        dev.core_put = 0; dev.win_put[0] = 0; mock_core_get = 0U;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        c.color = NULL; c.fb_offset = 0x1000U;
        assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_active);
        {
            struct nv_rs_kms_color_state ctm_req;
            u32 prev_c00 = (u32)dev.heads[0].color_ctm_csc[0][0];
            u32 saved_core, saved_win;

            memset(&ctm_req, 0, sizeof(ctm_req));
            ctm_req.head = 0U;
            ctm_req.ctm_enabled = 1U;
            ctm_req.ctm_csc[0][0] = 0x0c000;
            ctm_req.ctm_csc[1][1] = 0x08000;
            ctm_req.ctm_csc[2][2] = 0x04000;
            c.color = &ctm_req;
            c.fb_offset = 0x2000U;

            /* 1. Busy Window ring -> -EBUSY, zero Core/Window writes, old CTM preserved. */
            saved_core = dev.core_put; saved_win = dev.win_put[0];
            core_log_n = win_log_n = 0;
            pb_win_room_fail = true;
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            assert(c.out_applied == 0 && c.out_scanout_applied == 0 && c.out_color_applied == 0);
            assert(dev.core_put == saved_core && dev.win_put[0] == saved_win);
            assert(core_log_n == 0 && win_log_n == 0);
            assert((u32)dev.heads[0].color_ctm_csc[0][0] == prev_c00);
            pb_win_room_fail = false;

            /* 2. Busy Core ring -> -EBUSY, zero Core/Window writes, old CTM preserved. */
            dev.core_put = 4000U; mock_core_get = 16U;
            saved_core = dev.core_put; saved_win = dev.win_put[0];
            core_log_n = win_log_n = 0;
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            assert(c.out_applied == 0 && c.out_scanout_applied == 0 && c.out_color_applied == 0);
            assert(dev.core_put == saved_core && dev.win_put[0] == saved_win);
            assert(core_log_n == 0 && win_log_n == 0);
            assert((u32)dev.heads[0].color_ctm_csc[0][0] == prev_c00);
            dev.core_put = 0U; mock_core_get = 0U;

            /* 3. Room available -> single Window UPDATE(1) carries BOTH new FB (0x2000 >> 8)
             * and all 12 CSC11 coefficients in effect at UPDATE, followed by one Window kickoff! */
            core_log_n = win_log_n = 0;
            {
                u32 kick_before = win_kickoff_calls;
                assert(kms_commit_head(&dev, &c) == 0);
                assert(c.out_applied == 1 && c.out_scanout_applied == 1 && c.out_color_applied == 1);
                assert(dev.heads[0].color_ctm_en && dev.heads[0].color_ctm_csc[0][0] == 0x0c000);
                assert(win_kickoff_calls == kick_before + 1U);
                int idx_upd = -1, idx_kick = -1;
                u32 upd_cnt = 0U, kick_cnt = 0U;
                bool saw_off = false, saw_ctrl = false;
                u32 last_off = 0U, last_ctrl = 0U;
                bool saw_coeff[12] = { false };
                u32 last_coeff[12] = { 0U };
                static const u32 want_coeff[12] = {
                    0x0c000U, 0U, 0U, 0U,
                    0U, 0x08000U, 0U, 0U,
                    0U, 0U, 0x04000U, 0U,
                };
                for (u32 ui = 0; ui < win_log_n; ui++) {
                    if (win_log[ui].off == NVDISP_WIN_UPDATE) {
                        assert(win_log[ui].val == 1U);
                        idx_upd = (int)ui;
                        upd_cnt++;
                    }
                    if (win_log[ui].off == 0xffff0001U) {
                        idx_kick = (int)ui;
                        kick_cnt++;
                    }
                    if (idx_upd < 0) {
                        if (win_log[ui].off == NVDISP_WIN_SET_OFFSET_ISO0) {
                            saw_off = true;
                            last_off = win_log[ui].val;
                        }
                        if (win_log[ui].off == NVDISP_WIN_SET_CSC11_CONTROL) {
                            saw_ctrl = true;
                            last_ctrl = win_log[ui].val;
                        }
                        if (win_log[ui].off >= NVDISP_WIN_SET_CSC11_COEFF_C00 &&
                            win_log[ui].off < NVDISP_WIN_SET_CSC11_COEFF_C00 + 48U &&
                            ((win_log[ui].off - NVDISP_WIN_SET_CSC11_COEFF_C00) & 3U) == 0U) {
                            u32 ci = (win_log[ui].off - NVDISP_WIN_SET_CSC11_COEFF_C00) >> 2;
                            saw_coeff[ci] = true;
                            last_coeff[ci] = win_log[ui].val;
                        }
                    }
                }
                assert(upd_cnt == 1U && kick_cnt == 1U && idx_upd >= 0 && idx_kick > idx_upd);
                assert(saw_off && last_off == (0x2000U >> 8));
                assert(saw_ctrl && last_ctrl == 1U);
                for (u32 ci = 0; ci < 12U; ci++)
                    assert(saw_coeff[ci] && last_coeff[ci] == want_coeff[ci]);
            }
            c.color = NULL;
            c.fb_offset = 0U;
        }
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == 0);

        /* Subcase I (PRRT_kwDOV-kH5s7FWdED): timed-out detach whose monitor OFF was retired
         * after disconnect+reconnect MUST NOT replay OFF on disable retry (nor mark inherited OFF
         * as fresh when recording a pending VRR cleanup slot)! */
        dev.core_put = 0; dev.win_put[0] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        dev.dsc_disconnected_mask = 0U;
        dev.vrr_power_off_retired_mask = 0U;
        dev.dsc_pending_power_off_mask = 0U;
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY &&
               dev.heads[0].hw_detach_pending && dev.heads[0].hw_detach_power_off_pending);
        /* Disconnect+reconnect retires the stale OFF while dsc_disconnected_mask is now clear. */
        dev.vrr_power_off_retired_mask |= 0x100U;
        pb_wait_idle_ok = true;
        {
            u32 attempts_before_i = monitor_power_off_attempts;
            u32 pstate_off_before_i = rm_pstate_off;
            /* Retry disable while RM VRR teardown fails -> records cleanup slot WITHOUT clearing
             * vrr_power_off_retired_mask and WITHOUT sending OFF! */
            rm_pstate_fail_mode = 3;
            assert(kms_commit_head(&dev, &c) == -EIO);
            rm_pstate_fail_mode = 0;
            assert((dev.vrr_power_off_retired_mask & 0x100U) != 0U);
            assert(monitor_power_off_attempts == attempts_before_i);
            /* Draining the recorded cleanup finishes RM VRR teardown with ZERO monitor OFF! */
            assert(kms_vrr_drain_head_cleanups(&dev, 0U, 0U));
            assert(rm_pstate_off == pstate_off_before_i + 1U);
            assert(monitor_power_off_attempts == attempts_before_i);
        }
        dev.vrr_power_off_retired_mask &= ~0x100U;

        /* Contrast: without disconnect (vrr_power_off_retired_mask == 0), retry disable DOES
         * send the deferred monitor OFF! */
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.enable = 0; c.head = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY && dev.heads[0].hw_detach_pending);
        pb_wait_idle_ok = true;
        {
            u32 attempts_before_i2 = monitor_power_off_attempts;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(monitor_power_off_attempts == attempts_before_i2 + 1U &&
                   monitor_power_off_attempt_last_dpy == 0x100U);
        }

        /* Subcase J (PRRT_kwDOV-kH5s7FXjba + PRRT_kwDOV-kH5s7FYGVi): timed-out first VRR enable
         * (DP MSA-ignore write or RM VRR_DISPLAY_INFO add returning 0x65) records pending cleanup
         * including KMS_VRR_STEP_AUX so recovery clears sink DPCD 0x107 bit 7 (preserving other
         * bits) and removes any unconfirmed RM display registration. */
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        dev.core_put = 0; dev.win_put[0] = 0;
        dpcd_107_dpy1 = 0x15U;
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        aux_inject_mode = 9; /* DPCD 0x107 write applies in sink then times out (0x65) */
        assert(kms_commit_head(&dev, &c) == -EIO);
        aux_inject_mode = 0;
        {
            struct nv_rs_kms_vrr_cleanup *s = kms_vrr_find_pending_cleanup(&dev, 0x100U);
            assert(dpcd_107_dpy1 == 0x95U);
            assert(s != NULL && s->vrr_pending && ((s->vrr_steps & KMS_VRR_STEP_AUX) != 0U));
            assert(kms_vrr_drain_head_cleanups(&dev, 0U, 0U));
            assert(dpcd_107_dpy1 == 0x15U);
            assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        }
        dpcd_107_dpy1 = 0x25U;
        rm_vrr_info_add_rc = 0x65;
        assert(kms_commit_head(&dev, &c) == -EIO);
        rm_vrr_info_add_rc = 0;
        {
            struct nv_rs_kms_vrr_cleanup *s = kms_vrr_find_pending_cleanup(&dev, 0x100U);
            u32 rem_before = rm_vrr_info_rem;
            assert(s != NULL && s->vrr_pending);
            assert(kms_vrr_drain_head_cleanups(&dev, 0U, 0U));
            assert(rm_vrr_info_rem == rem_before + 1U && rm_last_vrr_rem_dpy == 0x100U);
            assert(dpcd_107_dpy1 == 0x25U);
            assert(kms_vrr_find_pending_cleanup(&dev, 0x100U) == NULL);
        }

        /* Subcase K (PRRT_kwDOV-kH5s7FXjbb): explicit DPMS-on after a timed-out switch clears
         * saved OFF intent while leaving hw_switch_pending set; next disable must NOT send OFF. */
        dev.core_put = 0; dev.win_put[0] = 0;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
        assert(kms_commit_head(&dev, &c) == 0);
        pb_wait_idle_ok = false;
        c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == -EBUSY &&
               dev.heads[0].hw_switch_pending && dev.heads[0].hw_detach_power_off_pending);
        kms_vrr_cancel_pending_power_off(&dev, 0x200U);
        assert(dev.heads[0].hw_switch_pending && !dev.heads[0].hw_detach_power_off_pending);
        pb_wait_idle_ok = true;
        {
            u32 attempts_before_k = monitor_power_off_attempts;
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(monitor_power_off_attempts == attempts_before_k);
        }

        /* Subcase L (PRRT_kwDOV-kH5s7FXjbc Major): disabling head 0 on 0x200U while head 1 has
         * a pending VRR switch on 0x200U (owner == 1) records ONLY power-off (vrr_pending == false)
         * and sends ZERO VRR teardown commands! */
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));
        dev.core_put = 0; dev.win_put[0] = 0;
        c.enable = 1; c.head = 0; c.dpy_id = 0x200U; c.sor_index = 1U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
        assert(kms_commit_head(&dev, &c) == 0);
        dev.heads[1].hw_dpy_id = 0x200U;
        dev.heads[1].hw_switch_pending = true;
        dev.heads[1].hw_vrr_dirty = true;
        {
            u32 pstate_off_before_l = rm_pstate_off;
            u32 info_rem_before_l = rm_vrr_info_rem;
            u32 attempts_before_l = monitor_power_off_attempts;
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(rm_pstate_off == pstate_off_before_l &&
                   rm_vrr_info_rem == info_rem_before_l &&
                   monitor_power_off_attempts == attempts_before_l);
            struct nv_rs_kms_vrr_cleanup *s = kms_vrr_find_pending_cleanup(&dev, 0x200U);
            assert(s != NULL && s->power_off_pending && !s->vrr_pending);
        }
        dev.heads[1].hw_dpy_id = 0U;
        dev.heads[1].hw_switch_pending = false;
        dev.heads[1].hw_vrr_dirty = false;
        memset(dev.vrr_pending_cleanups, 0, sizeof(dev.vrr_pending_cleanups));

        /* Subcase M (PRRT_kwDOV-kH5s7FXjbj): modeset with color + VRR where VRR setup fails
         * must NOT overwrite previously staged head color fields! */
        {
            struct nv_rs_kms_color_state bad_col;
            s32 prev_c00_m = dev.heads[0].color_ctm_csc[0][0];
            memset(&bad_col, 0, sizeof(bad_col));
            bad_col.head = 0U;
            bad_col.ctm_enabled = 1U;
            bad_col.ctm_csc[0][0] = 0x18000;
            bad_col.ctm_csc[1][1] = 0x10000;
            bad_col.ctm_csc[2][2] = 0x10000;
            c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 0U;
            c.vrr_enabled = 1; c.vrr_min_hz = 48;
            c.color = &bad_col;
            aux_inject_mode = 5; /* DP ignore_msa write NACK -> VRR setup returns -EIO */
            assert(kms_commit_head(&dev, &c) == -EIO);
            aux_inject_mode = 0;
            assert(dev.heads[0].color_ctm_csc[0][0] == prev_c00_m);
            c.color = NULL;
        }

        /* Subcase N (PRRT_kwDOV-kH5s7GW0vA + PRRT_kwDOV-kH5s7GW0vD): CA7D boot handover
         * detach submission reporting (out_applied vs out_scanout_applied) AND restored
         * firmware route tracking (detaching the restored SOR before rebinding the head to
         * another display while keeping idle-only checks for actually submitted detaches). */
        {
            u32 saved_core_class = dev.caps.core_channel_class;
            u32 saved_win_class = dev.caps.window_channel_class;
            u32 sor2_off = NVDISP_CORE_SOR_SET_CTRL_BASE + 2U * 0x20U;
            u32 win0_off = NVDISP_CORE_WIN_SET_CTRL_BASE;
            u32 dpy0_off = NVDISP_CORE_HEAD_BASE + NVDISP_HEAD_SET_DISPLAY_ID0;
            u32 boot_sor_val = (NVDISP_SOR_PROTO_DP_A << 8) | 1U;
            u32 boot_win_val = 0U;
            u32 boot_dpy_val = 0x100U;
            u32 ko_before;

            /* Clean head 0 and arm a synthetic CA7D firmware DP route on head 0 / SOR 2 / dpy 0x100. */
            c.enable = 0; c.head = 0; c.vrr_enabled = 0; c.vrr_min_hz = 0; c.color = NULL;
            assert(kms_commit_head(&dev, &c) == 0);
            free(dev.heads[0].lut_shadow);
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            dev.heads[0].head = 0U;
            dev.caps.core_channel_class = 0xca7dU;
            dev.caps.window_channel_class = 0xc97eU;
            dev.ca_boot_dpy = 0x100U;
            dev.ca_boot_head = 0U;
            dev.ca_boot_sor = 2U;
            dev.dp_manual_enabled = false;
            ca_multi = false;
            dev.core_put = 0U; dev.win_put[0] = 0U;
            memcpy(bar0_mem + sor2_off, &boot_sor_val, 4);
            memcpy(bar0_mem + win0_off, &boot_win_val, 4);
            memcpy(bar0_mem + dpy0_off, &boot_dpy_val, 4);

            /* N1a (PRRT_kwDOV-kH5s7GW0vA): Core receives first boot-DP detach but does NOT reach
             * idle -> -EBUSY with out_applied=1 (submission), out_scanout_applied=0 (unconfirmed),
             * hw_detach_pending=true, hw_boot_route_restored=false! */
            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            pb_wait_idle_ok = false;
            c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.connector_type = NV_RS_KMS_CONN_DP;
            c.sor_index = 2U; c.vrr_enabled = 0; c.vrr_min_hz = 0;
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            assert(c.out_applied == 1U && c.out_scanout_applied == 0U);
            assert(core_kickoff_calls == ko_before + 1U);
            assert(log_has(core_log, core_log_n, sor2_off, 0U));
            assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_boot_route_restored &&
                   dev.heads[0].hw_dpy_id == 0x100U);

            /* N1a-busy: While the submitted detach is still busy (pb_wait_idle_ok=false),
             * retrying for display 0x200U must return -EBUSY on the idle check without
             * submitting a duplicate detach kickoff. */
            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            c.dpy_id = 0x200U; c.sor_index = 1U;
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            assert(c.out_applied == 0U && c.out_scanout_applied == 0U);
            assert(core_kickoff_calls == ko_before);
            assert(dev.heads[0].hw_detach_pending && !dev.heads[0].hw_boot_route_restored);

            /* N1b (PRRT_kwDOV-kH5s7GW0vD idle-only preservation): When Core reaches idle after
             * that actually submitted detach, switching to display 0x200U keeps the idle-only
             * check (NO second SOR[2]=0 detach submitted, only the single 0x200U modeset kickoff)! */
            pb_wait_idle_ok = true;
            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            c.dpy_id = 0x200U; c.sor_index = 1U;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(c.out_applied == 1U && c.out_scanout_applied == 1U);
            assert(core_kickoff_calls == ko_before + 1U);
            assert(!log_has(core_log, core_log_n, sor2_off, 0U));
            assert(dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending &&
                   !dev.heads[0].hw_boot_route_restored && dev.heads[0].hw_dpy_id == 0x200U);

            /* N2 (PRRT_kwDOV-kH5s7GW0vD): Fresh CA7D boot handover -> detach succeeds -> DP link
             * training fails -> ca_restore_boot() restores SOR[2] and marks hw_boot_route_restored=true
             * (NOT hw_detach_pending). */
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == 0);
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            dev.heads[0].head = 0U;
            dev.core_put = 0U; dev.win_put[0] = 0U;
            memcpy(bar0_mem + sor2_off, &boot_sor_val, 4);
            memcpy(bar0_mem + win0_off, &boot_win_val, 4);
            memcpy(bar0_mem + dpy0_off, &boot_dpy_val, 4);

            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            dp_train_fail = true;
            c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 2U;
            assert(kms_commit_head(&dev, &c) == -EIO);
            dp_train_fail = false;
            assert(c.out_applied == 1U && c.out_scanout_applied == 0U);
            assert(core_kickoff_calls == ko_before + 2U); /* detach + ca_restore_boot */
            assert(log_has(core_log, core_log_n, sor2_off, boot_sor_val));
            assert(!dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending &&
                   dev.heads[0].hw_boot_route_restored &&
                   dev.heads[0].hw_dpy_id == 0x100U && dev.heads[0].hw_sor == 2U);

            /* N2a: Modeset to different display 0x200U while Core is still busy finishing restore
             * -> -EBUSY with out_applied=0, out_scanout_applied=0, preserving hw_boot_route_restored. */
            pb_wait_idle_ok = false;
            ko_before = core_kickoff_calls;
            c.dpy_id = 0x200U; c.sor_index = 1U;
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            assert(c.out_applied == 0U && c.out_scanout_applied == 0U && core_kickoff_calls == ko_before);
            assert(dev.heads[0].hw_boot_route_restored && !dev.heads[0].hw_detach_pending &&
                   dev.heads[0].hw_dpy_id == 0x100U);

            /* N2b: Core idle, but pre-submit Core room fails -> -EBUSY with out_applied=0,
             * preserving hw_boot_route_restored and old route identity. */
            pb_wait_idle_ok = true;
            pb_core_room_fail = true;
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            pb_core_room_fail = false;
            assert(c.out_applied == 0U && c.out_scanout_applied == 0U && core_kickoff_calls == ko_before);
            assert(dev.heads[0].hw_boot_route_restored && !dev.heads[0].hw_detach_pending &&
                   dev.heads[0].hw_dpy_id == 0x100U);

            /* N2c: Core idle, detach IS submitted (SOR[2]=0) but detach idle wait times out ->
             * -EBUSY with out_applied=1, out_scanout_applied=0, converting hw_boot_route_restored
             * -> hw_detach_pending; retry then uses idle-only check without a second detach! */
            core_log_n = 0U;
            pb_wait_idle_calls = 0;
            pb_wait_idle_fail_on_call = 2; /* Call 1: pre-detach idle OK; Call 2: detach idle times out */
            assert(kms_commit_head(&dev, &c) == -EBUSY);
            pb_wait_idle_fail_on_call = 0;
            assert(c.out_applied == 1U && c.out_scanout_applied == 0U);
            assert(core_kickoff_calls == ko_before + 1U);
            assert(log_has(core_log, core_log_n, sor2_off, 0U));
            assert(!dev.heads[0].hw_boot_route_restored && dev.heads[0].hw_detach_pending &&
                   dev.heads[0].hw_dpy_id == 0x100U);
            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(c.out_applied == 1U && c.out_scanout_applied == 1U);
            assert(core_kickoff_calls == ko_before + 1U);
            assert(!log_has(core_log, core_log_n, sor2_off, 0U));
            assert(dev.heads[0].hw_active && !dev.heads[0].hw_detach_pending &&
                   !dev.heads[0].hw_boot_route_restored && dev.heads[0].hw_dpy_id == 0x200U);

            /* N3 (PRRT_kwDOV-kH5s7GW0vD main flow): Restored firmware route -> Core idle ->
             * immediate modeset to different display 0x200U MUST submit and confirm SOR[2]=0
             * detach BEFORE programming 0x200U! */
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == 0);
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            dev.heads[0].head = 0U;
            dev.core_put = 0U; dev.win_put[0] = 0U;
            memcpy(bar0_mem + sor2_off, &boot_sor_val, 4);
            memcpy(bar0_mem + win0_off, &boot_win_val, 4);
            memcpy(bar0_mem + dpy0_off, &boot_dpy_val, 4);
            dp_train_fail = true;
            c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 2U;
            assert(kms_commit_head(&dev, &c) == -EIO && dev.heads[0].hw_boot_route_restored);
            dp_train_fail = false;
            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            c.dpy_id = 0x200U; c.sor_index = 1U;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(c.out_applied == 1U && c.out_scanout_applied == 1U);
            assert(core_kickoff_calls == ko_before + 2U); /* detach SOR[2] + modeset 0x200U */
            {
                int detach_idx = log_find(core_log, core_log_n, sor2_off, 0U);
                int new_dpy_idx = log_find(core_log, core_log_n, dpy0_off, 0x200U);
                assert(detach_idx >= 0 && new_dpy_idx > detach_idx);
            }
            assert(dev.heads[0].hw_active && !dev.heads[0].hw_boot_route_restored &&
                   !dev.heads[0].hw_detach_pending && dev.heads[0].hw_dpy_id == 0x200U);

            /* N4: Restored firmware route -> modeset to SAME display 0x100U detaches restored
             * SOR[2] via kms_hw_quiesce_heads_for_enable before programming 0x100U. */
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == 0);
            memset(&dev.heads[0], 0, sizeof(dev.heads[0]));
            dev.heads[0].head = 0U;
            dev.core_put = 0U; dev.win_put[0] = 0U;
            memcpy(bar0_mem + sor2_off, &boot_sor_val, 4);
            memcpy(bar0_mem + win0_off, &boot_win_val, 4);
            memcpy(bar0_mem + dpy0_off, &boot_dpy_val, 4);
            dp_train_fail = true;
            c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.sor_index = 2U;
            assert(kms_commit_head(&dev, &c) == -EIO && dev.heads[0].hw_boot_route_restored);
            dp_train_fail = false;
            core_log_n = 0U;
            ko_before = core_kickoff_calls;
            assert(kms_commit_head(&dev, &c) == 0);
            assert(c.out_applied == 1U && c.out_scanout_applied == 1U);
            assert(core_kickoff_calls == ko_before + 2U); /* detach SOR[2] + modeset 0x100U */
            {
                int detach_idx = log_find(core_log, core_log_n, sor2_off, 0U);
                int new_dpy_idx = log_find(core_log, core_log_n, dpy0_off, 0x100U);
                assert(detach_idx >= 0 && new_dpy_idx > detach_idx);
            }
            assert(dev.heads[0].hw_active && !dev.heads[0].hw_boot_route_restored &&
                   !dev.heads[0].hw_detach_pending && dev.heads[0].hw_dpy_id == 0x100U);

            /* Restore Ada device state for clean exit. */
            c.enable = 0; c.head = 0;
            assert(kms_commit_head(&dev, &c) == 0);
            dev.ca_boot_dpy = 0U;
            dev.caps.core_channel_class = saved_core_class;
            dev.caps.window_channel_class = saved_win_class;
        }
    }

    free(dev.heads[0].lut_shadow);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_color_vrr_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_close_retains_lut_backing_on_failed_root_free(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static bool kms_gpu_close_in_progress("),
                extract_function(source, "static void kms_free_vrr_park_slots("),
                extract_function(source, "static bool kms_vrr_slot_in_use("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_find_pending_cleanup("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_alloc_cleanup_slot("),
                extract_function(source, "static u32 kms_vrr_count_free_cleanup_slots("),
                extract_function(source, "static u32 kms_vrr_count_reserved_head_slots("),
                extract_function(source, "static void kms_vrr_clear_slot_keep_park("),
                extract_function(source, "static void kms_vrr_strip_retired_aux_slot("),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup_steps_mode(\n\tstruct nv_rs_kms_device *dev, u32 dpy_id, u32 sor_proto,\n\tconst struct nv_rs_kms_mode_timings *mode, bool power_off,\n\tbool fresh_power_off, u32 head, u8 vrr_steps)\n{"),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup_steps(\n\tstruct nv_rs_kms_device *dev, u32 dpy_id, u32 sor_proto,\n\tconst struct nv_rs_kms_mode_timings *mode, bool power_off,\n\tu32 head, u8 vrr_steps)\n{"),
                extract_function(source, "static bool kms_vrr_record_pending_power_off_mode(struct nv_rs_kms_device *dev,\n\t\t\t\t\t\t  u32 dpy_id, u32 head,\n\t\t\t\t\t\t  bool fresh_power_off)\n{"),
                extract_function(source, "static bool kms_vrr_record_pending_power_off(struct nv_rs_kms_device *dev,\n\t\t\t\t\t     u32 dpy_id, u32 head)\n{"),
                extract_function(source, "static void kms_retained_session_free_if_empty_locked("),
                extract_function(source, "static bool kms_vrr_retain_slot_locked("),
                extract_function(source, "static void kms_vrr_retain_pending_cleanups(struct nv_rs_kms_device *dev,\n\t\t\t\t\t    u32 exclude_mask)\n{"),
                extract_function(source, "static bool kms_vrr_adopt_slot_locked("),
                extract_function(source, "static void kms_vrr_adopt_retained_cleanups_locked("),
                extract_function(source, "static void kms_release_lut_vidmem_entry("),
                extract_function(source, "static bool kms_park_vram_slot("),
                extract_function(source, "static void kms_free_retained_luts("),
                extract_function(source, "static void kms_release_retained_luts_for_root("),
                extract_function(source, "static void kms_retained_session_release("),
                extract_function(source, "static void kms_release_retained_sessions_for_root("),
                extract_function(source, "static void kms_retire_retained_luts("),
                extract_function(source, "static void kms_retire_retained_sessions("),
                extract_function(source, "static bool kms_has_unquiesced_retained_session_locked("),
                extract_function(source, "static bool kms_head_needs_quiesce("),
                extract_function(source, "static int kms_open_device("),
                extract_function(source, "static void kms_close_device("),
            ]
        )
        ch_defines = "\n".join(
            line
            for line in source.splitlines()
            if line.startswith("#define NV_KMS_H_CORE_CH ")
            or line.startswith("#define NV_KMS_H_WIN_CH_BASE ")
            or line.startswith("#define NV_KMS_H_CURSOR_CH_BASE ")
        )
        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef _Atomic int atomic_t;
typedef _Atomic int64_t atomic64_t;
#define __iomem
#define __force
#define NV_RS_KMS_MAX_HEADS 2
#define NV_RS_KMS_MAX_CONNECTORS 16
#define NV_RS_KMS_MAX_RETAINED_VRR 32U
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_NVDISPLAY 0x80004U
#define NV_UDISP_NVDISP_CORE_BASE 0x680000ULL
#define U32_MAX (~0U)
#define U64_MAX (~0ULL)
#define GFP_KERNEL 0
#define atomic_set(p, v) (*(p) = (v))
#define atomic64_set(p, v) (*(p) = (v))
#define mutex_lock(m) pthread_mutex_lock(m)
#define mutex_unlock(m) pthread_mutex_unlock(m)
#define mutex_init(m) pthread_mutex_init((m), NULL)
#define spin_lock(l) pthread_mutex_lock(l)
#define spin_unlock(l) pthread_mutex_unlock(l)
#define spin_lock_init(l) pthread_mutex_init((l), NULL)
#define INIT_DELAYED_WORK(w, fn) ((void)(w), (void)(fn))
#define pr_warn(...) ((void)0)
#define pr_warn_ratelimited(...) ((void)0)
static inline void pr_info(const char *fmt, ...) { (void)fmt; }
"""
            + ch_defines
            + "\n"
            + r"""
#define NV_UDISP_CHANNEL_STRIDE 0x1000U
#define kfree free
#define kvfree free
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static void (*on_list_add_tail_hook)(struct list_head *n, struct list_head *h) = NULL;
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    if (on_list_add_tail_hook)
        on_list_add_tail_hook(n, h);
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del(struct list_head *e) { e->prev->next = e->next; e->next->prev = e->prev; }
static inline void list_del_init(struct list_head *e) { list_del(e); INIT_LIST_HEAD(e); }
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
        INIT_LIST_HEAD(list);
    }
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member), \
         n = container_of(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, __typeof__(*n), member))

struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; void *os_handle; };
struct nv_rs_modeset_parked_vram { u32 gpu_id; u32 h_client; u64 token; struct list_head link; };
struct nv_rs_kms_memory {
    u8 is_vidmem; u64 vram_token; void *kmap_addr;
    u64 bar1_phys; u64 bar1_cookie;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; struct nv_rs_modeset_parked_vram *vram_park; };
/* #1272 dynamic BAR1 hooks referenced by the extracted code. */
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
struct nv_rs_kms_gpu_caps {
    u32 gpu_id; u32 core_channel_class, window_channel_class, cursor_channel_class, disp_class;
    u8 display_present, max_heads, max_sors, max_windows;
    u8 generic_page_kind, page_kind_generation, sector_layout;
    u64 bar0_phys, bar0_size;
};
struct nv_rs_kms_mode_timings { u32 pixel_clock_khz; };
struct nv_rs_modeset_parked_vrr {
    u32 gpu_id, h_client, head, vrr_head, dpy_id, sor_proto;
    u8 vrr_pending, power_off_pending, has_vrr_head, vrr_steps;
    u32 dsc_sink_mask, dsc_fec_mask, dsc_fec_ready_mask, dsc_power_off_mask;
    struct nv_rs_kms_mode_timings mode;
    struct list_head link;
};
struct nv_rs_kms_vrr_cleanup {
    bool vrr_pending;
    bool power_off_pending;
    bool has_vrr_head;
    u8 vrr_steps;
    u32 vrr_head, head, dpy_id, sor_proto;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_modeset_parked_vrr *park;
};
struct nv_rs_kms_retained_vrr_cleanup {
    bool active;
    u32 gpu_id;
    struct nv_rs_kms_vrr_cleanup entry;
};
struct nv_rs_kms_device;
struct nv_rs_kms_head_state {
    struct nv_rs_kms_device *dev;
    u32 head;
    atomic_t vblank_enabled;
    atomic_t vblank_waiters_count;
    atomic64_t hw_vblank_seq;
    u32 vblank_seq;
    pthread_mutex_t vblank_work_lock;
    pthread_mutex_t vblank_deliver_lock;
    int vblank_irq_slot;
    struct list_head vblank_waiters;
    int vblank_work;
    struct nv_rs_modeset_dma_buf crc_notifier_buf;
    u32 crc_notifier_ctxdma;
    bool crc_notifier_ready;
    struct nv_rs_modeset_dma_buf lut_buf;
    struct nv_rs_kms_memory *lut_mem;
    void *lut_bar1_va;
    u64 lut_vram_token;
    struct nv_rs_modeset_parked_vram *lut_vram_park;
    bool lut_rm_retained;
    u8 *lut_shadow;
    u32 lut_ctxdma;
    bool lut_ready;
    bool hw_active;
    bool hw_detach_pending;
    bool hw_detach_power_off_pending;
    bool hw_switch_pending;
    bool hw_boot_route_restored;
    bool hw_dsc_enabled;
    bool hw_vrr_enabled;
    bool hw_vrr_dirty;
    u32 hw_dpy_id;
    u32 hw_pending_cleanup_dpy_mask;
    u32 hw_sor_proto;
    struct nv_rs_kms_mode_timings hw_mode;
};
struct nv_rs_modeset_parked_root;
struct nv_rs_kms_retained_session {
    struct list_head link;
    struct list_head retiring_link;
    bool retiring;
    bool root_confirmed;
    u64 seq;
    u32 gpu_id;
    u32 h_client;
    u32 unquiesced_sink_mask;
    u32 unquiesced_fec_mask;
    u32 unquiesced_fec_ready_mask;
    u32 unquiesced_power_off_mask;
    u32 quiesced_vrr_dpy_mask;
    u32 unquiesced_vrr_count;
    struct nv_rs_kms_vrr_cleanup unquiesced_vrr[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_modeset_parked_vrr *dsc_park;
    struct nv_rs_modeset_parked_root *root_park;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_mem_list;
};
struct nv_rs_modeset_parked_root {
    u32 gpu_id;
    u32 h_client;
    struct list_head link;
};
struct nv_rs_kms_retained_luts {
    struct list_head link;
    u32 gpu_id;
    u32 h_client;
    bool retiring;
    bool root_confirmed;
    u64 retire_gen;
    struct nv_rs_modeset_dma_buf bufs[NV_RS_KMS_MAX_HEADS];
    u64 vram_tokens[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_parked_vram *vram_parks[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_parked_root *root_park;
    struct list_head retained_vram_list;
};
struct nv_rs_kms_device {
    struct list_head link;
    struct list_head closing_link;
    u32 refcount, gpu_id, h_client, num_heads, core_put;
    bool is_placeholder;
    int hotplug_irq_slot;
    void *disp_bar0;
    void *disp_fe;
    bool rm_open, rm_disp_ready, hw_channels_ready, core_ch_ready;
    struct nv_rs_kms_gpu_caps caps;
    pthread_mutex_t conn_probe_lock;
    struct nv_rs_kms_retained_session *session_retention;
    struct nv_rs_kms_retained_luts *lut_retention;
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_disconnected_mask, vrr_aux_retired_mask, vrr_power_off_retired_mask;
    u32 dsc_pending_power_off_mask;
    struct nv_rs_modeset_parked_vrr *dsc_park;
    struct nv_rs_modeset_parked_root *root_park;
    struct nv_rs_kms_vrr_cleanup vrr_pending_cleanups[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf notify_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    bool cursor_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    struct list_head retained_vram_list;
    pthread_mutex_t retained_mem_lock;
    struct list_head retained_mem_list;
    int fb_slot_ida;
    pthread_mutex_t scanout_bind_lock;
    pthread_mutex_t commit_lock;
};
static inline void kms_release_retained_mem_list(struct list_head *list) { (void)list; }
static inline void ida_init(int *i) { *i = 0; }
static inline void ida_destroy(int *i) { *i = 0; }
static inline void mutex_destroy(pthread_mutex_t *m) { pthread_mutex_destroy(m); }
static inline void kms_audio_disable_head(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, bool p) {
    (void)d; (void)hs; (void)p;
}

static pthread_mutex_t nv_rs_kms_open_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t nv_rs_kms_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t nv_rs_kms_closing_lock = PTHREAD_MUTEX_INITIALIZER;
#define spin_lock_irqsave(l, f) do { (f) = 0UL; pthread_mutex_lock(l); } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(f); pthread_mutex_unlock(l); } while (0)
static pthread_mutex_t close_wq_mtx = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t close_wq_cv = PTHREAD_COND_INITIALIZER;
static int nv_rs_kms_close_wq = 0;
static LIST_HEAD(nv_rs_kms_devices);
static LIST_HEAD(nv_rs_kms_closing_devices);
static LIST_HEAD(nv_rs_kms_retiring_sessions);
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_retained_lut_list);
static atomic64_t nv_rs_retire_seq_gen = 0;
static inline u64 atomic64_inc_return(atomic64_t *v) { return (u64)atomic_fetch_add(v, 1) + 1ULL; }
static inline u64 atomic64_read(const atomic64_t *v) { return (u64)atomic_load((atomic64_t *)v); }
static inline int atomic_read(const atomic_t *v) { return atomic_load((atomic_t *)v); }
static bool detach_pushbuf = false;
static inline u32 readl(const volatile void *p) { (void)p; return 0U; }
static inline void writel(u32 v, volatile void *p) { (void)v; (void)p; }
static inline void udelay(unsigned long u) { (void)u; }
static inline void usleep_range(unsigned long a, unsigned long b) { (void)a; (void)b; }
static inline void nv_rs_irq_stats_dump(void) {}
static inline u32 nv_rs_modeset_gsp_detach_pushbuf(u32 g, u32 c, u32 cl, u32 i) { (void)g;(void)c;(void)cl;(void)i; return 0U; }
static inline bool kms_release_stopped_retained_sessions(u32 g) { (void)g; return true; }
static inline void kms_map_disp_bar0(struct nv_rs_kms_device *d) { (void)d; }
static inline void nv_rs_modeset_dma_reclaim(u32 g) { (void)g; }
static inline void nv_rs_modeset_dma_release_client(u32 g, u32 c) { (void)g; (void)c; }
static inline void nv_rs_modeset_dma_park(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c) { (void)g;(void)c; memset(b, 0, sizeof(*b)); }
static inline void nv_rs_modeset_vram_park_rec(struct nv_rs_modeset_parked_vram *r, u32 g, u32 c, u64 t) { (void)g;(void)c;(void)t; free(r); }
static inline void nv_rs_modeset_root_park_rec(struct nv_rs_modeset_parked_root *r, u32 g, u32 c) { (void)g;(void)c; free(r); }
static inline bool nv_rs_modeset_vrr_has_unquiesced(u32 g) { (void)g; return false; }
static inline void kms_vrr_reclaim_parked_locked(struct nv_rs_kms_device *d, u32 g) { (void)d; (void)g; }
static bool kms_has_closing_device(u32 gpu_id) {
    struct nv_rs_kms_device *d;
    bool busy = false;
    unsigned long flags;
    spin_lock_irqsave(&nv_rs_kms_closing_lock, flags);
    list_for_each_entry(d, &nv_rs_kms_closing_devices, closing_link) {
        if (d->gpu_id == gpu_id) { busy = true; break; }
    }
    spin_unlock_irqrestore(&nv_rs_kms_closing_lock, flags);
    return busy;
}
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) { (void)d; }
static void kms_dp_retain_pending_cleanups(struct nv_rs_kms_device *d, u32 m) { (void)d; (void)m; }
#define KMS_VRR_STEP_RM  (1U << 0)
#define KMS_VRR_STEP_AUX (1U << 1)
#define KMS_VRR_STEP_ALL (KMS_VRR_STEP_RM | KMS_VRR_STEP_AUX)
static void kms_dp_retain_masks_locked(u32 g, u32 a, u32 b, u32 c, u32 d,
                                       struct nv_rs_modeset_parked_vrr **p) {
    (void)g;(void)a;(void)b;(void)c;(void)d;(void)p;
}
static void kms_retire_retained_sessions(u32 g, bool f);
static bool kms_has_retiring_session(u32 g) { (void)g; return false; }
static bool kms_has_retiring_session_locked(u32 g) { (void)g; return false; }
static bool kms_has_unquiesced_retained_session_locked(u32 g);
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) { (void)d; return 0U; }
static bool kms_vrr_is_aux_retired(const struct nv_rs_kms_device *d, u32 id) {
    return ((d->dsc_disconnected_mask | d->vrr_aux_retired_mask) & id) != 0U;
}
static bool kms_vrr_is_power_off_retired(const struct nv_rs_kms_device *d, u32 id) {
    return ((d->dsc_disconnected_mask | d->vrr_power_off_retired_mask) & id) != 0U;
}
static void kms_vrr_clear_power_off_retired(struct nv_rs_kms_device *d, u32 id) {
    d->vrr_power_off_retired_mask &= ~id;
}
static void kms_dp_clear_pending_power_off(struct nv_rs_kms_device *d, u32 id) { d->dsc_pending_power_off_mask &= ~id; }
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) { (void)d; (void)a; (void)b; (void)c; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 id) { (void)d; (void)id; return true; }
static u32 close_power_off_attempts = 0U;
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 id, bool on) {
    (void)d; (void)id;
    if (!on)
        close_power_off_attempts++;
    return 0;
}
static int close_detach_calls = 0;
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) {
    (void)d; (void)h;
    close_detach_calls++;
    return true;
}
static struct nv_rs_kms_retained_vrr_cleanup nv_rs_retained_vrr_cleanups[NV_RS_KMS_MAX_RETAINED_VRR];
static u32 virtual_heads = 2;
static bool allow_kzalloc = false;
static u32 mock_root_free_status = 0;
static u32 mock_nvdisp_free_status = 0;
static int dma_free_calls = 0;
static void *dma_freed_handles[8];
static int vram_free_calls = 0;
static u64 vram_freed_tokens[16];
static int rm_free_n = 0;
static u32 rm_free_roots[32];
static u32 rm_free_parents[32];
static u32 rm_free_handles[32];
static u32 mock_require_root_free_client = 0U;
static int close_event_order[8]; /* 1 = iounmap(lut_bar1), 2 = kfree(lut_me), 3 = free_mem_entry(other_me) */
static int close_event_n = 0;
static void *tracked_lut_me = NULL;
static void *tracked_other_me = NULL;
static void *tracked_lut_rec = NULL;
static int tracked_lut_rec_frees = 0;

/* Pthread synchronization for pausing kms_close_device mid-drain and signaling wait_event! */
static pthread_mutex_t pause_mtx = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t pause_cv = PTHREAD_COND_INITIALIZER;
static bool pause_on_drain = false;
static bool drain_paused = false;
static bool drain_release = false;
static bool open_wait_entered = false;
static bool mock_close_wait_idle_ok = true;
static int close_drain_calls = 0;

static void *kzalloc(size_t sz, int fl) {
    (void)fl;
    return allow_kzalloc ? calloc(1, sz) : NULL;
}
#define wait_event(wq, cond) do { \
    (void)(wq); \
    pthread_mutex_lock(&close_wq_mtx); \
    while (!(cond)) { \
        open_wait_entered = true; \
        pthread_cond_broadcast(&close_wq_cv); \
        pthread_cond_wait(&close_wq_cv, &close_wq_mtx); \
    } \
    pthread_mutex_unlock(&close_wq_mtx); \
} while (0)
static void wake_up_all(int *wq) {
    (void)wq;
    pthread_mutex_lock(&close_wq_mtx);
    pthread_cond_broadcast(&close_wq_cv);
    pthread_mutex_unlock(&close_wq_mtx);
}
static bool kms_gpu_close_in_progress(u32 gpu_id);
static void kms_vrr_adopt_retained_cleanups_locked(struct nv_rs_kms_device *dev);
static void kms_vrr_retain_pending_cleanups(struct nv_rs_kms_device *dev, u32 exclude_mask);
static void kms_init_head_luts(struct nv_rs_kms_device *dev) { (void)dev; }
static void kms_init_rm_display_session(struct nv_rs_kms_device *dev) { (void)dev; }
static void kms_vblank_work_fn(void) {}
static void kms_hotplug_irq_trampoline(void) {}
static void kms_vblank_irq_trampoline(void) {}
static int nv_rs_modeset_query_gpu_caps(u32 id, struct nv_rs_kms_gpu_caps *c) { (void)id; (void)c; return -ENODEV; }
static int nv_rs_modeset_open_gpu(u32 id, void *p) { (void)id; (void)p; return -ENODEV; }
static int nv_rs_modeset_register_irq_callback(u32 k, u32 g, u32 m, u32 r, unsigned long f, unsigned long u) {
    (void)k;(void)g;(void)m;(void)r;(void)f;(void)u; return -1;
}
static void (*on_rm_free_status_hook)(u32 hc, u32 ho) = NULL;
static u32 kms_rm_free_status(u32 hc, u32 hp, u32 ho) {
    if (rm_free_n < 32) {
        rm_free_roots[rm_free_n] = hc;
        rm_free_parents[rm_free_n] = hp;
        rm_free_handles[rm_free_n] = ho;
        rm_free_n++;
    }
    if (on_rm_free_status_hook)
        on_rm_free_status_hook(hc, ho);
    if (ho == NV_KMS_H_NVDISPLAY)
        return mock_nvdisp_free_status;
    if (mock_require_root_free_client != 0U &&
        (hc != mock_require_root_free_client || hp != 0U || ho != mock_require_root_free_client))
        return 0x56U;
    return mock_root_free_status;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {
    assert(b && b->os_handle);
    dma_freed_handles[dma_free_calls++] = b->os_handle;
    memset(b, 0, sizeof(*b));
}
static void kms_dma_release(struct nv_rs_modeset_dma_buf *b, u32 g, u32 c, bool freed) {
    if (!b->os_handle) return;
    if (freed) nv_rs_modeset_dma_free(b);
    else nv_rs_modeset_dma_park(b, g, c);
}
static void nv_rs_modeset_vram_free(u32 id, u64 tok) {
    (void)id;
    assert(tok != 0ULL);
    vram_freed_tokens[vram_free_calls++] = tok;
}
static void nv_rs_modeset_unregister_irq_callback(u32 slot) { (void)slot; }
static void cancel_delayed_work_sync(int *w) { (void)w; }
static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *d, void *f, u32 h, bool a) {
    (void)d; (void)f; (void)h; (void)a;
}
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) {
    (void)d;
    if (e == tracked_other_me && close_event_n < 8)
        close_event_order[close_event_n++] = 3;
    free(e);
}
static void tracked_kfree(void *p) {
    if (p && p == tracked_lut_me && close_event_n < 8)
        close_event_order[close_event_n++] = 2;
    if (p && p == tracked_lut_rec)
        tracked_lut_rec_frees++;
    free(p);
}
#undef kfree
#define kfree(p) tracked_kfree(p)
static void iounmap(void *p) {
    if (p == (void *)0xba100001 && close_event_n < 8)
        close_event_order[close_event_n++] = 1;
}
static bool nvdisp_pb_wait_idle(void *b, u32 p) { (void)b; (void)p; return mock_close_wait_idle_ok; }
static void nv_rs_modeset_close_gpu(u32 id, void *p) { (void)id; (void)p; }
static void kms_vrr_drain_all_pending_cleanups(struct nv_rs_kms_device *d, u32 skip, bool pwr) {
    (void)d; (void)skip; (void)pwr;
    close_drain_calls++;
    pthread_mutex_lock(&pause_mtx);
    if (pause_on_drain) {
        drain_paused = true;
        pthread_cond_broadcast(&pause_cv);
        while (!drain_release)
            pthread_cond_wait(&pause_cv, &pause_mtx);
    }
    pthread_mutex_unlock(&pause_mtx);
}
"""
        )
        cases = r"""
struct open_arg { u32 gpu_id; struct nv_rs_kms_device *out; int rc; atomic_bool done; };
static bool saw_session_pub_with_lut_already_present = false;
static void check_lut_published_before_session(struct list_head *n, struct list_head *h) {
    if (h != &nv_rs_retained_session_list)
        return;
    struct nv_rs_kms_retained_session *s = container_of(n, struct nv_rs_kms_retained_session, link);
    struct nv_rs_kms_retained_luts *r;
    bool found = false;
    assert(s->core_pb.os_handle == (void *)0xdead2001);
    list_for_each_entry(r, &nv_rs_retained_lut_list, link) {
        if (r->gpu_id == s->gpu_id && r->h_client == s->h_client) {
            assert(r->bufs[0].os_handle == (void *)0xdead2002);
            found = true;
            break;
        }
    }
    assert(found);
    saw_session_pub_with_lut_already_present = true;
}
static bool race_confirmed_during_lut_probe = false;
static void trigger_concurrent_root_confirm_on_lut_probe(u32 hc, u32 ho) {
    if (hc == 0xc1d00045U && ho == 0xc1d00045U && !race_confirmed_during_lut_probe) {
        struct nv_rs_kms_retained_luts *r;
        bool still_linked = false;
        race_confirmed_during_lut_probe = true;
        /* Simulate GPU P's reopen confirming root FREE while GPU Q's kms_retire_retained_luts()
         * is actively probing P's LUT record outside nv_rs_kms_lock. The record MUST stay
         * live and linked (no DMA free, no kfree) until the probing pass reacquires the lock! */
        kms_release_retained_luts_for_root(0x103U, 0xc1d00045U);
        assert(tracked_lut_rec_frees == 0 && dma_free_calls == 0);
        list_for_each_entry(r, &nv_rs_retained_lut_list, link) {
            if ((void *)r == tracked_lut_rec) {
                still_linked = true;
                break;
            }
        }
        assert(still_linked);
    }
}
static struct nv_rs_kms_device *aux_close_hook_dev = NULL;
static bool aux_close_hook_ran = false;
static void aux_close_root_free_hook(u32 hc, u32 ho) {
    if (!aux_close_hook_dev || hc != aux_close_hook_dev->h_client || ho != hc)
        return;
    /* Inspect d_aux->vrr_pending_cleanups[] at root FREE BEFORE kms_vrr_retain_pending_cleanups()
     * runs: close itself must have stripped retired AUX from both live heads and queued slots! */
    bool saw_100 = false, saw_200 = false, saw_400 = false;
    for (u32 i = 0; i < NV_RS_KMS_MAX_CONNECTORS; i++) {
        struct nv_rs_kms_vrr_cleanup *sl = &aux_close_hook_dev->vrr_pending_cleanups[i];
        if (!sl->vrr_pending && !sl->power_off_pending)
            continue;
        if (sl->dpy_id == 0x100U) {
            assert(sl->vrr_pending && sl->vrr_steps == KMS_VRR_STEP_RM);
            saw_100 = true;
        } else if (sl->dpy_id == 0x200U) {
            assert(sl->vrr_pending && sl->vrr_steps == KMS_VRR_STEP_RM);
            saw_200 = true;
        } else if (sl->dpy_id == 0x400U) {
            assert(sl->vrr_pending && sl->vrr_steps == KMS_VRR_STEP_ALL);
            saw_400 = true;
        } else {
            assert(sl->dpy_id != 0x800U);
        }
    }
    assert(saw_100 && saw_200 && saw_400);
    aux_close_hook_ran = true;
}
static void *close_thread_fn(void *p) { kms_close_device((struct nv_rs_kms_device *)p); return NULL; }
static void *open_thread_fn(void *p) {
    struct open_arg *a = (struct open_arg *)p;
    a->rc = kms_open_device(a->gpu_id, &a->out);
    atomic_store(&a->done, true);
    return NULL;
}

int main(void) {
    /* 1. Root + child RM FREE fail (0x56) even when kzalloc returns NULL:
     * kms_close_device unmaps lut_bar1_va BEFORE freeing mem_list, retains BOTH
     * sysmem lut_buf AND allocator-backed VIDMEM LUT vram_token (0x7777) infallibly
     * via dev->lut_retention until root RM FREE confirms retirement! */
    allow_kzalloc = false;
    struct nv_rs_kms_device *dev = calloc(1, sizeof(*dev));
    struct nv_rs_kms_mem_entry *lut_me = calloc(1, sizeof(*lut_me));
    struct nv_rs_kms_mem_entry *other_me = calloc(1, sizeof(*other_me));
    struct nv_rs_kms_mem_entry *ret_vram_me = calloc(1, sizeof(*ret_vram_me));
    INIT_LIST_HEAD(&dev->link);
    INIT_LIST_HEAD(&dev->closing_link);
    INIT_LIST_HEAD(&dev->mem_list);
    INIT_LIST_HEAD(&dev->retained_vram_list);
    INIT_LIST_HEAD(&dev->retained_mem_list);
    pthread_mutex_init(&dev->retained_mem_lock, NULL);
    pthread_mutex_init(&dev->scanout_bind_lock, NULL);
    pthread_mutex_init(&dev->commit_lock, NULL);
    INIT_LIST_HEAD(&lut_me->link);
    INIT_LIST_HEAD(&other_me->link);
    INIT_LIST_HEAD(&ret_vram_me->link);
    lut_me->mem.is_vidmem = 1;
    lut_me->mem.vram_token = 0x7777ULL;
    lut_me->mem.rm_mem_handle = 0U; /* Even with zero RM child handles (Blackwell), close MUST defer token until root FREE! */
    lut_me->mem.rm_ctxdma_handle = 0U;
    ret_vram_me->mem.is_vidmem = 1;
    ret_vram_me->mem.vram_token = 0x9999ULL;
    list_add_tail(&lut_me->link, &dev->mem_list);
    list_add_tail(&other_me->link, &dev->mem_list);
    list_add_tail(&ret_vram_me->link, &dev->retained_vram_list);
    dev->refcount = 1;
    dev->gpu_id = 0x100U;
    dev->num_heads = 2U;
    dev->h_client = 0xc1d00042U;
    dev->hotplug_irq_slot = -1;
    dev->heads[0].vblank_irq_slot = -1;
    dev->heads[1].vblank_irq_slot = -1;
    dev->lut_retention = calloc(1, sizeof(*dev->lut_retention));
    dev->heads[0].lut_mem = &lut_me->mem;
    dev->heads[0].lut_bar1_va = (void *)0xba100001;
    dev->heads[1].lut_buf.os_handle = (void *)0xdead1002;
    tracked_lut_me = lut_me;
    tracked_other_me = other_me;
    mock_root_free_status = 0x56U;
    kms_close_device(dev);
    tracked_lut_me = NULL;
    tracked_other_me = NULL;
    assert(close_event_n == 3 && close_event_order[0] == 1 &&
           close_event_order[1] == 2 && close_event_order[2] == 3);
    assert(dma_free_calls == 0 && vram_free_calls == 0); /* ALL retained! */
    assert(!list_empty(&nv_rs_retained_lut_list));

    /* Retry while root FREE still fails: all remain retained. */
    kms_retire_retained_luts();
    assert(dma_free_calls == 0 && vram_free_calls == 0 && !list_empty(&nv_rs_retained_lut_list));

    /* Once root FREE returns 0x57 (NOT_FOUND), sysmem LUT, head VRAM token 0x7777, AND retained_vram_list token 0x9999 retire! */
    mock_root_free_status = 0x57U;
    kms_retire_retained_luts();
    assert(dma_free_calls == 1 && dma_freed_handles[0] == (void *)0xdead1002);
    assert(vram_free_calls == 2 && vram_freed_tokens[0] == 0x7777ULL && vram_freed_tokens[1] == 0x9999ULL);
    assert(list_empty(&nv_rs_retained_lut_list));

    /* 1b. Tokenless RM-owned 0x0040 LUT VRAM on an active head at close MUST NOT be freed
     * before NV_KMS_H_NVDISPLAY / root teardown; and when root FREE fails (0x56), h_client
     * stays queued on nv_rs_retained_lut_list so kms_retire_retained_luts() retries root FREE! */
    allow_kzalloc = false;
    rm_free_n = 0;
    struct nv_rs_kms_device *dev_rmlut = calloc(1, sizeof(*dev_rmlut));
    struct nv_rs_kms_mem_entry *rm_lut_me = calloc(1, sizeof(*rm_lut_me));
    INIT_LIST_HEAD(&dev_rmlut->link);
    INIT_LIST_HEAD(&dev_rmlut->closing_link);
    INIT_LIST_HEAD(&dev_rmlut->mem_list);
    INIT_LIST_HEAD(&dev_rmlut->retained_vram_list);
    INIT_LIST_HEAD(&dev_rmlut->retained_mem_list);
    pthread_mutex_init(&dev_rmlut->retained_mem_lock, NULL);
    pthread_mutex_init(&dev_rmlut->scanout_bind_lock, NULL);
    pthread_mutex_init(&dev_rmlut->commit_lock, NULL);
    INIT_LIST_HEAD(&rm_lut_me->link);
    rm_lut_me->mem.is_vidmem = 1;
    rm_lut_me->mem.vram_token = 0ULL; /* Tokenless direct RM 0x0040 LUT */
    rm_lut_me->mem.rm_mem_handle = 0x00090042U;
    rm_lut_me->mem.rm_ctxdma_handle = 0x000a0042U;
    list_add_tail(&rm_lut_me->link, &dev_rmlut->mem_list);
    dev_rmlut->refcount = 1;
    dev_rmlut->gpu_id = 0x101U;
    dev_rmlut->num_heads = 1U;
    dev_rmlut->h_client = 0xc1d00043U;
    dev_rmlut->hw_channels_ready = true;
    dev_rmlut->caps.disp_class = 0xc770U;
    dev_rmlut->hotplug_irq_slot = -1;
    dev_rmlut->heads[0].vblank_irq_slot = -1;
    dev_rmlut->heads[0].hw_active = true;
    dev_rmlut->heads[0].lut_mem = &rm_lut_me->mem;
    dev_rmlut->lut_retention = calloc(1, sizeof(*dev_rmlut->lut_retention));
    mock_nvdisp_free_status = 0x56U;
    mock_root_free_status = 0x56U;
    kms_close_device(dev_rmlut);
    /* Only NV_KMS_H_NVDISPLAY and root h_client may be freed — NEVER the child LUT handles! */
    assert(rm_free_n == 2 && rm_free_handles[0] == NV_KMS_H_NVDISPLAY && rm_free_handles[1] == 0xc1d00043U);
    assert(!list_empty(&nv_rs_retained_lut_list));
    mock_root_free_status = 0U;
    kms_retire_retained_luts();
    assert(rm_free_n == 3 && rm_free_handles[2] == 0xc1d00043U);
    assert(list_empty(&nv_rs_retained_lut_list));

    /* 1c (PRRT_kwDOV-kH5s7EvCdG): When failed root FREE retains BOTH a session (core_pb)
     * AND LUT backing (lut_buf), ret_luts MUST already be published on nv_rs_retained_lut_list
     * BEFORE ret is published on nv_rs_retained_session_list so a concurrent opener's single
     * confirmed root FREE settles both records together. */
    {
        struct nv_rs_kms_device *dev_both = calloc(1, sizeof(*dev_both));
        INIT_LIST_HEAD(&dev_both->link);
        INIT_LIST_HEAD(&dev_both->closing_link);
        INIT_LIST_HEAD(&dev_both->mem_list);
        INIT_LIST_HEAD(&dev_both->retained_vram_list);
        INIT_LIST_HEAD(&dev_both->retained_mem_list);
        pthread_mutex_init(&dev_both->retained_mem_lock, NULL);
        pthread_mutex_init(&dev_both->scanout_bind_lock, NULL);
        pthread_mutex_init(&dev_both->commit_lock, NULL);
        dev_both->refcount = 1;
        dev_both->gpu_id = 0x102U;
        dev_both->num_heads = 1U;
        dev_both->h_client = 0xc1d00044U;
        dev_both->hotplug_irq_slot = -1;
        dev_both->heads[0].vblank_irq_slot = -1;
        dev_both->core_pb.os_handle = (void *)0xdead2001;
        dev_both->heads[0].lut_buf.os_handle = (void *)0xdead2002;
        dev_both->session_retention = calloc(1, sizeof(*dev_both->session_retention));
        dev_both->lut_retention = calloc(1, sizeof(*dev_both->lut_retention));
        mock_root_free_status = 0x56U;
        saw_session_pub_with_lut_already_present = false;
        on_list_add_tail_hook = check_lut_published_before_session;
        kms_close_device(dev_both);
        on_list_add_tail_hook = NULL;
        assert(saw_session_pub_with_lut_already_present);
        /* Drive the real session retirement path: ONE confirmed root FREE targeting
         * (h_root == 0xc1d00044, h_parent == 0, h_old == 0xc1d00044) MUST release
         * BOTH core_pb (0xdead2001) and lut_buf (0xdead2002) and remove both records. */
        rm_free_n = 0;
        dma_free_calls = 0;
        mock_root_free_status = 0U;
        mock_require_root_free_client = 0xc1d00044U;
        kms_retire_retained_sessions(0x102U, true);
        mock_require_root_free_client = 0U;
        assert(rm_free_n == 1 &&
               rm_free_roots[0] == 0xc1d00044U &&
               rm_free_parents[0] == 0U &&
               rm_free_handles[0] == 0xc1d00044U);
        assert(dma_free_calls == 2);
        assert((dma_freed_handles[0] == (void *)0xdead2001 && dma_freed_handles[1] == (void *)0xdead2002) ||
               (dma_freed_handles[0] == (void *)0xdead2002 && dma_freed_handles[1] == (void *)0xdead2001));
        assert(list_empty(&nv_rs_retained_session_list) && list_empty(&nv_rs_retained_lut_list));
    }

    /* 1d (PRRT_kwDOV-kH5s7Eva06): Concurrent root confirmation while kms_retire_retained_luts()
     * holds r->retiring outside nv_rs_kms_lock MUST keep the record live and linked until the
     * probing FREE returns, then settle and release it once even when FREE returned 0x65. */
    {
        struct nv_rs_kms_retained_luts *rl = calloc(1, sizeof(*rl));
        INIT_LIST_HEAD(&rl->link);
        INIT_LIST_HEAD(&rl->retained_vram_list);
        rl->gpu_id = 0x103U;
        rl->h_client = 0xc1d00045U;
        rl->bufs[0].os_handle = (void *)0xdead3002;
        list_add_tail(&rl->link, &nv_rs_retained_lut_list);

        dma_free_calls = 0;
        tracked_lut_rec = rl;
        tracked_lut_rec_frees = 0;
        mock_root_free_status = 0x65U;
        race_confirmed_during_lut_probe = false;
        on_rm_free_status_hook = trigger_concurrent_root_confirm_on_lut_probe;
        kms_retire_retained_luts();
        on_rm_free_status_hook = NULL;
        tracked_lut_rec = NULL;
        assert(race_confirmed_during_lut_probe);
        assert(tracked_lut_rec_frees == 1);
        assert(dma_free_calls == 1 && dma_freed_handles[0] == (void *)0xdead3002);
        assert(list_empty(&nv_rs_retained_lut_list));
    }

    /* 2. Real concurrent pthread handoff test: pause kms_close_device(0x100U) mid-drain BEFORE
     * kms_vrr_retain_pending_cleanups publishes the record, start kms_open_device(0x100U) on
     * Thread 2, and open unrelated GPU 0x200U on the main thread. Unrelated 0x200U MUST open
     * immediately without waiting, while same-GPU 0x100U MUST wait until close finishes and
     * then adopt the retained VRR cleanup with valid head owner! */
    allow_kzalloc = true;
    mock_root_free_status = 0U;
    struct nv_rs_kms_device *dev_old = NULL, *dev_other = NULL, *dev_other_2 = NULL;
    assert(kms_open_device(0x100U, &dev_old) == 0 && dev_old != NULL);
    assert(kms_open_device(0x200U, &dev_other) == 0 && dev_other != NULL);
    dev_old->h_client = 0xc1d00099U;
    dev_old->vrr_pending_cleanups[0].vrr_pending = true;
    dev_old->vrr_pending_cleanups[0].power_off_pending = true;
    dev_old->vrr_pending_cleanups[0].head = 1U;
    dev_old->vrr_pending_cleanups[0].dpy_id = 0x100U;
    dev_old->vrr_pending_cleanups[0].sor_proto = 8U;

    pause_on_drain = true; drain_paused = false; drain_release = false;
    pthread_t t_close, t_open;
    assert(pthread_create(&t_close, NULL, close_thread_fn, dev_old) == 0);

    pthread_mutex_lock(&pause_mtx);
    while (!drain_paused)
        pthread_cond_wait(&pause_cv, &pause_mtx);
    pthread_mutex_unlock(&pause_mtx);

    /* Close for GPU 0x100U is now paused mid-drain BEFORE retain! Launch same-GPU open: */
    pthread_mutex_lock(&close_wq_mtx);
    open_wait_entered = false;
    pthread_mutex_unlock(&close_wq_mtx);
    struct open_arg same_arg = { .gpu_id = 0x100U, .out = NULL, .rc = -1, .done = false };
    assert(pthread_create(&t_open, NULL, open_thread_fn, &same_arg) == 0);
    struct timespec dl;
    clock_gettime(CLOCK_REALTIME, &dl);
    dl.tv_sec += 5;
    pthread_mutex_lock(&close_wq_mtx);
    while (!open_wait_entered) {
        int wr = pthread_cond_timedwait(&close_wq_cv, &close_wq_mtx, &dl);
        assert(wr == 0 || open_wait_entered);
    }
    pthread_mutex_unlock(&close_wq_mtx);
    assert(!atomic_load(&same_arg.done)); /* Same-GPU open MUST still be waiting! */

    /* Fast-path open of already-live GPU 0x200U succeeds IMMEDIATELY without waiting on GPU 0x100U's close! */
    assert(kms_open_device(0x200U, &dev_other_2) == 0 && dev_other_2 == dev_other && dev_other->refcount == 2U);
    assert(!atomic_load(&same_arg.done)); /* Same-GPU open STILL waiting until 0x100U retains cleanup! */

    /* Release close drain -> publishes retained cleanup -> wakes same-GPU open -> adopts it! */
    pthread_mutex_lock(&pause_mtx);
    drain_release = true;
    pthread_cond_broadcast(&pause_cv);
    pthread_mutex_unlock(&pause_mtx);

    assert(pthread_join(t_close, NULL) == 0);
    assert(pthread_join(t_open, NULL) == 0);
    assert(atomic_load(&same_arg.done) && same_arg.rc == 0 && same_arg.out != NULL);
    assert(!nv_rs_retained_vrr_cleanups[0].active);
    assert(same_arg.out->vrr_pending_cleanups[0].vrr_pending &&
           same_arg.out->vrr_pending_cleanups[0].power_off_pending &&
           same_arg.out->vrr_pending_cleanups[0].dpy_id == 0x100U &&
           same_arg.out->vrr_pending_cleanups[0].head == 1U);

    pause_on_drain = false;
    memset(&same_arg.out->vrr_pending_cleanups[0], 0, sizeof(same_arg.out->vrr_pending_cleanups[0]));
    /* 3. Non-quiesced close retains active-head VRR + detach_pending WITHOUT draining Core! */
    same_arg.out->h_client = 0xc1d00099U;
    same_arg.out->hw_channels_ready = true;
    same_arg.out->disp_bar0 = (void *)0xba200001;
    same_arg.out->caps.disp_class = 0xc770U;
    same_arg.out->heads[0].hw_dpy_id = 0x300U;
    same_arg.out->heads[0].hw_vrr_enabled = true;
    same_arg.out->heads[0].hw_active = true; /* Still active (never detached!), even if Core ring is idle! */
    same_arg.out->heads[0].hw_sor_proto = 8U;
    mock_close_wait_idle_ok = true; /* Ring idle alone MUST NOT authorize VRR teardown when active! */
    mock_nvdisp_free_status = 0x56U; /* NV_KMS_H_NVDISPLAY free fails -> session not stopped! */
    int drains_before = close_drain_calls;
    kms_close_device(same_arg.out);
    assert(close_drain_calls == drains_before);
    assert(nv_rs_retained_vrr_cleanups[0].active &&
           nv_rs_retained_vrr_cleanups[0].entry.dpy_id == 0x300U &&
           nv_rs_retained_vrr_cleanups[0].entry.vrr_pending &&
           nv_rs_retained_vrr_cleanups[0].entry.power_off_pending);
    memset(&nv_rs_retained_vrr_cleanups[0], 0, sizeof(nv_rs_retained_vrr_cleanups[0]));

    /* 4. When NV_KMS_H_NVDISPLAY free succeeds on an active VRR head, teardown DOES drain! */
    struct nv_rs_kms_device *dev_act = NULL;
    assert(kms_open_device(0x300U, &dev_act) == 0 && dev_act != NULL);
    dev_act->h_client = 0xc1d000aaU;
    dev_act->hw_channels_ready = true;
    dev_act->disp_bar0 = (void *)0xba200002;
    dev_act->caps.disp_class = 0xc770U;
    dev_act->heads[0].hw_dpy_id = 0x400U;
    dev_act->heads[0].hw_vrr_enabled = true;
    dev_act->heads[0].hw_active = true;
    dev_act->heads[0].hw_sor_proto = 8U;
    mock_nvdisp_free_status = 0U;
    drains_before = close_drain_calls;
    kms_close_device(dev_act);
    assert(close_drain_calls == drains_before + 1);
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

    /* 5. PR #1233 r6 Finding 1: final close confirming a pending fixed-rate detach MUST preserve
     * hw_detach_power_off_pending intent into the power-off cleanup record (and NOT recreate it
     * when DPMS-on already cleared hw_detach_power_off_pending)! */
    struct nv_rs_kms_device *dev_po = NULL;
    assert(kms_open_device(0x400U, &dev_po) == 0 && dev_po != NULL);
    dev_po->h_client = 0xc1d000bbU;
    dev_po->hw_channels_ready = true;
    dev_po->disp_bar0 = (void *)0xba200003;
    dev_po->caps.disp_class = 0xc770U;
    dev_po->heads[0].hw_dpy_id = 0x500U;
    dev_po->heads[0].hw_detach_pending = true;
    dev_po->heads[0].hw_detach_power_off_pending = true;
    mock_nvdisp_free_status = 0U;
    int detaches_before = close_detach_calls;
    kms_close_device(dev_po);
    assert(close_detach_calls == detaches_before + 1);
    assert(nv_rs_retained_vrr_cleanups[0].active &&
           nv_rs_retained_vrr_cleanups[0].entry.dpy_id == 0x500U &&
           !nv_rs_retained_vrr_cleanups[0].entry.vrr_pending &&
           nv_rs_retained_vrr_cleanups[0].entry.power_off_pending);
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

    /* 6. When DPMS-on already cleared hw_detach_power_off_pending, final close confirming detach
     * MUST NOT recreate a power-off cleanup record! */
    struct nv_rs_kms_device *dev_nopo = NULL;
    assert(kms_open_device(0x401U, &dev_nopo) == 0 && dev_nopo != NULL);
    dev_nopo->h_client = 0xc1d000bcU;
    dev_nopo->hw_channels_ready = true;
    dev_nopo->disp_bar0 = (void *)0xba200004;
    dev_nopo->caps.disp_class = 0xc770U;
    dev_nopo->heads[0].hw_dpy_id = 0x600U;
    dev_nopo->heads[0].hw_detach_pending = true;
    dev_nopo->heads[0].hw_detach_power_off_pending = false;
    detaches_before = close_detach_calls;
    kms_close_device(dev_nopo);
    assert(close_detach_calls == detaches_before + 1);
    assert(!nv_rs_retained_vrr_cleanups[0].active);

    /* 6b (PRRT_kwDOV-kH5s7FAtlO): Final close confirming detach of a fixed-rate head with a
     * submitted switch tracked by hw_switch_pending (hw_active == false, hw_detach_pending == false)
     * MUST preserve the display's power-off obligation into the power-off cleanup pass! */
    struct nv_rs_kms_device *dev_sw = NULL;
    assert(kms_open_device(0x402U, &dev_sw) == 0 && dev_sw != NULL);
    dev_sw->h_client = 0xc1d000bdU;
    dev_sw->hw_channels_ready = true;
    dev_sw->disp_bar0 = (void *)0xba200005;
    dev_sw->caps.disp_class = 0xc770U;
    dev_sw->heads[0].hw_dpy_id = 0x700U;
    dev_sw->heads[0].hw_active = false;
    dev_sw->heads[0].hw_detach_pending = false;
    dev_sw->heads[0].hw_detach_power_off_pending = true;
    dev_sw->heads[0].hw_switch_pending = true;
    detaches_before = close_detach_calls;
    kms_close_device(dev_sw);
    assert(close_detach_calls == detaches_before + 1);
    assert(nv_rs_retained_vrr_cleanups[0].active &&
           nv_rs_retained_vrr_cleanups[0].entry.dpy_id == 0x700U &&
           !nv_rs_retained_vrr_cleanups[0].entry.vrr_pending &&
           nv_rs_retained_vrr_cleanups[0].entry.power_off_pending);
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

    /* 6c (PRRT_kwDOV-kH5s7FS088 + PRRT_kwDOV-kH5s7FTVNB): Final close on a hw_switch_pending head
     * whose power-off intent was explicitly canceled by DPMS-on (hw_detach_power_off_pending == false)
     * MUST still detach the head with ZERO immediate power-off attempts and ZERO retained power-off
     * records for 0x800U! */
    struct nv_rs_kms_device *dev_sw_nopo = NULL;
    assert(kms_open_device(0x403U, &dev_sw_nopo) == 0 && dev_sw_nopo != NULL);
    dev_sw_nopo->h_client = 0xc1d000beU;
    dev_sw_nopo->hw_channels_ready = true;
    dev_sw_nopo->disp_bar0 = (void *)0xba200006;
    dev_sw_nopo->caps.disp_class = 0xc770U;
    dev_sw_nopo->heads[0].hw_dpy_id = 0x800U;
    dev_sw_nopo->heads[0].hw_active = false;
    dev_sw_nopo->heads[0].hw_detach_pending = false;
    dev_sw_nopo->heads[0].hw_detach_power_off_pending = false;
    dev_sw_nopo->heads[0].hw_switch_pending = true;
    {
        u32 pwr_before_6c = close_power_off_attempts;
        detaches_before = close_detach_calls;
        kms_close_device(dev_sw_nopo);
        assert(close_detach_calls == detaches_before + 1);
        assert(close_power_off_attempts == pwr_before_6c);
        for (u32 k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
            assert(!(nv_rs_retained_vrr_cleanups[k].active &&
                     nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x800U));
        }
    }

    /* 6d (PRRT_kwDOV-kH5s7FTVMa): Final close on a hw_switch_pending head whose power-off intent
     * was retired by a confirmed disconnect (vrr_power_off_retired_mask |= 0x800U) MUST detach
     * with ZERO immediate power-off attempts and ZERO retained power-off records! */
    struct nv_rs_kms_device *dev_sw_ret = NULL;
    assert(kms_open_device(0x404U, &dev_sw_ret) == 0 && dev_sw_ret != NULL);
    dev_sw_ret->h_client = 0xc1d000bfU;
    dev_sw_ret->hw_channels_ready = true;
    dev_sw_ret->disp_bar0 = (void *)0xba200007;
    dev_sw_ret->caps.disp_class = 0xc770U;
    dev_sw_ret->vrr_power_off_retired_mask = 0x800U;
    dev_sw_ret->heads[0].hw_dpy_id = 0x800U;
    dev_sw_ret->heads[0].hw_active = false;
    dev_sw_ret->heads[0].hw_detach_pending = false;
    dev_sw_ret->heads[0].hw_detach_power_off_pending = true;
    dev_sw_ret->heads[0].hw_switch_pending = true;
    {
        u32 pwr_before_6d = close_power_off_attempts;
        detaches_before = close_detach_calls;
        kms_close_device(dev_sw_ret);
        assert(close_detach_calls == detaches_before + 1);
        assert(close_power_off_attempts == pwr_before_6d);
        for (u32 k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
            assert(!(nv_rs_retained_vrr_cleanups[k].active &&
                     nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x800U));
        }
    }

    mock_close_wait_idle_ok = true;
    kms_close_device(dev_other_2);
    kms_close_device(dev_other);
    assert(list_empty(&nv_rs_kms_devices) && list_empty(&nv_rs_kms_closing_devices));

    /* PRRT_kwDOV-kH5s7E0btg: when a retained LUT record and a retained session share the same
     * (gpu_id, h_client) and kms_retire_retained_luts() frees the root h_client first, it MUST mark
     * the matching retained session root_confirmed=true so kms_retire_retained_sessions() settles it
     * without re-freeing the already-freed handle (which would return 0x33 INVALID_OBJECT_HANDLE and
     * wedge subsequent GPU opens in -EBUSY). */
    {
        struct nv_rs_kms_retained_luts *rl = calloc(1, sizeof(*rl));
        struct nv_rs_kms_retained_session *rs = calloc(1, sizeof(*rs));
        int free_before;

        INIT_LIST_HEAD(&rl->link);
        INIT_LIST_HEAD(&rl->retained_vram_list);
        rl->gpu_id = 0x105U;
        rl->h_client = 0xc1d00099U;
        rl->bufs[0].os_handle = (void *)0xdead5001;

        INIT_LIST_HEAD(&rs->link);
        INIT_LIST_HEAD(&rs->retiring_link);
        INIT_LIST_HEAD(&rs->retained_mem_list);
        rs->gpu_id = 0x105U;
        rs->h_client = 0xc1d00099U;
        rs->core_pb.os_handle = (void *)0xdead5002;

        list_add_tail(&rl->link, &nv_rs_retained_lut_list);
        list_add_tail(&rs->link, &nv_rs_retained_session_list);

        /* Case A: non-retiring retained session sharing (gpu_id, h_client) is released immediately
         * when kms_retire_retained_luts() succeeds in freeing root 0xc1d00099U! */
        mock_root_free_status = 0U;
        kms_retire_retained_luts();
        assert(list_empty(&nv_rs_retained_lut_list));
        assert(list_empty(&nv_rs_retained_session_list));

        /* Case B: retained session concurrently retiring (rs2->retiring=true) is marked
         * root_confirmed=true by kms_release_retained_sessions_for_root() so a subsequent
         * kms_retire_retained_sessions() settles it without re-freeing the root (which would
         * return 0x33 INVALID_OBJECT_HANDLE). */
        {
            struct nv_rs_kms_retained_luts *rl2 = calloc(1, sizeof(*rl2));
            struct nv_rs_kms_retained_session *rs2 = calloc(1, sizeof(*rs2));
            INIT_LIST_HEAD(&rl2->link);
            INIT_LIST_HEAD(&rl2->retained_vram_list);
            rl2->gpu_id = 0x105U;
            rl2->h_client = 0xc1d0009aU;
            rl2->bufs[0].os_handle = (void *)0xdead5003;

            INIT_LIST_HEAD(&rs2->link);
            INIT_LIST_HEAD(&rs2->retiring_link);
            INIT_LIST_HEAD(&rs2->retained_mem_list);
            rs2->gpu_id = 0x105U;
            rs2->h_client = 0xc1d0009aU;
            rs2->retiring = true;
            rs2->core_pb.os_handle = (void *)0xdead5004;

            list_add_tail(&rl2->link, &nv_rs_retained_lut_list);
            list_add_tail(&rs2->link, &nv_rs_retained_session_list);

            mock_root_free_status = 0U;
            kms_retire_retained_luts();
            assert(list_empty(&nv_rs_retained_lut_list));
            assert(!list_empty(&nv_rs_retained_session_list));
            assert(rs2->root_confirmed);

            /* Simulate concurrent retrier clearing retiring before next pass (or settling via root_confirmed). */
            rs2->retiring = false;
            mock_root_free_status = 0x33U;
            free_before = rm_free_n;
            kms_retire_retained_sessions(0x105U, false);
            assert(rm_free_n == free_before);
            assert(list_empty(&nv_rs_retained_session_list));
            mock_root_free_status = 0U;
        }
    }

    /* PRRT_kwDOV-kH5s7FR2Pd + PRRT_kwDOV-kH5s7FS09g: verify retired AUX stripping independently
     * in BOTH kms_close_device() (checked at root-FREE hook before retention runs, with tracked
     * park on distinct single-bit AUX-only slot 0x800U freed once) AND directly in
     * kms_vrr_retain_pending_cleanups() on fresh slots! */
    {
        struct nv_rs_kms_device *d_aux = calloc(1, sizeof(*d_aux));
        void *aux_only_park = calloc(1, 64);
        u32 k, found = 0U;
        bool saw_live_retired = false, saw_queued_retired = false, saw_connected = false;
        INIT_LIST_HEAD(&d_aux->link);
        INIT_LIST_HEAD(&d_aux->closing_link);
        INIT_LIST_HEAD(&d_aux->mem_list);
        INIT_LIST_HEAD(&d_aux->retained_vram_list);
        INIT_LIST_HEAD(&d_aux->retained_mem_list);
        pthread_mutex_init(&d_aux->conn_probe_lock, NULL);
        pthread_mutex_init(&d_aux->retained_mem_lock, NULL);
        pthread_mutex_init(&d_aux->scanout_bind_lock, NULL);
        pthread_mutex_init(&d_aux->commit_lock, NULL);
        d_aux->gpu_id = 0x106U;
        d_aux->refcount = 1U;
        d_aux->rm_open = true;
        d_aux->rm_disp_ready = true;
        d_aux->h_client = 0xc1d00106U;
        d_aux->num_heads = 2U;
        d_aux->vrr_aux_retired_mask = 0x100U | 0x200U | 0x800U;
        /* Live head 0 on disconnected sink 0x100U: must record RM-only! */
        d_aux->heads[0].hw_active = true;
        d_aux->heads[0].hw_vrr_enabled = true;
        d_aux->heads[0].hw_dpy_id = 0x100U;
        /* Live head 1 on connected sink 0x400U: must record RM|AUX! */
        d_aux->heads[1].hw_active = true;
        d_aux->heads[1].hw_vrr_enabled = true;
        d_aux->heads[1].hw_dpy_id = 0x400U;
        /* Already-queued slot 0 for disconnected sink 0x200U (RM|AUX): must strip to RM-only! */
        d_aux->vrr_pending_cleanups[0].vrr_pending = true;
        d_aux->vrr_pending_cleanups[0].vrr_steps = KMS_VRR_STEP_ALL;
        d_aux->vrr_pending_cleanups[0].dpy_id = 0x200U;
        /* Already-queued slot 1 for disconnected sink 0x800U (AUX-only + tracked park): cleared & freed once! */
        d_aux->vrr_pending_cleanups[1].vrr_pending = true;
        d_aux->vrr_pending_cleanups[1].vrr_steps = KMS_VRR_STEP_AUX;
        d_aux->vrr_pending_cleanups[1].dpy_id = 0x800U;
        d_aux->vrr_pending_cleanups[1].park = (struct nv_rs_modeset_parked_vrr *)aux_only_park;
        tracked_lut_rec = aux_only_park;
        tracked_lut_rec_frees = 0;
        list_add_tail(&d_aux->link, &nv_rs_kms_devices);

        memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));
        aux_close_hook_dev = d_aux;
        aux_close_hook_ran = false;
        on_rm_free_status_hook = aux_close_root_free_hook;
        mock_nvdisp_free_status = 0x65U;
        mock_close_wait_idle_ok = false; /* Keep close unquiesced so entries stay in retention */
        kms_close_device(d_aux);
        on_rm_free_status_hook = NULL;
        aux_close_hook_dev = NULL;
        mock_close_wait_idle_ok = true;
        mock_nvdisp_free_status = 0U;
        assert(aux_close_hook_ran);
        assert(tracked_lut_rec_frees == 1);
        tracked_lut_rec = NULL;

        for (k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
            if (!nv_rs_retained_vrr_cleanups[k].active ||
                nv_rs_retained_vrr_cleanups[k].gpu_id != 0x106U)
                continue;
            found++;
            if (nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x100U) {
                assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_pending);
                assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_steps == KMS_VRR_STEP_RM);
                saw_live_retired = true;
            } else if (nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x200U) {
                assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_pending);
                assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_steps == KMS_VRR_STEP_RM);
                saw_queued_retired = true;
            } else if (nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x400U) {
                assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_pending);
                assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_steps == KMS_VRR_STEP_ALL);
                saw_connected = true;
            } else {
                assert(nv_rs_retained_vrr_cleanups[k].entry.dpy_id != 0x800U);
            }
        }
        assert(found == 3U && saw_live_retired && saw_queued_retired && saw_connected);
        memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

        /* Now directly exercise kms_vrr_retain_pending_cleanups() on fresh slots! */
        {
            struct nv_rs_kms_device d_ret;
            void *ret_aux_park = calloc(1, 64);
            bool saw_ret_200 = false, saw_ret_400 = false;
            u32 ret_found = 0U;

            memset(&d_ret, 0, sizeof(d_ret));
            d_ret.gpu_id = 0x107U;
            d_ret.vrr_aux_retired_mask = 0x200U | 0x800U;
            d_ret.vrr_pending_cleanups[0].vrr_pending = true;
            d_ret.vrr_pending_cleanups[0].vrr_steps = KMS_VRR_STEP_ALL;
            d_ret.vrr_pending_cleanups[0].dpy_id = 0x200U;
            d_ret.vrr_pending_cleanups[1].vrr_pending = true;
            d_ret.vrr_pending_cleanups[1].vrr_steps = KMS_VRR_STEP_AUX;
            d_ret.vrr_pending_cleanups[1].dpy_id = 0x800U;
            d_ret.vrr_pending_cleanups[1].park = (struct nv_rs_modeset_parked_vrr *)ret_aux_park;
            d_ret.vrr_pending_cleanups[2].vrr_pending = true;
            d_ret.vrr_pending_cleanups[2].vrr_steps = KMS_VRR_STEP_ALL;
            d_ret.vrr_pending_cleanups[2].dpy_id = 0x400U;

            tracked_lut_rec = ret_aux_park;
            tracked_lut_rec_frees = 0;
            kms_vrr_retain_pending_cleanups(&d_ret, 0U);
            assert(!d_ret.vrr_pending_cleanups[1].vrr_pending &&
                   d_ret.vrr_pending_cleanups[1].dpy_id == 0U &&
                   d_ret.vrr_pending_cleanups[1].park == (struct nv_rs_modeset_parked_vrr *)ret_aux_park);
            kms_free_vrr_park_slots(&d_ret);
            assert(tracked_lut_rec_frees == 1);
            tracked_lut_rec = NULL;

            for (k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
                if (!nv_rs_retained_vrr_cleanups[k].active ||
                    nv_rs_retained_vrr_cleanups[k].gpu_id != 0x107U)
                    continue;
                ret_found++;
                if (nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x200U) {
                    assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_pending &&
                           nv_rs_retained_vrr_cleanups[k].entry.vrr_steps == KMS_VRR_STEP_RM);
                    saw_ret_200 = true;
                } else if (nv_rs_retained_vrr_cleanups[k].entry.dpy_id == 0x400U) {
                    assert(nv_rs_retained_vrr_cleanups[k].entry.vrr_pending &&
                           nv_rs_retained_vrr_cleanups[k].entry.vrr_steps == KMS_VRR_STEP_ALL);
                    saw_ret_400 = true;
                } else {
                    assert(nv_rs_retained_vrr_cleanups[k].entry.dpy_id != 0x800U);
                }
            }
            assert(ret_found == 2U && saw_ret_200 && saw_ret_400);
            memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));
        }
    }

    /* PRRT_kwDOV-kH5s7GZsVx: Root allocated, Device alloc failed (no buffers/LUTs/channels),
     * close root FREE fails -> retain unconfirmed root on nv_rs_retained_session_list without
     * blocking kms_open_device(), keep it linked on 0x65 retry, and retire only on confirmed FREE. */
    {
        struct nv_rs_kms_device *d_root = calloc(1, sizeof(*d_root));
        struct nv_rs_kms_device *reopen_root = NULL;
        struct nv_rs_kms_retained_session *s_root;
        int free_before;

        INIT_LIST_HEAD(&d_root->link);
        INIT_LIST_HEAD(&d_root->closing_link);
        INIT_LIST_HEAD(&d_root->mem_list);
        INIT_LIST_HEAD(&d_root->retained_vram_list);
        INIT_LIST_HEAD(&d_root->retained_mem_list);
        pthread_mutex_init(&d_root->conn_probe_lock, NULL);
        pthread_mutex_init(&d_root->retained_mem_lock, NULL);
        pthread_mutex_init(&d_root->scanout_bind_lock, NULL);
        pthread_mutex_init(&d_root->commit_lock, NULL);
        d_root->refcount = 1U;
        d_root->gpu_id = 0x108U;
        d_root->h_client = 0xc1d09901U;
        d_root->num_heads = 1U;
        d_root->session_retention = calloc(1, sizeof(*d_root->session_retention));
        d_root->session_retention->dsc_park = calloc(1, 64);
        d_root->root_park = calloc(1, sizeof(*d_root->root_park));
        list_add_tail(&d_root->link, &nv_rs_kms_devices);

        mock_root_free_status = 0x65U;
        kms_close_device(d_root);
        assert(!list_empty(&nv_rs_retained_session_list));
        s_root = container_of(nv_rs_retained_session_list.next,
                              struct nv_rs_kms_retained_session, link);
        assert(s_root->gpu_id == 0x108U && s_root->h_client == 0xc1d09901U &&
               s_root->root_park != NULL);
        assert(!kms_has_unquiesced_retained_session_locked(0x108U));

        /* Retry while RM still returns 0x65: FREE (client, 0, client) sent and record stays linked. */
        rm_free_n = 0;
        free_before = rm_free_n;
        kms_retire_retained_sessions(0x108U, true);
        assert(rm_free_n > free_before &&
               rm_free_roots[free_before] == 0xc1d09901U &&
               rm_free_parents[free_before] == 0U &&
               rm_free_handles[free_before] == 0xc1d09901U);
        assert(!list_empty(&nv_rs_retained_session_list));
        assert(container_of(nv_rs_retained_session_list.next,
                            struct nv_rs_kms_retained_session, link) == s_root);

        /* Reopen through kms_open_device() succeeds while root-only record is still unconfirmed. */
        assert(kms_open_device(0x108U, &reopen_root) == 0 && reopen_root != NULL);
        kms_close_device(reopen_root);

        /* Confirm FREE: FREE (client, 0, client) sent and record is removed. */
        rm_free_n = 0;
        mock_root_free_status = 0U;
        kms_retire_retained_sessions(0x108U, true);
        assert(rm_free_n >= 1 &&
               rm_free_roots[0] == 0xc1d09901U &&
               rm_free_parents[0] == 0U &&
               rm_free_handles[0] == 0xc1d09901U);
        assert(list_empty(&nv_rs_retained_session_list));
    }

    /* PRRT_kwDOV-kH5s7GZsV1: Quiesced VRR overflow (Core idle timed out, NvDisplay FREE confirmed,
     * local retention table full, root FREE failed) must NOT block kms_open_device() and MUST be
     * adopted by the successor while keeping h_client + DMA pinned; genuinely unquiesced VRR
     * overflow (NvDisplay FREE failed too) still returns -EBUSY on kms_open_device() and refuses
     * adoption. */
    {
        struct nv_rs_kms_device *d_q = calloc(1, sizeof(*d_q));
        struct nv_rs_kms_device *reopen_q = NULL;
        struct nv_rs_kms_retained_session *s_q;
        static u8 fake_bar0_q[64];
        bool saw_nvdisp_free = false;
        u32 slot_i;
        int fi;

        for (slot_i = 0; slot_i < NV_RS_KMS_MAX_RETAINED_VRR; slot_i++) {
            nv_rs_retained_vrr_cleanups[slot_i].active = true;
            nv_rs_retained_vrr_cleanups[slot_i].gpu_id = 0x999U;
            nv_rs_retained_vrr_cleanups[slot_i].entry.dpy_id = (1U << (slot_i & 15U));
            nv_rs_retained_vrr_cleanups[slot_i].entry.vrr_pending = true;
        }
        INIT_LIST_HEAD(&d_q->link);
        INIT_LIST_HEAD(&d_q->closing_link);
        INIT_LIST_HEAD(&d_q->mem_list);
        INIT_LIST_HEAD(&d_q->retained_vram_list);
        INIT_LIST_HEAD(&d_q->retained_mem_list);
        pthread_mutex_init(&d_q->conn_probe_lock, NULL);
        pthread_mutex_init(&d_q->retained_mem_lock, NULL);
        pthread_mutex_init(&d_q->scanout_bind_lock, NULL);
        pthread_mutex_init(&d_q->commit_lock, NULL);
        d_q->refcount = 1U;
        d_q->gpu_id = 0x109U;
        d_q->rm_open = true;
        d_q->rm_disp_ready = true;
        d_q->h_client = 0xc1d09902U;
        d_q->num_heads = 1U;
        d_q->hw_channels_ready = true;
        d_q->caps.disp_class = 0xc770U;
        d_q->disp_bar0 = fake_bar0_q;
        d_q->core_pb.cpu_va = fake_bar0_q;
        d_q->core_pb.os_handle = (void *)(uintptr_t)0x9902ULL;
        d_q->heads[0].hw_vrr_dirty = true;
        d_q->heads[0].hw_dpy_id = 0x400U;
        d_q->vrr_pending_cleanups[0].dpy_id = 0x400U;
        d_q->vrr_pending_cleanups[0].vrr_pending = true;
        d_q->vrr_pending_cleanups[0].vrr_steps = KMS_VRR_STEP_ALL;
        d_q->session_retention = calloc(1, sizeof(*d_q->session_retention));
        d_q->session_retention->dsc_park = calloc(1, 64);
        d_q->root_park = calloc(1, sizeof(*d_q->root_park));
        list_add_tail(&d_q->link, &nv_rs_kms_devices);

        /* Core idle times out, NvDisplay FREE succeeds -> quiesced solely via NvDisplay FREE! */
        rm_free_n = 0;
        mock_close_wait_idle_ok = false;
        mock_nvdisp_free_status = 0U;
        mock_root_free_status = 0x65U;
        kms_close_device(d_q);
        mock_close_wait_idle_ok = true;
        for (fi = 0; fi < rm_free_n; fi++) {
            if (rm_free_roots[fi] == 0xc1d09902U &&
                rm_free_handles[fi] == NV_KMS_H_NVDISPLAY)
                saw_nvdisp_free = true;
        }
        assert(saw_nvdisp_free);
        assert(!list_empty(&nv_rs_retained_session_list));
        s_q = container_of(nv_rs_retained_session_list.next,
                           struct nv_rs_kms_retained_session, link);
        assert(s_q->gpu_id == 0x109U && s_q->h_client == 0xc1d09902U &&
               s_q->unquiesced_vrr_count == 1U &&
               (s_q->quiesced_vrr_dpy_mask & 0x400U) != 0U);
        assert(!kms_has_unquiesced_retained_session_locked(0x109U));

        /* Reopen through kms_open_device() succeeds while root FREE still fails, adopting 0x400U
         * while keeping s_q->h_client and s_q->core_pb pinned on nv_rs_retained_session_list! */
        assert(kms_open_device(0x109U, &reopen_q) == 0 && reopen_q != NULL);
        assert(reopen_q->vrr_pending_cleanups[0].dpy_id == 0x400U &&
               reopen_q->vrr_pending_cleanups[0].vrr_pending);
        assert(s_q->unquiesced_vrr_count == 0U && s_q->h_client == 0xc1d09902U &&
               s_q->core_pb.os_handle == (void *)(uintptr_t)0x9902ULL);
        assert(!list_empty(&nv_rs_retained_session_list));
        reopen_q->vrr_pending_cleanups[0].vrr_pending = false;
        reopen_q->vrr_pending_cleanups[0].dpy_id = 0U;
        kms_close_device(reopen_q);

        /* Genuinely unquiesced VRR overflow still blocks kms_open_device() with -EBUSY and refuses adoption. */
        {
            struct nv_rs_kms_device *d_u = calloc(1, sizeof(*d_u));
            struct nv_rs_kms_device *reopen_u = NULL;
            struct nv_rs_kms_device succ_u;
            static u8 fake_bar0_u[64];

            INIT_LIST_HEAD(&d_u->link);
            INIT_LIST_HEAD(&d_u->closing_link);
            INIT_LIST_HEAD(&d_u->mem_list);
            INIT_LIST_HEAD(&d_u->retained_vram_list);
            INIT_LIST_HEAD(&d_u->retained_mem_list);
            pthread_mutex_init(&d_u->conn_probe_lock, NULL);
            pthread_mutex_init(&d_u->retained_mem_lock, NULL);
            pthread_mutex_init(&d_u->scanout_bind_lock, NULL);
            pthread_mutex_init(&d_u->commit_lock, NULL);
            d_u->refcount = 1U;
            d_u->gpu_id = 0x10aU;
            d_u->rm_open = true;
            d_u->rm_disp_ready = true;
            d_u->h_client = 0xc1d09903U;
            d_u->num_heads = 1U;
            d_u->hw_channels_ready = true;
            d_u->caps.disp_class = 0xc770U;
            d_u->disp_bar0 = fake_bar0_u;
            d_u->core_pb.cpu_va = fake_bar0_u;
            d_u->heads[0].hw_vrr_dirty = true;
            d_u->heads[0].hw_dpy_id = 0x800U;
            d_u->vrr_pending_cleanups[0].dpy_id = 0x800U;
            d_u->vrr_pending_cleanups[0].vrr_pending = true;
            d_u->vrr_pending_cleanups[0].vrr_steps = KMS_VRR_STEP_ALL;
            d_u->session_retention = calloc(1, sizeof(*d_u->session_retention));
            d_u->session_retention->dsc_park = calloc(1, 64);
            d_u->root_park = calloc(1, sizeof(*d_u->root_park));
            list_add_tail(&d_u->link, &nv_rs_kms_devices);

            mock_nvdisp_free_status = 0x65U;
            mock_close_wait_idle_ok = false;
            kms_close_device(d_u);
            mock_close_wait_idle_ok = true;
            mock_nvdisp_free_status = 0U;
            assert(kms_has_unquiesced_retained_session_locked(0x10aU));
            assert(kms_open_device(0x10aU, &reopen_u) == -EBUSY && reopen_u == NULL);

            memset(&succ_u, 0, sizeof(succ_u));
            succ_u.gpu_id = 0x10aU;
            succ_u.num_heads = 1U;
            kms_vrr_adopt_retained_cleanups_locked(&succ_u);
            assert(succ_u.vrr_pending_cleanups[0].dpy_id == 0U);
        }

        mock_root_free_status = 0U;
        memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));
        kms_retire_retained_sessions(0x109U, true);
        kms_retire_retained_sessions(0x10aU, true);
        assert(list_empty(&nv_rs_retained_session_list));
    }

    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_close_lut_retain_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-pthread", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True, timeout=15)

    def test_modeset_query_connectors_probes_dpcd_msa_ignore(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        nv0073_macros = "\n".join(
            line
            for line in source.splitlines()
            if line.startswith("#define NV0073_CMD_")
            or line.startswith("#define NV0073_CONN_TYPE_")
            or line.startswith("#define NV_KMS_H_DISP_COMMON ")
        )
        struct_start = source.index("struct nv0073_get_supported_params {")
        struct_end = source.index("struct nv0073_dfp_get_info_params {")
        nv0073_structs = source[struct_start:struct_end]
        funcs = "\n".join(
            [
                extract_function(source, "static noinline bool kms_dp_auxch_xfer_1byte_ex("),
                extract_function(source, "static noinline bool kms_dp_auxch_xfer_1byte(struct nv_rs_kms_device *dev,\n\t\t\t\t\t     u32 dpy_id, u32 addr,\n\t\t\t\t\t     bool is_write, u8 *val)\n{"),
                extract_function(source, "static u32 kms_map_nv0073_connector_type("),
                extract_function(source, "static int kms_query_connectors("),
            ]
        )
        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
#define noinline
#define U32_MAX (~0U)
#define U64_MAX (~0ULL)
#define BIT(n) (1U << (n))
#define min(a, b) ((a) < (b) ? (a) : (b))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define msleep(ms) ((void)(ms))
#define usleep_range(lo, hi) ((void)(lo), (void)(hi))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define NV_RS_KMS_EDID_MAX_BYTES 512U
"""
            + nv0073_macros
            + "\n"
            + nv0073_structs
            + r"""

#define NV_ERR_TIMEOUT         0x00000065U
#define NV_ERR_TIMEOUT_RETRY   0x00000066U
#define NV_RS_KMS_CONN_UNKNOWN 0
#define NV_RS_KMS_CONN_DP      1
#define NV_RS_KMS_CONN_HDMI    2
#define NV_RS_KMS_CONN_EDP     3
#define NV_RS_KMS_CONN_DVI     4
#define NV_RS_KMS_CONN_VGA     5
#define NV_RS_KMS_DP_MSA_FALSE   0U
#define NV_RS_KMS_DP_MSA_TRUE    1U
#define NV_RS_KMS_DP_MSA_UNKNOWN 2U

struct nv_rs_kms_connector_info {
    u32 dpy_id, physical_index, sor_index, possible_heads;
    u8 type, dp_msa_timing_par_ignored, reserved[2], connected, is_dp_mst, internal, display_type;
};
struct nv_rs_kms_gpu_caps { u8 max_sors; };
static int nv_rs_kms_lock = 0;
struct nv_rs_kms_device {
    u32 h_client, num_heads;
    bool rm_disp_ready, has_physical_connectors, connector_probe_ok;
    int conn_probe_lock;
    u64 dsc_teardown_gen;
    u32 dsc_disconnected_mask, vrr_aux_retired_mask, vrr_power_off_retired_mask, dsc_teardown_sink_mask, dsc_teardown_fec_ready_mask, dsc_pending_power_off_mask;
    struct nv_rs_kms_gpu_caps caps;
};

static u8 mock_dpcd7_dpy0 = 0x41U; /* bit 6 set: MSA_TIMING_PAR_IGNORED = 1 */
static u8 mock_dpcd7_dpy1 = 0x01U; /* bit 6 clear: MSA_TIMING_PAR_IGNORED = 0 */
static bool mock_fail_aux_dpy1 = false;
static u32 mock_aux_total_reads = 0U, mock_aux_reads_dpy1 = 0U, mock_aux_reads_dpy2 = 0U;
static u32 kms_virtual_connector_count(struct nv_rs_kms_device *d) { (void)d; return 0; }

static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *p, u32 sz) {
    (void)hc; (void)ho;
    if (cmd == NV0073_CMD_SYSTEM_GET_SUPPORTED) {
        assert(cmd == 0x00730107U && sz == 12U);
        ((struct nv0073_get_supported_params *)p)->display_mask = 0x3U;
        return 0;
    }
    if (cmd == NV0073_CMD_SYSTEM_GET_CONNECT_STATE) {
        assert(cmd == 0x00730108U && sz == 16U);
        ((struct nv0073_get_connect_state_params *)p)->display_mask = 0x3U;
        return 0;
    }
    if (cmd == NV0073_CMD_SPECIFIC_GET_TYPE) {
        assert(cmd == 0x00730240U && sz == 12U);
        ((struct nv0073_specific_get_type_params *)p)->display_type = 2U;
        return 0;
    }
    if (cmd == NV0073_CMD_SPECIFIC_GET_CONNECTOR) {
        struct nv0073_specific_get_connector_data_params *cd = p;
        /* Production NV0073_CTRL_SPECIFIC_GET_CONNECTOR_DATA_PARAMS is 72 B (incl. trailing platform). */
        assert(cmd == 0x00730250U && sz == 72U && sizeof(*cd) == 72U);
        cd->count = 1;
        cd->data[0].index = (cd->display_id == 1U) ? 0U : 1U;
        cd->data[0].type = NV0073_CONN_TYPE_DP_EXT;
        return 0;
    }
    if (cmd == NV0073_CMD_DP_AUXCH_CTRL) {
        u8 *b = (u8 *)p;
        u32 dpy_id = 0, aux_cmd = 0, addr = 0, ret_sz = 1U, reply = 0U;
        assert(cmd == 0x00731341U && sz == 48U);
        memcpy(&dpy_id, b + 0x04, 4);
        memcpy(&aux_cmd, b + 0x0c, 4);
        memcpy(&addr, b + 0x10, 4);
        assert(aux_cmd == 0x09U); /* native AUX read */
        assert(addr == 0x00007U);
        assert(dpy_id == 1U || dpy_id == 2U);
        mock_aux_total_reads++;
        if (dpy_id == 1U) {
            mock_aux_reads_dpy1++;
            if (mock_fail_aux_dpy1)
                return 0x56U;
            b[0x14] = mock_dpcd7_dpy0;
        } else {
            mock_aux_reads_dpy2++;
            b[0x14] = mock_dpcd7_dpy1;
        }
        memcpy(b + 0x24, &ret_sz, 4);
        memcpy(b + 0x28, &reply, 4);
        return 0;
    }
    return 0x56U;
}
"""
        )
        cases = r"""
int main(void) {
    struct nv_rs_kms_device dev = {
        .h_client = 0xc1d00001U, .num_heads = 4, .rm_disp_ready = true, .caps = { .max_sors = 4 }
    };
    struct nv_rs_kms_connector_info conns[4];
    u32 count = 0;

    assert(kms_query_connectors(&dev, conns, 4, &count) == 0);
    assert(count == 2);
    assert(mock_aux_total_reads == 2U && mock_aux_reads_dpy1 == 1U && mock_aux_reads_dpy2 == 1U);
    assert(conns[0].dpy_id == 1U && conns[0].type == NV_RS_KMS_CONN_DP && conns[0].dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);
    assert(conns[1].dpy_id == 2U && conns[1].type == NV_RS_KMS_CONN_DP && conns[1].dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_FALSE);

    /* DPCD AUX read failure must yield NV_RS_KMS_DP_MSA_UNKNOWN (2), not confirmed 0. */
    mock_fail_aux_dpy1 = true;
    assert(kms_query_connectors(&dev, conns, 4, &count) == 0);
    assert(count == 2);
    assert(conns[0].dpy_id == 1U && conns[0].dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN);
    assert(conns[1].dpy_id == 2U && conns[1].dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_FALSE);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_dp_msa_probe_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_alloc_memory_retains_vram_token_on_rm_unwind_failure(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static bool kms_bind_fb_ctxdma("),
                extract_function(source, "static struct nv_rs_kms_memory *\nkms_alloc_memory_internal("),
                extract_function(source, "static struct nv_rs_kms_memory *kms_alloc_memory("),
            ]
        )
        harness = r"""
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
typedef int64_t atomic64_t;
#define GFP_KERNEL 0
#define __GFP_ZERO 0
#define __GFP_NOWARN 0
#define MAX_ORDER 10U
#define NV_RS_KMS_ALLOC_FORCE_SYSMEM (1U << 31)
#define PAGE_SHIFT 12
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(x) (((x) + PAGE_SIZE - 1ULL) & ~(PAGE_SIZE - 1ULL))
#define NV_RS_KMS_MAX_HEADS 2
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_SUBDEVICE 0x80002U
#define NV_KMS_H_CORE_CH 0x80020U
#define NV_KMS_H_WIN_CH_BASE 0x80030U
#define NV_KMS_H_FB_MEM_BASE 0x80080U
#define NV_KMS_H_FB_CTX_BASE 0x80090U
#define kzalloc(sz, fl) mock_kzalloc((sz), (fl))
#define kvcalloc(n, sz, fl) calloc((n), (sz))
#define kfree free
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define pr_warn(...) ((void)0)
#define atomic64_inc_return(p) (++(*(p)))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static bool mock_fail_park_kzalloc = false;
static int mock_vram_alloc_calls = 0;
struct nv_rs_modeset_parked_vram { u32 gpu_id; u32 h_client; u64 token; struct list_head link; };
static void *mock_kzalloc(size_t sz, int fl) {
    (void)fl;
    if (mock_fail_park_kzalloc && sz == sizeof(struct nv_rs_modeset_parked_vram))
        return NULL;
    return calloc(1, sz);
}
struct page { int dummy; };
struct nv_rs_modeset_vram_alloc { u64 vram_offset, size, token, bar1_phys; u32 pte_kind; };
struct nv_rs_kms_memory {
    u64 handle_id, size, vram_offset, vram_token, bar1_phys, bar1_cookie;
    u32 page_count, rm_mem_handle, rm_ctxdma_handle, refcount;
    u8 block_linear, compressible, is_vidmem, no_scanout;
    bool bar1_revoked, bar1_zap_done;
    struct page **pages;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    struct nv_rs_modeset_parked_vram *vram_park;
    u32 fb_slot;
    u8 scanout_vram_valid;
};
struct nv_rs_kms_gpu_caps { u64 bar1_phys; u32 generic_page_kind, window_channel_class; };
struct nv_rs_kms_device {
    u32 gpu_id, h_client;
    bool rm_open, rm_disp_ready, hw_channels_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
    struct list_head mem_list;
    u64 bar1_revoke_epoch;
    struct list_head retained_vram_list;
    int fb_slot_ida;
};
static inline int ida_alloc_range(int *ida, unsigned int min, unsigned int max, int gfp) {
    (void)max; (void)gfp;
    if (*ida < (int)min) *ida = (int)min;
    return (*ida)++;
}
static inline void ida_free(int *ida, unsigned int id) { (void)ida; (void)id; }
/* #1272 dynamic BAR1 / sysmem-handle hooks referenced by the extracted code. */
#define READ_ONCE(x) (x)
static void kms_init_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
static int nv_rs_modeset_bar1_map(u32 g, u64 o, u64 s, u64 *p, u64 *c) { (void)g;(void)o;(void)s;(void)p;(void)c; return -1; }
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static int kms_attach_sysmem_rm_handle(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) { (void)d; (void)e; return -1; }

static int nv_rs_kms_lock = 0;
static atomic64_t nv_rs_kms_handle_gen = 1;
static u32 max_alloc_mb = 64;
static u64 mock_next_token = 0x5555ULL;
static u32 mock_rm_free_status = 0U;
static int mock_vram_free_calls = 0;
static u64 mock_last_freed_token = 0ULL;

static u32 kms_rm_alloc_sized(u32 hc, u32 hp, u32 hn, u32 cl, void *p, u32 sz) {
    (void)hc;(void)hp;(void)hn;(void)cl;(void)p;(void)sz;
    return 0x56U; /* Force BAR1-constrained nv_rs_modeset_vram_alloc fallback */
}
static int nv_rs_modeset_query_rm_mem(u32 hc, u32 hm, struct nv_rs_modeset_vram_alloc *q) { (void)hc;(void)hm;(void)q; return -1; }
static int nv_rs_modeset_vram_bar1_info(u32 g, u64 o, u64 s, u64 *b) { (void)g;(void)o;(void)s;(void)b; return -1; }
static bool kms_rm_free_confirmed(u32 hc, u32 hp, u32 ho) {
    (void)hc; (void)hp; (void)ho;
    return mock_rm_free_status == 0U || mock_rm_free_status == 0x57U;
}
static void kms_rm_free(u32 hc, u32 hp, u32 ho) { (void)kms_rm_free_confirmed(hc, hp, ho); }
static int nv_rs_modeset_vram_alloc(u32 g, u64 sz, u64 al, u32 fl, struct nv_rs_modeset_vram_alloc *va) {
    (void)g;(void)al;(void)fl;
    mock_vram_alloc_calls++;
    va->vram_offset = 0x200000ULL; va->size = sz; va->token = mock_next_token++; va->bar1_phys = 0xe0200000ULL; va->pte_kind = 0U;
    return 0;
}
static void nv_rs_modeset_vram_free(u32 g, u64 tok) { (void)g; mock_vram_free_calls++; mock_last_freed_token = tok; }
static int nv_rs_modeset_gsp_register_mem(u32 g, u32 c, u32 d, u32 h, u32 cl, u64 a, u64 s, u32 k, u32 f) {
    (void)g;(void)c;(void)d;(void)h;(void)cl;(void)a;(void)s;(void)k;(void)f; return 0;
}
static int nv_rs_modeset_gsp_alloc_ctxdma(u32 g, u32 c, u32 d, u32 s, u32 h, u32 m, u32 f, u64 o, u64 l) {
    (void)g;(void)c;(void)d;(void)s;(void)h;(void)m;(void)f;(void)o;(void)l; return -1; /* Trigger unwind */
}
static int nv_rs_modeset_gsp_bind_ctxdma(u32 g, u32 c, u32 ch, u32 h) { (void)g;(void)c;(void)ch;(void)h; return 0; }
static struct page mock_page = { 0 };
static int mock_alloc_page_calls = 0;
static struct page *alloc_page(int fl) { (void)fl; mock_alloc_page_calls++; return &mock_page; }
static unsigned int get_order(unsigned long size) {
    unsigned int order = 0;
    unsigned long pages = (size + PAGE_SIZE - 1ULL) >> PAGE_SHIFT;
    while ((1UL << order) < pages) order++;
    return order;
}
static struct page *alloc_pages(int fl, unsigned int order) { (void)fl; (void)order; return NULL; }
static void split_page(struct page *p, unsigned int order) { (void)p; (void)order; }
static void __free_page(struct page *p) { (void)p; }
static void kms_free_memory_entry(struct nv_rs_kms_device *d, struct nv_rs_kms_mem_entry *e) { (void)d; free(e); }
"""
        cases = r"""
int main(void) {
    struct nv_rs_kms_device dev;
    memset(&dev, 0, sizeof(dev));
    INIT_LIST_HEAD(&dev.mem_list);
    INIT_LIST_HEAD(&dev.retained_vram_list);
    dev.gpu_id = 0x100U; dev.h_client = 0xc1d00001U;
    dev.rm_open = true; dev.rm_disp_ready = true;
    dev.caps.bar1_phys = 0xe0000000ULL; dev.caps.window_channel_class = 0xc77eU;

    /* 1. Clean RM child-free unwind frees VRAM token immediately and leaves retained_vram_list empty. */
    mock_rm_free_status = 0U;
    assert(kms_alloc_memory(&dev, 65536ULL, 0, 0, 0) == NULL);
    assert(mock_vram_free_calls == 1 && mock_last_freed_token == 0x5555ULL);
    assert(list_empty(&dev.retained_vram_list));

    /* 2. Failed RM child-free unwind via kms_alloc_memory() (NULL out_retained_vram_token)
     * MUST NOT free the VRAM token yet and MUST record it on dev.retained_vram_list! */
    mock_rm_free_status = 0x56U;
    assert(kms_alloc_memory(&dev, 65536ULL, 0, 0, 0) == NULL);
    assert(mock_vram_free_calls == 1);
    assert(!list_empty(&dev.retained_vram_list));
    struct nv_rs_kms_mem_entry *rec = container_of(dev.retained_vram_list.next, struct nv_rs_kms_mem_entry, link);
    assert(rec->mem.vram_token == 0x5556ULL);
    assert(rec->vram_park != NULL);
    free(rec->vram_park);
    free(rec);

    /* 3. Under OOM before nv_rs_modeset_vram_alloc (cannot reserve parking record),
     * scanout allocation MUST abort with NULL (-ENOMEM) without calling
     * nv_rs_modeset_vram_alloc or falling through to page-backed sysmem. */
    int alloc_before = mock_vram_alloc_calls;
    mock_alloc_page_calls = 0;
    mock_fail_park_kzalloc = true;
    assert(kms_alloc_memory(&dev, 65536ULL, 0, 0, 0) == NULL);
    assert(mock_vram_alloc_calls == alloc_before);
    assert(mock_alloc_page_calls == 0);
    mock_fail_park_kzalloc = false;
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_alloc_retain_vram_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_exit_drains_and_parks_vrr_cleanups(self):
        """Compile real VRR exit drain + core parking/reclaim code from modeset & nvidia_rs."""
        modeset_src = (ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c").read_text()
        core_src = (ROOT / "kernel-open/nvidia/modeset_iface_exports.c").read_text()

        # Verify nv_rs_modeset_exit calls kms_vrr_drain_and_park_at_exit() and kms_park_retained_luts_at_exit().
        exit_fn = extract_function(modeset_src, "static void __exit nv_rs_modeset_exit(")
        self.assertIn("kms_vrr_drain_and_park_at_exit();", exit_fn)
        self.assertIn("kms_park_retained_luts_at_exit();", exit_fn)
        self.assertLess(
            exit_fn.index("kms_park_retained_luts_at_exit();"),
            exit_fn.index("kms_vrr_drain_and_park_at_exit();"),
        )
        self.assertNotIn("memset(nv_rs_retained_vrr_cleanups", exit_fn)

        core_funcs = "\n\n".join(
            [
                extract_function(core_src, "void nv_rs_modeset_vram_park_rec("),
                extract_function(core_src, "static void nv_rs_modeset_sysmem_release_rec("),
                extract_function(core_src, "void nv_rs_modeset_sysmem_park_rec("),
                extract_function(core_src, "void nv_rs_modeset_root_park_rec("),
                extract_function(core_src, "static void nv_rs_modeset_root_clear_client("),
                extract_function(core_src, "void nv_rs_modeset_vrr_park_rec("),
                extract_function(core_src, "bool nv_rs_modeset_vrr_take_one_ready("),
                extract_function(core_src, "bool nv_rs_modeset_vrr_has_unquiesced("),
                extract_function(core_src, "bool nv_rs_modeset_vrr_has_ready("),
                extract_function(core_src, "bool nv_rs_modeset_vrr_has_parked_dpy("),
                extract_function(core_src, "void nv_rs_modeset_vrr_cancel_power_off("),
                extract_function(core_src, "static bool nv_rs_modeset_rm_free_client("),
                extract_function(core_src, "static void nv_rs_modeset_vrr_unblock_client("),
                extract_function(core_src, "static u32 nv_rs_modeset_release_client_buffers("),
                extract_function(core_src, "static u32 nv_rs_modeset_vrr_settle_gpu("),
                extract_function(core_src, "void nv_rs_modeset_dma_park("),
                extract_function(core_src, "u32 nv_rs_modeset_dma_reclaim("),
                extract_function(core_src, "void nv_rs_modeset_dma_release_client("),
                extract_function(core_src, "void nv_rs_modeset_dma_drain("),
            ]
        )
        modeset_funcs = "\n\n".join(
            [
                extract_function(modeset_src, "static bool kms_rm_alloc_disp_common("),
                extract_function(modeset_src, "static bool kms_vrr_slot_in_use("),
                extract_function(modeset_src, "static int kms_vrr_dpy_head_ownership("),
                extract_function(modeset_src, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_find_pending_cleanup("),
                extract_function(modeset_src, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_alloc_cleanup_slot("),
                extract_function(modeset_src, "static u32 kms_vrr_count_free_cleanup_slots("),
                extract_function(modeset_src, "static u32 kms_vrr_count_reserved_head_slots("),
                extract_function(modeset_src, "static void kms_vrr_clear_slot_keep_park("),
                extract_function(modeset_src, "static void kms_retained_session_free_if_empty_locked("),
                extract_function(modeset_src, "static bool kms_vrr_drain_slot("),
                extract_function(modeset_src, "static bool kms_vrr_has_retained_dpy_locked("),
                extract_function(modeset_src, "static int kms_vrr_drain_dpy_vrr_only("),
                extract_function(modeset_src, "static void kms_vrr_drain_all_pending_cleanups("),
                extract_function(modeset_src, "static bool kms_vrr_retain_slot_locked("),
                extract_function(modeset_src, "static bool kms_vrr_adopt_slot_locked("),
                extract_function(modeset_src, "static void kms_dp_adopt_retained_cleanups_locked("),
                extract_function(modeset_src, "static void kms_vrr_adopt_retained_cleanups_locked("),
                extract_function(modeset_src, "static void kms_vrr_reclaim_parked_locked("),
                extract_function(modeset_src, "static bool kms_park_vram_slot("),
                extract_function(modeset_src, "static void kms_free_retained_luts("),
                extract_function(modeset_src, "static void kms_retire_retained_luts("),
                extract_function(modeset_src, "static bool kms_vrr_prepare_park_rec("),
                extract_function(modeset_src, "static bool kms_vrr_park_slot("),
                extract_function(modeset_src, "static void kms_park_dsc_power_off_masks("),
                extract_function(modeset_src, "static void kms_release_sysmem_pages("),
                extract_function(modeset_src, "static void kms_release_sysmem_dma("),
                extract_function(modeset_src, "static void kms_release_retained_mem_list("),
                extract_function(modeset_src, "static void kms_park_retained_sysmem_list("),
                extract_function(modeset_src, "static void kms_vrr_release_or_park_temp_root("),
                extract_function(modeset_src, "static bool kms_has_ready_exit_cleanup_locked("),
                extract_function(modeset_src, "static void kms_add_drain_gpu("),
                extract_function(modeset_src, "static void kms_vrr_exit_drain_gpu("),
                extract_function(modeset_src, "static void kms_park_retained_luts_at_exit("),
                extract_function(modeset_src, "static void kms_park_retained_session("),
                extract_function(modeset_src, "static void kms_vrr_drain_and_park_at_exit("),
                exit_fn,
            ]
        )

        harness = r"""
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

#define NV_RS_KMS_MAX_GPUS 32U
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_MAX_CONNECTORS 16U
#define NV_RS_KMS_MAX_RETAINED_VRR 32U
#define KMS_VRR_STEP_RM  (1U << 0)
#define KMS_VRR_STEP_AUX (1U << 1)
#define KMS_VRR_STEP_ALL (KMS_VRR_STEP_RM | KMS_VRR_STEP_AUX)
#define NV_RS_MODESET_MAX_PARKED_ROOTS 32U
#define NV_KMS_H_DEVICE 0x00080001U
#define NV_KMS_H_SUBDEVICE 0x00080002U
#define NV_KMS_H_DISP_COMMON 0x00080003U
#define NV_RS_RM_OP_FREE 0x00U
#define GFP_KERNEL 0
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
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

struct nv_rs_kms_mode_timings { u32 pixel_clock_khz; };
struct nv_rs_modeset_dma_buf { void *cpu_va; u64 dma_addr; u64 size; void *os_handle; bool retained; };
struct nv_rs_retained_dma {
    struct nv_rs_modeset_dma_buf buf;
    u32 gpu_id;
    u32 h_client;
    struct list_head link;
};
struct nv_rs_modeset_dma_handle {
    u32 gpu_id;
    struct nv_rs_retained_dma *park;
};
struct nv_rs_modeset_parked_vram {
    u32 gpu_id;
    u32 h_client;
    u64 token;
    struct list_head link;
};
struct page { int dummy; };
struct sg_table { int dummy; };
struct device { int refs; };
#define DMA_TO_DEVICE 1
static int mock_dma_unmap_sgt_calls = 0;
static int mock_sg_free_calls = 0;
static int mock_put_device_calls = 0;
static int mock_put_page_calls = 0;
static int mock_release_pin_calls = 0;
static struct device *mock_expect_dma_dev = NULL;
static struct sg_table *mock_expect_dma_sgt = NULL;
static int mock_expect_dma_dir = DMA_TO_DEVICE;
static struct page *mock_expect_page = NULL;
static u64 mock_expect_pin_token = 0ULL;
enum mock_rel_ev {
    REL_EV_DMA_UNMAP = 1,
    REL_EV_SG_FREE = 2,
    REL_EV_PUT_DEV = 3,
    REL_EV_PUT_PAGE = 4,
    REL_EV_PIN = 5,
};
static int mock_rel_events[32];
static u32 mock_rel_n = 0U;
static void mock_rel_record(int ev) {
    if (mock_rel_n < 32U)
        mock_rel_events[mock_rel_n++] = ev;
}
static int mock_rel_first_index(int ev) {
    for (u32 i = 0; i < mock_rel_n; i++) {
        if (mock_rel_events[i] == ev)
            return (int)i;
    }
    return -1;
}
static void *mock_sysmem_track[4] = { NULL, NULL, NULL, NULL };
static u32 mock_sysmem_frees[4] = { 0U, 0U, 0U, 0U };
static bool mock_sysmem_is_freed(const void *p) {
    if (!p) return false;
    for (u32 i = 0; i < 4U; i++) {
        if (mock_sysmem_track[i] == p && mock_sysmem_frees[i] > 0U)
            return true;
    }
    return false;
}
static inline void dma_unmap_sgtable(struct device *dev, struct sg_table *sgt, int dir, unsigned long attrs) {
    assert(!mock_sysmem_is_freed(sgt));
    if (mock_expect_dma_dev != NULL) {
        assert(dev == mock_expect_dma_dev);
        assert(sgt == mock_expect_dma_sgt);
        assert(dir == mock_expect_dma_dir);
        assert(attrs == 0UL);
    }
    mock_rel_record(REL_EV_DMA_UNMAP);
    mock_dma_unmap_sgt_calls++;
}
static inline void sg_free_table(struct sg_table *sgt) {
    assert(!mock_sysmem_is_freed(sgt));
    if (mock_expect_dma_sgt != NULL)
        assert(sgt == mock_expect_dma_sgt);
    mock_rel_record(REL_EV_SG_FREE);
    mock_sg_free_calls++;
}
static inline void put_device(struct device *dev) {
    assert(dev && dev->refs > 0);
    if (mock_expect_dma_dev != NULL)
        assert(dev == mock_expect_dma_dev);
    dev->refs--;
    mock_rel_record(REL_EV_PUT_DEV);
    mock_put_device_calls++;
}
static inline void put_page(struct page *p) {
    if (mock_expect_page != NULL)
        assert(p == mock_expect_page);
    mock_rel_record(REL_EV_PUT_PAGE);
    mock_put_page_calls++;
}
static void mock_sysmem_note_free(void *p) {
    if (!p) return;
    for (u32 i = 0; i < 4U; i++) {
        if (mock_sysmem_track[i] == p)
            mock_sysmem_frees[i]++;
    }
}
static inline void kvfree(void *p) { mock_sysmem_note_free(p); free(p); }
static inline void nv_rs_rmapi_os_release_kms_pages(u64 tok) {
    if (mock_expect_pin_token != 0ULL)
        assert(tok == mock_expect_pin_token);
    mock_rel_record(REL_EV_PIN);
    mock_release_pin_calls++;
}
struct nv_rs_modeset_parked_sysmem {
    u32 gpu_id;
    u32 h_client;
    struct page **pages;
    u32 page_count;
    u64 sysmem_pin_token;
    struct sg_table *sysmem_dma_sgt;
    struct device *sysmem_dma_dev;
    struct list_head link;
};
struct nv_rs_modeset_parked_root {
    u32 gpu_id;
    u32 h_client;
    struct list_head link;
};
struct nv_rs_rm_free_cmd { u32 op, pad, h_root, h_parent, h_old, status; };
struct nv_rs_modeset_parked_vrr {
    u32 gpu_id, h_client, head, vrr_head, dpy_id, sor_proto;
    u8 vrr_pending, power_off_pending, has_vrr_head, vrr_steps;
    u32 dsc_sink_mask, dsc_fec_mask, dsc_fec_ready_mask, dsc_power_off_mask;
    struct nv_rs_kms_mode_timings mode;
    struct list_head link;
};
struct nv_rs_kms_vrr_cleanup {
    bool vrr_pending, power_off_pending, has_vrr_head;
    u8 vrr_steps;
    u32 vrr_head, head, dpy_id, sor_proto;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_modeset_parked_vrr *park;
};
struct nv_rs_kms_retained_vrr_cleanup {
    bool active;
    u32 gpu_id;
    struct nv_rs_kms_vrr_cleanup entry;
};
struct nv_rs_kms_memory {
    u64 vram_token;
    struct page **pages;
    u32 page_count;
    u64 sysmem_pin_token;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    struct nv_rs_modeset_parked_vram *vram_park;
    struct nv_rs_modeset_parked_sysmem *sysmem_park;
    struct sg_table *sysmem_dma_sgt;
    struct device *sysmem_dma_dev;
};
struct nv_rs_kms_retained_luts {
    struct list_head link;
    u32 gpu_id;
    u32 h_client;
    bool retiring;
    bool root_confirmed;
    u64 retire_gen;
    struct nv_rs_modeset_dma_buf bufs[NV_RS_KMS_MAX_HEADS];
    u64 vram_tokens[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_parked_vram *vram_parks[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_parked_root *root_park;
    struct list_head retained_vram_list;
};
struct nv_rs_kms_retained_session {
    struct list_head link;
    bool retiring;
    u32 gpu_id, h_client;
    u32 unquiesced_sink_mask, unquiesced_fec_mask, unquiesced_fec_ready_mask, unquiesced_power_off_mask;
    u32 quiesced_vrr_dpy_mask;
    u32 unquiesced_vrr_count;
    struct nv_rs_kms_vrr_cleanup unquiesced_vrr[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_modeset_parked_vrr *dsc_park;
    struct nv_rs_modeset_parked_root *root_park;
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_mem_list;
};
struct nv_rs_kms_head_state {
    bool hw_active, hw_detach_pending, hw_detach_power_off_pending, hw_switch_pending, hw_boot_route_restored;
    bool hw_vrr_enabled, hw_vrr_dirty;
    u32 hw_dpy_id, hw_pending_cleanup_dpy_mask;
};
struct nv_rs_kms_device {
    u32 gpu_id, h_client, num_heads, core_put;
    bool rm_disp_ready, hw_channels_ready;
    void *disp_bar0;
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_disconnected_mask, vrr_power_off_retired_mask, dsc_pending_power_off_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_modeset_parked_vrr *dsc_park;
    struct nv_rs_modeset_parked_root *root_park;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_vrr_cleanup vrr_pending_cleanups[NV_RS_KMS_MAX_CONNECTORS];
};
#define NV_RS_KMS_MAX_RETAINED_DSC 8U
struct nv_rs_kms_retained_dsc_cleanup {
    bool active;
    u32 gpu_id, sink_mask, fec_mask, fec_ready_mask, power_off_mask;
    struct nv_rs_modeset_parked_vrr *park;
};
static struct nv_rs_kms_retained_dsc_cleanup nv_rs_retained_dsc_cleanups[NV_RS_KMS_MAX_RETAINED_DSC];
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *dev) {
    return dev->dsc_teardown_sink_mask | dev->dsc_teardown_fec_mask | dev->dsc_teardown_fec_ready_mask;
}
static bool kms_vrr_is_power_off_retired(const struct nv_rs_kms_device *dev, u32 dpy_id) {
    return ((dev->dsc_disconnected_mask | dev->vrr_power_off_retired_mask) & dpy_id) != 0U;
}
static void kms_dp_retain_masks_locked(u32 gpu_id, u32 sink_mask, u32 fec_mask,
                                       u32 fec_ready_mask, u32 power_off_mask,
                                       struct nv_rs_modeset_parked_vrr **park_slot) {
    if ((sink_mask | fec_mask | fec_ready_mask | power_off_mask) == 0U)
        return;
    for (u32 i = 0; i < NV_RS_KMS_MAX_RETAINED_DSC; i++) {
        struct nv_rs_kms_retained_dsc_cleanup *r = &nv_rs_retained_dsc_cleanups[i];
        if (r->active && r->gpu_id == gpu_id) {
            r->sink_mask |= sink_mask;
            r->fec_mask |= fec_mask;
            r->fec_ready_mask |= fec_ready_mask;
            r->power_off_mask |= power_off_mask;
            if (!r->park && park_slot && *park_slot) {
                r->park = *park_slot;
                *park_slot = NULL;
            }
            return;
        }
    }
    for (u32 i = 0; i < NV_RS_KMS_MAX_RETAINED_DSC; i++) {
        struct nv_rs_kms_retained_dsc_cleanup *r = &nv_rs_retained_dsc_cleanups[i];
        if (!r->active) {
            r->active = true;
            r->gpu_id = gpu_id;
            r->sink_mask = sink_mask;
            r->fec_mask = fec_mask;
            r->fec_ready_mask = fec_ready_mask;
            r->power_off_mask = power_off_mask;
            if (park_slot && *park_slot) {
                r->park = *park_slot;
                *park_slot = NULL;
            }
            return;
        }
    }
}
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *dev);

static int nv_rs_parked_vrr_lock = 0;
static int nv_rs_retained_dma_lock = 0;
static int nv_rs_kms_lock = 0;
static bool mock_oom = false;
static u32 mock_kzalloc_calls = 0U;
static inline void mutex_lock(int *m) { (void)m; }
static inline void mutex_unlock(int *m) { (void)m; }
static inline void *kzalloc(size_t s, int f) {
    (void)f;
    mock_kzalloc_calls++;
    return mock_oom ? NULL : calloc(1, s);
}
static void *mock_tracked_kfree_ptr = NULL;
static u32 mock_tracked_kfree_hits = 0U;
static void *mock_root_park_track[40];
static u8 mock_root_park_frees[40];
static inline void kfree(void *p) {
    if (p && p == mock_tracked_kfree_ptr)
        mock_tracked_kfree_hits++;
    if (p) {
        for (u32 i = 0; i < 40U; i++) {
            if (mock_root_park_track[i] == p)
                mock_root_park_frees[i]++;
        }
    }
    mock_sysmem_note_free(p);
    free(p);
}
static inline bool nvdisp_pb_wait_idle(void *c, u32 put) { (void)c; (void)put; return true; }
static inline void usleep_range(unsigned long a, unsigned long b) { (void)a; (void)b; }
static inline void pr_info(const char *fmt, ...) { (void)fmt; }
static inline void pr_warn(const char *fmt, ...) { (void)fmt; }
static inline void pr_err(const char *fmt, ...) { (void)fmt; }
static inline void pr_warn_ratelimited(const char *fmt, ...) { (void)fmt; }

/* Minimal module-exit stubs so production nv_rs_modeset_exit() compiles and executes directly
 * (PRRT_kwDOV-kH5s7E2_1g). */
#define __exit
static struct { struct { struct { void *parent; } kobj; } mkobj; } mock_this_module;
#define THIS_MODULE (&mock_this_module)
static bool nv_rs_sysfs_nvidia_modeset_linked = false;
static bool nv_rs_modeset_compat_registered = false;
static int nv_rs_modeset_compat_misc = 0;
static int nv_rs_modeset_misc = 0;
static void *nv_rs_kms_wq = NULL;
static int mock_exit_bar1_unreg = 0, mock_exit_cb_unreg = 0, mock_exit_sysfs_rm = 0;
static int mock_exit_misc_dereg = 0, mock_exit_wq_destroy = 0, mock_exit_retire_sess = 0;
static void nv_rs_modeset_register_bar1_revoke(void *fn) { assert(fn == NULL); mock_exit_bar1_unreg++; }
static void nv_rs_modeset_set_callbacks(void *cb) { assert(cb == NULL); mock_exit_cb_unreg++; }
static void sysfs_remove_link(void *p, const char *n) { (void)p; (void)n; mock_exit_sysfs_rm++; }
static void kms_retire_retained_sessions(u32 g, bool b) { (void)g; (void)b; mock_exit_retire_sess++; }
static void misc_deregister(int *m) { (void)m; mock_exit_misc_dereg++; }
static void destroy_workqueue(void *wq) { (void)wq; mock_exit_wq_destroy++; }

static LIST_HEAD(nv_rs_retained_dma_list);
static LIST_HEAD(nv_rs_retained_vram_list);
static LIST_HEAD(nv_rs_retained_sysmem_list);
static LIST_HEAD(nv_rs_parked_vrr_list);
static LIST_HEAD(nv_rs_parked_root_list);
static struct nv_rs_kms_retained_vrr_cleanup nv_rs_retained_vrr_cleanups[NV_RS_KMS_MAX_RETAINED_VRR];
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_retained_lut_list);

static int mock_open_gpu_rc = 0;
static u32 mock_rm_alloc_fail_class = 0U;
static u32 mock_rm_free_status_val = 0U;
static u32 mock_rm_free_op_status = 0U;
static u32 mock_rm_free_op_seq[8];
static u32 mock_rm_free_op_seq_len = 0U;
static u32 mock_rm_free_op_seq_idx = 0U;
static u32 mock_rm_free_op_calls = 0U;
static u32 mock_rm_free_op_expect_client = 0U;
static bool mock_rm_free_op_no_write = false;
static int mock_find_dev_inst_rc = 0;
static u32 mock_fail_vrr_dpy = 0U;
static bool mock_fail_vrr_all = false;
static bool mock_fail_power_off = false;
static u32 mock_quiesced_gpu = 0U;
static int mock_vrr_teardown_calls = 0;
static int mock_pwr_off_calls = 0;
static int mock_open_gpu_calls = 0;
static int mock_close_gpu_calls = 0;
static int mock_dma_free_calls = 0;
static void *mock_dma_freed_handles[128];
static int mock_retained_slots_held = 0;
static int mock_vram_free_calls = 0;
static u64 mock_vram_freed_tokens[128];
static u32 next_temp_client = 0xc1d10001U;

static struct nv_rs_modeset_dma_buf make_mock_dma_buf(u32 gpu_id) {
    struct nv_rs_modeset_dma_handle *h = calloc(1, sizeof(*h));
    h->gpu_id = gpu_id;
    h->park = calloc(1, sizeof(*h->park));
    mock_retained_slots_held++;
    struct nv_rs_modeset_dma_buf b;
    memset(&b, 0, sizeof(b));
    b.os_handle = h;
    b.retained = true;
    return b;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {
    if (!b || !b->os_handle) return;
    struct nv_rs_modeset_dma_handle *h = (struct nv_rs_modeset_dma_handle *)b->os_handle;
    if (mock_dma_free_calls < 128)
        mock_dma_freed_handles[mock_dma_free_calls] = h;
    b->os_handle = NULL;
    free(h->park);
    free(h);
    if (b->retained) {
        b->retained = false;
        mock_retained_slots_held--;
    }
    mock_dma_free_calls++;
}
static void nv_rs_modeset_vram_free(u32 gpu_id, u64 token) {
    (void)gpu_id;
    if (mock_vram_free_calls < 128)
        mock_vram_freed_tokens[mock_vram_free_calls] = token;
    mock_vram_free_calls++;
}
static bool nv_rs_dma_gpu_quiesced(u32 gpu_id) {
    return mock_quiesced_gpu != 0U && mock_quiesced_gpu == gpu_id;
}
static bool nv_rs_dma_gpu_take_quiesced(u32 gpu_id) {
    if (mock_quiesced_gpu != 0U && mock_quiesced_gpu == gpu_id) {
        mock_quiesced_gpu = 0U;
        return true;
    }
    return false;
}
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
static void kms_release_retained_sessions_for_root(u32 gpu_id, u32 h_client) {
    (void)gpu_id; (void)h_client;
}
struct mock_rm_free_req {
    u32 h_root, h_parent, h_old;
};
static struct mock_rm_free_req mock_rm_free_reqs[128];
static u32 mock_rm_free_req_n = 0U;
static bool mock_rm_free_req_record = false;
static bool mock_rm_free_fail_odd_client = false;

static void nv_rs_modeset_op(void *sp, void *ops_cmd) {
    struct nv_rs_rm_free_cmd *cmd = (struct nv_rs_rm_free_cmd *)ops_cmd;
    (void)sp;
    assert(cmd->op == NV_RS_RM_OP_FREE);
    if (mock_rm_free_op_expect_client != 0U) {
        assert(cmd->h_root == mock_rm_free_op_expect_client);
        assert(cmd->h_old == mock_rm_free_op_expect_client);
        assert(cmd->h_parent == 0U);
    }
    if (mock_rm_free_req_record && mock_rm_free_req_n < 128U) {
        mock_rm_free_reqs[mock_rm_free_req_n].h_root = cmd->h_root;
        mock_rm_free_reqs[mock_rm_free_req_n].h_parent = cmd->h_parent;
        mock_rm_free_reqs[mock_rm_free_req_n].h_old = cmd->h_old;
        mock_rm_free_req_n++;
    }
    mock_rm_free_op_calls++;
    if (mock_rm_free_op_no_write)
        return;
    if (mock_rm_free_fail_odd_client)
        cmd->status = (cmd->h_root & 1U) ? 0x65U : 0U;
    else if (mock_rm_free_op_seq_idx < mock_rm_free_op_seq_len)
        cmd->status = mock_rm_free_op_seq[mock_rm_free_op_seq_idx++];
    else
        cmd->status = mock_rm_free_op_status;
}
static int nv_rs_modeset_open_gpu(u32 gpu_id, void *sp) {
    (void)gpu_id; (void)sp;
    mock_open_gpu_calls++;
    return mock_open_gpu_rc;
}
static void nv_rs_modeset_close_gpu(u32 gpu_id, void *sp) {
    (void)gpu_id; (void)sp;
    mock_close_gpu_calls++;
}
static int kms_find_device_instance_strict(u32 gpu_id, u32 *out_inst) {
    if (mock_find_dev_inst_rc != 0)
        return mock_find_dev_inst_rc;
    *out_inst = gpu_id & 7U;
    return 0;
}
static u32 mock_rm_alloc_root_rc = 0U;
static bool mock_rm_alloc_root_zero_handle = false;
static u32 mock_rm_alloc_root_assert_not_quiesced_gpu = 0U;
static bool mock_rm_alloc_root_saw_unquiesced = false;
static u32 mock_rm_alloc_root_last_client = 0U;
static bool mock_rm_free_status_capture_alloc_root = false;
static u32 mock_rm_free_status_expect_client = 0U;
static u32 mock_rm_free_status_mismatches = 0U;
static u32 kms_rm_alloc_root(u32 *out) {
    if (mock_rm_alloc_root_assert_not_quiesced_gpu != 0U) {
        assert(mock_quiesced_gpu != mock_rm_alloc_root_assert_not_quiesced_gpu);
        mock_rm_alloc_root_saw_unquiesced = true;
    }
    if (mock_rm_alloc_root_rc != 0U) {
        *out = 0U;
        return mock_rm_alloc_root_rc;
    }
    *out = mock_rm_alloc_root_zero_handle ? 0U : next_temp_client++;
    mock_rm_alloc_root_last_client = *out;
    if (mock_rm_free_status_capture_alloc_root)
        mock_rm_free_status_expect_client = *out;
    return 0U;
}
static u32 kms_rm_alloc(u32 r, u32 p, u32 n, u32 c, void *par) {
    (void)r; (void)p; (void)n; (void)par;
    if (mock_rm_alloc_fail_class != 0U && c == mock_rm_alloc_fail_class)
        return 0x56U;
    return 0U;
}
static u32 mock_rm_free_status_calls = 0U;
static u32 mock_rm_free_status_last_root = 0U;
static u32 mock_rm_free_status_last_parent = ~0U;
static u32 mock_rm_free_status_last_old = 0U;
static u32 kms_rm_free_status(u32 r, u32 p, u32 o) {
    mock_rm_free_status_calls++;
    mock_rm_free_status_last_root = r;
    mock_rm_free_status_last_parent = p;
    mock_rm_free_status_last_old = o;
    if (mock_rm_free_status_expect_client != 0U &&
        (r != mock_rm_free_status_expect_client || p != 0U || o != r))
        mock_rm_free_status_mismatches++;
    return mock_rm_free_status_val;
}
enum mock_exit_ev {
    EXIT_EV_DSC = 1,
    EXIT_EV_VRR = 2,
    EXIT_EV_PWR = 3,
};
static int mock_exit_ev_type[32];
static u32 mock_exit_ev_dpy[32];
static u8 mock_exit_ev_steps[32];
static u32 mock_exit_ev_n = 0U;
static void mock_exit_ev_record_steps(int ev, u32 dpy_id, u8 steps) {
    if (mock_exit_ev_n < 32U) {
        mock_exit_ev_type[mock_exit_ev_n] = ev;
        mock_exit_ev_dpy[mock_exit_ev_n] = dpy_id;
        mock_exit_ev_steps[mock_exit_ev_n] = steps;
        mock_exit_ev_n++;
    }
}
static void mock_exit_ev_record(int ev, u32 dpy_id) {
    mock_exit_ev_record_steps(ev, dpy_id, 0U);
}
static u8 kms_vrr_teardown_rm_and_dp_steps(struct nv_rs_kms_device *dev, u32 dpy_id,
                                           u32 sor_proto, const struct nv_rs_kms_mode_timings *mode,
                                           u8 want_steps) {
    (void)dev; (void)sor_proto; (void)mode;
    mock_exit_ev_record_steps(EXIT_EV_VRR, dpy_id, want_steps);
    mock_vrr_teardown_calls++;
    if (mock_fail_vrr_all)
        return want_steps;
    return (dpy_id == mock_fail_vrr_dpy) ? want_steps : 0U;
}
static bool mock_oom_on_dsc_fail = false;
static bool mock_fail_dsc_teardown = false;
static int mock_dsc_teardown_calls = 0;
static u32 mock_dsc_seen_sink_mask = 0U;
static u32 mock_dsc_seen_fec_mask = 0U;
static u32 mock_dsc_seen_fec_ready_mask = 0U;
#ifndef KMS_DSC_STEP_SINK
#define KMS_DSC_STEP_SINK      (1U << 0)
#define KMS_DSC_STEP_FEC       (1U << 1)
#define KMS_DSC_STEP_FEC_READY (1U << 2)
#define KMS_DSC_STEP_ALL       (KMS_DSC_STEP_SINK | KMS_DSC_STEP_FEC | KMS_DSC_STEP_FEC_READY)
#endif
static bool kms_dp_teardown_dsc_gsp_steps(struct nv_rs_kms_device *dev, u32 dpy_id, u32 step_mask) {
    bool do_sink = (step_mask & KMS_DSC_STEP_SINK) != 0U && (dev->dsc_teardown_sink_mask & dpy_id) != 0U;
    bool do_fec = (step_mask & KMS_DSC_STEP_FEC) != 0U && (dev->dsc_teardown_fec_mask & dpy_id) != 0U;
    bool do_fec_ready = (step_mask & KMS_DSC_STEP_FEC_READY) != 0U && (dev->dsc_teardown_fec_ready_mask & dpy_id) != 0U;
    if (!do_sink && !do_fec && !do_fec_ready)
        return true;
    mock_exit_ev_record(EXIT_EV_DSC, dpy_id);
    mock_dsc_teardown_calls++;
    if (do_sink)
        mock_dsc_seen_sink_mask |= dpy_id;
    if (do_fec)
        mock_dsc_seen_fec_mask |= dpy_id;
    if (do_fec_ready)
        mock_dsc_seen_fec_ready_mask |= dpy_id;
    if (mock_fail_dsc_teardown) {
        if (mock_oom_on_dsc_fail)
            mock_oom = true;
        return false;
    }
    if (do_sink)
        dev->dsc_teardown_sink_mask &= ~dpy_id;
    if (do_fec)
        dev->dsc_teardown_fec_mask &= ~dpy_id;
    if (do_fec_ready)
        dev->dsc_teardown_fec_ready_mask &= ~dpy_id;
    return true;
}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *dev, u32 dpy_id, bool on) {
    (void)dev;
    assert(!on);
    mock_exit_ev_record(EXIT_EV_PWR, dpy_id);
    mock_pwr_off_calls++;
    return mock_fail_power_off ? -EIO : 0;
}
"""
        cases = r"""
static u32 count_core_parked(u32 gpu_id) {
    struct nv_rs_modeset_parked_vrr *e;
    u32 n = 0U;
    list_for_each_entry(e, &nv_rs_parked_vrr_list, link) {
        if (e->gpu_id == gpu_id)
            n++;
    }
    return n;
}
static u32 count_core_parked_all(void) {
    struct nv_rs_modeset_parked_vrr *e;
    u32 n = 0U;
    list_for_each_entry(e, &nv_rs_parked_vrr_list, link) {
        n++;
    }
    return n;
}
static struct nv_rs_modeset_parked_vrr *make_mock_vrr_park(void) {
    struct nv_rs_modeset_parked_vrr *p = calloc(1, sizeof(*p));
    assert(p != NULL);
    return p;
}
static struct nv_rs_modeset_parked_vrr *make_parked_vrr_rec(u32 gpu_id, u32 h_client, u32 dpy_id,
                                                            u8 vrr_p, u8 pwr_p) {
    struct nv_rs_modeset_parked_vrr *p = make_mock_vrr_park();
    p->gpu_id = gpu_id;
    p->h_client = h_client;
    p->dpy_id = dpy_id;
    p->vrr_pending = vrr_p;
    p->power_off_pending = pwr_p;
    return p;
}
static u32 count_parked_roots(u32 gpu_id) {
    struct nv_rs_modeset_parked_root *pr;
    u32 n = 0U;
    list_for_each_entry(pr, &nv_rs_parked_root_list, link) {
        if (pr->gpu_id == gpu_id)
            n++;
    }
    return n;
}
static struct nv_rs_modeset_parked_root *make_mock_root_park(void) {
    struct nv_rs_modeset_parked_root *p = calloc(1, sizeof(*p));
    assert(p != NULL);
    return p;
}
static u32 count_parked_dma(u32 gpu_id) {
    struct nv_rs_retained_dma *r;
    u32 n = 0U;
    list_for_each_entry(r, &nv_rs_retained_dma_list, link) {
        if (r->gpu_id == gpu_id) n++;
    }
    return n;
}
static u32 count_parked_vram(u32 gpu_id) {
    struct nv_rs_modeset_parked_vram *rv;
    u32 n = 0U;
    list_for_each_entry(rv, &nv_rs_retained_vram_list, link) {
        if (rv->gpu_id == gpu_id) n++;
    }
    return n;
}
static struct nv_rs_modeset_parked_vram *make_mock_vram_park(void) {
    struct nv_rs_modeset_parked_vram *p = calloc(1, sizeof(*p));
    assert(p != NULL);
    return p;
}

int main(void) {
    /* 0. PR #1233 r3 Finding 1 regression: kms_rm_alloc_disp_common() propagates RM allocation
     *    status into out_st on every failure and uses NV_ERR_GENERIC (0xffff) when root alloc
     *    returns st == 0 with h_client == 0! */
    {
        struct nv_rs_kms_device d_st;
        u32 hc = 0U, st = 0x1234U;

        memset(&d_st, 0, sizeof(d_st));
        mock_rm_alloc_fail_class = 0x0080U;
        assert(!kms_rm_alloc_disp_common(&d_st, 0U, &hc, &st));
        assert(st == 0x56U);

        memset(&d_st, 0, sizeof(d_st));
        mock_rm_alloc_fail_class = 0x2080U;
        st = 0U;
        assert(!kms_rm_alloc_disp_common(&d_st, 0U, &hc, &st));
        assert(st == 0x56U);

        memset(&d_st, 0, sizeof(d_st));
        mock_rm_alloc_fail_class = 0x0073U;
        st = 0U;
        assert(!kms_rm_alloc_disp_common(&d_st, 0U, &hc, &st));
        assert(st == 0x56U);

        memset(&d_st, 0, sizeof(d_st));
        mock_rm_alloc_fail_class = 0U;
        mock_rm_alloc_root_rc = 0x65U;
        st = 0U;
        assert(!kms_rm_alloc_disp_common(&d_st, 0U, &hc, &st));
        assert(st == 0x65U);

        memset(&d_st, 0, sizeof(d_st));
        mock_rm_alloc_root_rc = 0U;
        mock_rm_alloc_root_zero_handle = true;
        st = 0U;
        assert(!kms_rm_alloc_disp_common(&d_st, 0U, &hc, &st));
        assert(st == 0xffffU); /* Distinct non-zero failure when root returns 0 handle */

        memset(&d_st, 0, sizeof(d_st));
        mock_rm_alloc_root_zero_handle = false;
        st = 0x99U;
        assert(kms_rm_alloc_disp_common(&d_st, 0U, &hc, &st));
        assert(st == 0U && hc != 0U && d_st.h_client == hc);
    }

    /* 1. Already-quiesced VRR cleanup whose monitor-side teardown succeeds at module exit
     *    is actively drained before unload -> 0 entries parked in nvidia_rs.ko! */
    nv_rs_retained_vrr_cleanups[0].active = true;
    nv_rs_retained_vrr_cleanups[0].gpu_id = 0x10U;
    nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
    nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
    nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x100U;
    nv_rs_retained_vrr_cleanups[0].entry.sor_proto = 8U;
    nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
    mock_fail_vrr_dpy = 0U;
    kms_vrr_drain_and_park_at_exit();
    assert(mock_vrr_teardown_calls == 1 && mock_pwr_off_calls == 1);
    assert(mock_open_gpu_calls == 1 && mock_close_gpu_calls == 1);
    assert(!nv_rs_retained_vrr_cleanups[0].active);
    assert(count_core_parked(0x10U) == 0U && count_parked_roots(0x10U) == 0U);

    /* 2. Already-quiesced entry whose monitor-side teardown STILL fails at exit (and a
     *    quiesced overflow session entry) MUST be parked in nvidia_rs.ko (h_client=0)
     *    and then reclaimed directly onto the successor device on reload! */
    nv_rs_retained_vrr_cleanups[0].active = true;
    nv_rs_retained_vrr_cleanups[0].gpu_id = 0x20U;
    nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
    nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
    nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x200U;
    nv_rs_retained_vrr_cleanups[0].entry.head = 1U;
    nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
    struct nv_rs_kms_retained_session *ovf = calloc(1, sizeof(*ovf));
    INIT_LIST_HEAD(&ovf->link);
    INIT_LIST_HEAD(&ovf->retained_mem_list);
    ovf->gpu_id = 0x20U; ovf->h_client = 0U; ovf->unquiesced_vrr_count = 1U;
    ovf->unquiesced_vrr[0].vrr_pending = true;
    ovf->unquiesced_vrr[0].dpy_id = 0x201U;
    ovf->unquiesced_vrr[0].park = make_mock_vrr_park();
    list_add_tail(&ovf->link, &nv_rs_retained_session_list);
    mock_fail_vrr_dpy = 0x200U; /* 0x200 fails, 0x201 succeeds! */
    kms_vrr_drain_and_park_at_exit();
    assert(list_empty(&nv_rs_retained_session_list));
    assert(count_core_parked(0x20U) == 1U);
    assert(!nv_rs_modeset_vrr_has_unquiesced(0x20U));
    assert(nv_rs_modeset_vrr_has_parked_dpy(0x20U, 0x200U));
    assert(!nv_rs_modeset_vrr_has_parked_dpy(0x20U, 0x299U));

    /* Finding 1 regression: even when ALL 32 local nv_rs_retained_vrr_cleanups[] slots
     * belong to other GPUs, kms_vrr_reclaim_parked_locked(&reloaded, 0x20U) transfers
     * the ready entry directly onto the successor device before publishing it! */
    for (u32 k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
        nv_rs_retained_vrr_cleanups[k].active = true;
        nv_rs_retained_vrr_cleanups[k].gpu_id = 0x90U + k;
        nv_rs_retained_vrr_cleanups[k].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[k].entry.dpy_id = 0x900U + k;
    }
    struct nv_rs_kms_device reloaded;
    memset(&reloaded, 0, sizeof(reloaded));
    reloaded.gpu_id = 0x20U; reloaded.num_heads = 4U;
    kms_vrr_reclaim_parked_locked(&reloaded, 0x20U);
    assert(count_core_parked(0x20U) == 0U);
    /* Arch #2: across unload/reload, GPU/RM-side VRR teardown (KMS_VRR_STEP_RM) is preserved,
     * while sink-side AUX and monitor power-off are retired without acting on a replacement sink. */
    assert(reloaded.vrr_pending_cleanups[0].vrr_pending &&
           reloaded.vrr_pending_cleanups[0].vrr_steps == KMS_VRR_STEP_RM &&
           !reloaded.vrr_pending_cleanups[0].power_off_pending &&
           reloaded.vrr_pending_cleanups[0].dpy_id == 0x200U &&
           reloaded.vrr_pending_cleanups[0].head == 1U &&
           reloaded.vrr_pending_cleanups[0].park != NULL);
    free(reloaded.vrr_pending_cleanups[0].park);
    reloaded.vrr_pending_cleanups[0].park = NULL;

    /* Arch #2 sink-only retirement (PRRT_kwDOV-kH5s7FS09k): a parked VRR entry with ONLY
     * sink-side work (KMS_VRR_STEP_AUX and/or power_off_pending, no KMS_VRR_STEP_RM and no
     * dsc_fec_mask) MUST be retired cleanly across unload/reload AND freed via kfree() exactly
     * once without adopting any device or retention slot! */
    {
        struct nv_rs_modeset_parked_vrr *sink_only = make_parked_vrr_rec(0x20U, 0U, 0x2faU, 1U, 1U);
        sink_only->vrr_steps = KMS_VRR_STEP_AUX;
        nv_rs_modeset_vrr_park_rec(sink_only);
        memset(&reloaded, 0, sizeof(reloaded));
        reloaded.gpu_id = 0x20U; reloaded.num_heads = 4U;
        mock_tracked_kfree_ptr = sink_only;
        mock_tracked_kfree_hits = 0U;
        kms_vrr_reclaim_parked_locked(&reloaded, 0x20U);
        mock_tracked_kfree_ptr = NULL;
        assert(mock_tracked_kfree_hits == 1U);
        assert(count_core_parked(0x20U) == 0U);
        assert(reloaded.vrr_pending_cleanups[0].dpy_id == 0U);
        assert(!nv_rs_modeset_vrr_has_parked_dpy(0x20U, 0x2faU));
    }

    /* Finding 1 fallback: if BOTH dev->vrr_pending_cleanups[] (16 slots) AND all 32 local
     * retention slots are full, the 17th entry stays parked in core and
     * nv_rs_modeset_vrr_has_parked_dpy() still protects that display while unrelated
     * displays report false! */
    for (u32 k = 0; k < NV_RS_KMS_MAX_CONNECTORS; k++) {
        reloaded.vrr_pending_cleanups[k].vrr_pending = true;
        reloaded.vrr_pending_cleanups[k].dpy_id = 0x210U + k;
    }
    nv_rs_modeset_vrr_park_rec(make_parked_vrr_rec(0x20U, 0U, 0x2ffU, 1U, 0U));
    kms_vrr_reclaim_parked_locked(&reloaded, 0x20U);
    assert(count_core_parked(0x20U) == 1U);
    assert(nv_rs_modeset_vrr_has_parked_dpy(0x20U, 0x2ffU));
    assert(!nv_rs_modeset_vrr_has_parked_dpy(0x20U, 0x2feU));
    /* Clean up for next tests */
    struct nv_rs_modeset_parked_vrr *tmp_out = NULL;
    assert(nv_rs_modeset_vrr_take_one_ready(0x20U, &tmp_out) && tmp_out && tmp_out->dpy_id == 0x2ffU);
    free(tmp_out);
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

    /* PR #1233 r2 Finding 1 end-to-end: when dev->vrr_pending_cleanups[] (16 slots) is full
     * and local retention has room, kms_vrr_reclaim_parked_locked() moves display 0x2feU from
     * core into local retention; kms_vrr_drain_dpy_vrr_only() MUST still return -EIO for 0x2feU
     * while unrelated display 0x2fdU returns 0! */
    nv_rs_modeset_vrr_park_rec(make_parked_vrr_rec(0x20U, 0U, 0x2feU, 1U, 0U));
    kms_vrr_reclaim_parked_locked(&reloaded, 0x20U);
    assert(count_core_parked(0x20U) == 0U);
    assert(nv_rs_retained_vrr_cleanups[0].active &&
           nv_rs_retained_vrr_cleanups[0].entry.dpy_id == 0x2feU);
    assert(kms_vrr_drain_dpy_vrr_only(&reloaded, 0x2feU) == -EIO);
    assert(kms_vrr_drain_dpy_vrr_only(&reloaded, 0x2fdU) == 0);
    free(nv_rs_retained_vrr_cleanups[0].entry.park);
    memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));

    /* 3. Unquiesced retained session (h_client != 0) at exit: parked in nvidia_rs.ko
     *    WITH h_client gating preserved! Reload blocks while RM free refuses, then
     *    unblocks and adopts once RM free succeeds (or GPU stop is confirmed). */
    struct nv_rs_kms_retained_session *unq = calloc(1, sizeof(*unq));
    INIT_LIST_HEAD(&unq->link);
    INIT_LIST_HEAD(&unq->retained_mem_list);
    unq->gpu_id = 0x30U; unq->h_client = 0xc1d00077U;
    unq->core_pb = make_mock_dma_buf(0x30U);
    unq->unquiesced_vrr_count = 1U;
    unq->unquiesced_vrr[0].vrr_pending = true;
    unq->unquiesced_vrr[0].power_off_pending = true;
    unq->unquiesced_vrr[0].dpy_id = 0x300U;
    unq->unquiesced_vrr[0].park = make_mock_vrr_park();
    list_add_tail(&unq->link, &nv_rs_retained_session_list);
    int vrr_calls_before = mock_vrr_teardown_calls;
    mock_rm_free_op_status = 0x65U;
    kms_vrr_drain_and_park_at_exit();
    mock_rm_free_op_status = 0U;
    assert(mock_vrr_teardown_calls == vrr_calls_before);
    assert(count_parked_dma(0x30U) == 1U);
    assert(nv_rs_modeset_vrr_has_unquiesced(0x30U));
    assert(count_core_parked(0x30U) == 1U);

    /* Finding 5 regression: if first FREE in nv_rs_modeset_dma_reclaim() fails (0x65),
     * re-parking DMA + VRAM, and the retry in nv_rs_modeset_vrr_settle_gpu() then
     * confirms FREE (0x0), BOTH the DMA buffer (with its retention slot!), parked VRAM
     * token, AND the VRR record settle via the SAME confirmed-free path and are included
     * in the reclaim count! Also 0x23 (INVALID_CLIENT) and a no-write dispatch (leaving
     * cmd->status untouched) must NOT settle unconfirmed entries! */
    nv_rs_modeset_vram_park_rec(make_mock_vram_park(), 0x30U, 0xc1d00077U, 0xdeadbeef01ULL);
    assert(count_parked_vram(0x30U) == 1U);
    mock_rm_free_op_expect_client = 0xc1d00077U;
    mock_rm_free_op_no_write = true;
    assert(nv_rs_modeset_dma_reclaim(0x30U) == 0U);
    assert(nv_rs_modeset_vrr_has_unquiesced(0x30U));
    assert(count_parked_dma(0x30U) == 1U && count_parked_vram(0x30U) == 1U);
    assert(mock_retained_slots_held == 1);
    mock_rm_free_op_no_write = false;

    mock_rm_free_op_seq_len = 2U; mock_rm_free_op_seq_idx = 0U;
    mock_rm_free_op_seq[0] = 0x65U; mock_rm_free_op_seq[1] = 0x23U;
    assert(nv_rs_modeset_dma_reclaim(0x30U) == 0U);
    assert(nv_rs_modeset_vrr_has_unquiesced(0x30U));
    assert(count_parked_dma(0x30U) == 1U && count_parked_vram(0x30U) == 1U);
    assert(mock_retained_slots_held == 1);

    /* Now first attempt fails (0x65), VRR settle retry confirms (0x0) -> releases BOTH! */
    int dma_free_before = mock_dma_free_calls;
    int vram_free_before = mock_vram_free_calls;
    mock_rm_free_op_seq_len = 2U; mock_rm_free_op_seq_idx = 0U;
    mock_rm_free_op_seq[0] = 0x65U; mock_rm_free_op_seq[1] = 0U;
    u32 reclaimed = nv_rs_modeset_dma_reclaim(0x30U);
    mock_rm_free_op_expect_client = 0U;
    assert(reclaimed == 2U); /* 1 DMA buffer + 1 VRAM token */
    assert(mock_dma_free_calls == dma_free_before + 1 && mock_retained_slots_held == 0);
    assert(mock_vram_free_calls == vram_free_before + 1 &&
           mock_vram_freed_tokens[vram_free_before] == 0xdeadbeef01ULL);
    assert(count_parked_dma(0x30U) == 0U && count_parked_vram(0x30U) == 0U);
    assert(!nv_rs_modeset_vrr_has_unquiesced(0x30U));
    memset(&reloaded, 0, sizeof(reloaded));
    reloaded.gpu_id = 0x30U; reloaded.num_heads = 4U;
    kms_vrr_reclaim_parked_locked(&reloaded, 0x30U);
    assert(count_core_parked(0x30U) == 0U);
    assert(reloaded.vrr_pending_cleanups[0].vrr_pending &&
           reloaded.vrr_pending_cleanups[0].dpy_id == 0x300U);
    free(reloaded.vrr_pending_cleanups[0].park);
    reloaded.vrr_pending_cleanups[0].park = NULL;

    /* 4. Stopped GPU stop-verdict also unblocks a gated parked VRR entry so monitor
     *    teardown still runs on reload (stopped GPU != monitor cleared DPCD 0x107)! */
    nv_rs_modeset_vrr_park_rec(make_parked_vrr_rec(0x40U, 0xc1d00088U, 0x400U, 1U, 0U));
    assert(nv_rs_modeset_vrr_has_unquiesced(0x40U));
    nv_rs_modeset_vrr_settle_gpu(0x40U, true);
    assert(!nv_rs_modeset_vrr_has_unquiesced(0x40U));
    tmp_out = NULL;
    assert(nv_rs_modeset_vrr_take_one_ready(0x40U, &tmp_out) && tmp_out && tmp_out->dpy_id == 0x400U);
    free(tmp_out);

    /* 5. Finding 3 regression: exit-drain temporary RM root whose FREE fails (both on
     *    Device-alloc unwind AND on normal exit after display cleanup completes) MUST be
     *    parked in core even when no monitor cleanup remains, and retried on reload! */
    nv_rs_retained_vrr_cleanups[0].active = true;
    nv_rs_retained_vrr_cleanups[0].gpu_id = 0x50U;
    nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
    nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x500U;
    nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
    mock_fail_vrr_dpy = 0U;
    /* Strict device-instance lookup failure aborts exit drain without touching GPU 0. */
    {
        int close_before = mock_close_gpu_calls;
        int vrr_before = mock_vrr_teardown_calls;
        mock_find_dev_inst_rc = -ENODEV;
        kms_vrr_exit_drain_gpu(0x50U, NULL, NULL);
        mock_find_dev_inst_rc = 0;
        assert(mock_close_gpu_calls == close_before + 1);
        assert(mock_vrr_teardown_calls == vrr_before);
        assert(nv_rs_retained_vrr_cleanups[0].active);
        assert(count_parked_roots(0x50U) == 0U);
    }
    mock_rm_alloc_fail_class = 0x0080U; /* Device alloc fails -> unwind root FREE fails */
    mock_rm_free_status_val = 0x65U;
    mock_rm_free_op_seq_len = 0U;
    mock_rm_free_op_status = 0x65U;
    kms_vrr_exit_drain_gpu(0x50U, NULL, NULL);
    assert(count_parked_roots(0x50U) == 1U);
    /* Now Device alloc succeeds, display cleanup completes cleanly, but exit root FREE fails! */
    mock_rm_alloc_fail_class = 0U;
    kms_vrr_exit_drain_gpu(0x50U, NULL, NULL);
    assert(!nv_rs_retained_vrr_cleanups[0].active); /* Display cleanup completed! */
    assert(count_parked_roots(0x50U) == 2U); /* Both unconfirmed roots retained in core! */
    /* Reload reclaim retries FREE: stays parked while 0x65, clears once confirmed (0x0)! */
    nv_rs_modeset_dma_reclaim(0x50U);
    assert(count_parked_roots(0x50U) == 2U);
    mock_rm_free_op_status = 0U;
    nv_rs_modeset_dma_reclaim(0x50U);
    assert(count_parked_roots(0x50U) == 0U);
    mock_rm_free_status_val = 0U;

    /* 5b. Arch #1 + PRRT_kwDOV-kH5s7FS09o + PRRT_kwDOV-kH5s7FTVNI regression:
     *     kms_vrr_exit_drain_gpu() MUST consume any stale GPU stop verdict via
     *     nv_rs_modeset_dma_reclaim(gpu_id) BEFORE kms_rm_alloc_root() allocates its temporary
     *     RM root, issue exit-side FREE with (temp_client, 0, temp_client), and target the same
     *     tuple on subsequent reclaim attempts. */
    {
        u32 free_ops_before, free_status_before, temp_client;
        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x51U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x510U;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
        mock_quiesced_gpu = 0x51U;
        mock_rm_alloc_root_assert_not_quiesced_gpu = 0x51U;
        mock_rm_alloc_root_saw_unquiesced = false;
        mock_rm_alloc_root_last_client = 0U;
        mock_rm_free_status_capture_alloc_root = true;
        mock_rm_free_status_expect_client = 0U;
        mock_rm_free_status_mismatches = 0U;
        mock_rm_free_status_val = 0x65U;
        mock_rm_free_op_status = 0x65U;
        free_status_before = mock_rm_free_status_calls;
        kms_vrr_exit_drain_gpu(0x51U, NULL, NULL);
        mock_rm_alloc_root_assert_not_quiesced_gpu = 0U;
        mock_rm_free_status_capture_alloc_root = false;
        assert(mock_rm_alloc_root_saw_unquiesced && mock_rm_alloc_root_last_client != 0U);
        temp_client = mock_rm_alloc_root_last_client;
        assert(mock_rm_free_status_calls == free_status_before + 5U);
        assert(mock_rm_free_status_mismatches == 0U);
        assert(mock_rm_free_status_last_root == temp_client &&
               mock_rm_free_status_last_parent == 0U &&
               mock_rm_free_status_last_old == temp_client);
        mock_rm_free_status_expect_client = 0U;
        assert(mock_quiesced_gpu == 0U);
        assert(count_parked_roots(0x51U) == 1U);
        mock_rm_free_op_expect_client = temp_client;
        free_ops_before = mock_rm_free_op_calls;
        nv_rs_modeset_dma_reclaim(0x51U);
        assert(mock_rm_free_op_calls == free_ops_before + 1U);
        assert(count_parked_roots(0x51U) == 1U);
        mock_rm_free_op_status = 0U;
        nv_rs_modeset_dma_reclaim(0x51U);
        assert(mock_rm_free_op_calls == free_ops_before + 2U);
        assert(count_parked_roots(0x51U) == 0U);
        mock_rm_free_op_expect_client = 0U;
        mock_rm_free_status_val = 0U;
    }

    /* 5c. PRRT_kwDOV-kH5s7FS09Q + PRRT_kwDOV-kH5s7FTVMn + PRRT_kwDOV-kH5s7FTVNQ regression:
     *     kms_vrr_drain_and_park_at_exit() MUST transfer modeset-local unquiesced sessions and
     *     LUT records into core BEFORE kms_vrr_exit_drain_gpu() runs nv_rs_modeset_dma_reclaim(),
     *     release their backing exactly once upon stop verdict or single-shot FREE confirmation,
     *     and immediately drain newly ready same-unload display cleanups during the same unload
     *     while applying the sink-continuity rule to prior-module-lifetime records and keeping
     *     unconfirmed records gated! */
    {
        /* 5c-1: GPU stop verdict settles local session + LUT records (exact-once DMA+VRAM release,
         * ZERO retained-root FREE) AND drains newly ready 0x521U during the same unload! */
        struct nv_rs_kms_retained_session *ls1 = calloc(1, sizeof(*ls1));
        struct nv_rs_kms_retained_luts *ll1 = calloc(1, sizeof(*ll1));
        void *ls1_handle;
        int dma_before, vram_before, vrr_before, pwr_before;
        u32 free_ops_before;

        INIT_LIST_HEAD(&ls1->link);
        INIT_LIST_HEAD(&ls1->retained_mem_list);
        ls1->gpu_id = 0x52U; ls1->h_client = 0xc520U;
        ls1->core_pb = make_mock_dma_buf(0x52U);
        ls1_handle = ls1->core_pb.os_handle;
        ls1->unquiesced_vrr_count = 1U;
        ls1->unquiesced_vrr[0].vrr_pending = true;
        ls1->unquiesced_vrr[0].power_off_pending = true;
        ls1->unquiesced_vrr[0].dpy_id = 0x521U;
        ls1->unquiesced_vrr[0].park = make_mock_vrr_park();
        list_add_tail(&ls1->link, &nv_rs_retained_session_list);

        INIT_LIST_HEAD(&ll1->link);
        INIT_LIST_HEAD(&ll1->retained_vram_list);
        ll1->gpu_id = 0x52U; ll1->h_client = 0xc520U;
        ll1->vram_tokens[0] = 0x5201ULL;
        ll1->vram_parks[0] = make_mock_vram_park();
        list_add_tail(&ll1->link, &nv_rs_retained_lut_list);

        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x52U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x520U;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();

        mock_quiesced_gpu = 0x52U;
        mock_rm_free_op_status = 0x65U;
        dma_before = mock_dma_free_calls;
        vram_before = mock_vram_free_calls;
        vrr_before = mock_vrr_teardown_calls;
        pwr_before = mock_pwr_off_calls;
        free_ops_before = mock_rm_free_op_calls;
        kms_vrr_drain_and_park_at_exit();
        assert(mock_quiesced_gpu == 0U);
        assert(mock_rm_free_op_calls == free_ops_before); /* GPU stop verdict -> ZERO retained-root FREE! */
        assert(mock_dma_free_calls == dma_before + 1 && mock_dma_freed_handles[dma_before] == ls1_handle);
        assert(mock_vram_free_calls == vram_before + 1 && mock_vram_freed_tokens[vram_before] == 0x5201ULL);
        assert(list_empty(&nv_rs_retained_session_list) && list_empty(&nv_rs_retained_lut_list));
        assert(count_parked_dma(0x52U) == 0U && count_parked_vram(0x52U) == 0U);
        assert(!nv_rs_modeset_vrr_has_unquiesced(0x52U));
        /* Local ready 0x520U drains full VRR; reclaimed unquiesced 0x521U drains GPU/RM-side
         * VRR while retiring sink-side AUX and monitor power-off (no sink-continuity proof)! */
        assert(mock_vrr_teardown_calls == vrr_before + 2 && mock_pwr_off_calls == pwr_before);
        assert(count_core_parked(0x52U) == 0U);

        /* 5c-2: Root FREE confirmed once (exact (0xc530U, 0, 0xc530U), single call) settles ALL
         * records for 0xc530U (both DMA buffers + token 0x5301ULL released once) AND drains
         * GPU/RM-side VRR (KMS_VRR_STEP_RM only, ZERO sink AUX / monitor OFF) for BOTH
         * newly ready unquiesced 0x531U and prior-module-lifetime 0x532U! */
        struct nv_rs_modeset_dma_buf notif53 = make_mock_dma_buf(0x53U);
        void *notif53_handle = notif53.os_handle;
        nv_rs_modeset_dma_park(&notif53, 0x53U, 0xc530U);
        struct nv_rs_kms_retained_session *ls2 = calloc(1, sizeof(*ls2));
        struct nv_rs_kms_retained_luts *ll2 = calloc(1, sizeof(*ll2));
        void *ls2_handle;
        INIT_LIST_HEAD(&ls2->link);
        INIT_LIST_HEAD(&ls2->retained_mem_list);
        ls2->gpu_id = 0x53U; ls2->h_client = 0xc530U;
        ls2->core_pb = make_mock_dma_buf(0x53U);
        ls2_handle = ls2->core_pb.os_handle;
        ls2->unquiesced_vrr_count = 1U;
        ls2->unquiesced_vrr[0].vrr_pending = true;
        ls2->unquiesced_vrr[0].power_off_pending = true;
        ls2->unquiesced_vrr[0].dpy_id = 0x531U;
        ls2->unquiesced_vrr[0].park = make_mock_vrr_park();
        list_add_tail(&ls2->link, &nv_rs_retained_session_list);

        INIT_LIST_HEAD(&ll2->link);
        INIT_LIST_HEAD(&ll2->retained_vram_list);
        ll2->gpu_id = 0x53U; ll2->h_client = 0xc530U;
        ll2->vram_tokens[0] = 0x5301ULL;
        ll2->vram_parks[0] = make_mock_vram_park();
        list_add_tail(&ll2->link, &nv_rs_retained_lut_list);

        /* Prior-module-lifetime ready record: must retire sink-side AUX and OFF! */
        nv_rs_modeset_vrr_park_rec(make_parked_vrr_rec(0x53U, 0U, 0x532U, 1U, 1U));

        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x53U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x530U;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();

        mock_rm_free_op_expect_client = 0xc530U;
        mock_rm_free_op_seq_len = 1U; mock_rm_free_op_seq_idx = 0U;
        mock_rm_free_op_seq[0] = 0U;
        mock_rm_free_op_status = 0x33U;
        dma_before = mock_dma_free_calls;
        vram_before = mock_vram_free_calls;
        vrr_before = mock_vrr_teardown_calls;
        pwr_before = mock_pwr_off_calls;
        free_ops_before = mock_rm_free_op_calls;
        mock_exit_ev_n = 0U;
        kms_vrr_drain_and_park_at_exit();
        mock_rm_free_op_seq_len = 0U;
        mock_rm_free_op_expect_client = 0U;
        assert(mock_rm_free_op_calls == free_ops_before + 1U);
        assert(mock_dma_free_calls == dma_before + 2);
        assert((mock_dma_freed_handles[dma_before] == notif53_handle &&
                mock_dma_freed_handles[dma_before + 1] == ls2_handle) ||
               (mock_dma_freed_handles[dma_before] == ls2_handle &&
                mock_dma_freed_handles[dma_before + 1] == notif53_handle));
        assert(mock_vram_free_calls == vram_before + 1 && mock_vram_freed_tokens[vram_before] == 0x5301ULL);
        assert(count_parked_dma(0x53U) == 0U && count_parked_vram(0x53U) == 0U);
        assert(!nv_rs_modeset_vrr_has_unquiesced(0x53U));
        /* 0x530U + 0x531U + 0x532U teardown ran (3 calls): BOTH unquiesced 0x531U and
         * prior-lifetime 0x532U get GPU/RM-side KMS_VRR_STEP_RM only and ZERO monitor OFF
         * because no separate sink-continuity evidence proves the monitor was not swapped! */
        assert(mock_vrr_teardown_calls == vrr_before + 3 && mock_pwr_off_calls == pwr_before);
        {
            u32 k, pwr_531 = 0U, pwr_532 = 0U, vrr_531 = 0U, vrr_532 = 0U;
            for (k = 0U; k < mock_exit_ev_n; k++) {
                if (mock_exit_ev_type[k] == EXIT_EV_VRR) {
                    if (mock_exit_ev_dpy[k] == 0x531U) {
                        assert(mock_exit_ev_steps[k] == KMS_VRR_STEP_RM);
                        vrr_531++;
                    }
                    if (mock_exit_ev_dpy[k] == 0x532U) {
                        assert(mock_exit_ev_steps[k] == KMS_VRR_STEP_RM);
                        vrr_532++;
                    }
                }
                if (mock_exit_ev_type[k] == EXIT_EV_PWR) {
                    if (mock_exit_ev_dpy[k] == 0x531U) pwr_531++;
                    if (mock_exit_ev_dpy[k] == 0x532U) pwr_532++;
                }
            }
            assert(vrr_531 == 1U && vrr_532 == 1U && pwr_531 == 0U && pwr_532 == 0U);
        }
        assert(count_core_parked(0x53U) == 0U);

        /* 5c-3: Without stop verdict or FREE confirmation (0x65), both DMA buffers, token 0x5401ULL,
         * and 0x541U's gated VRR record stay under 0xc540U with ZERO releases; confirmed retry
         * releases each backing exactly once! */
        struct nv_rs_modeset_dma_buf notif54 = make_mock_dma_buf(0x54U);
        void *notif54_handle = notif54.os_handle;
        nv_rs_modeset_dma_park(&notif54, 0x54U, 0xc540U);
        struct nv_rs_kms_retained_session *ls3 = calloc(1, sizeof(*ls3));
        struct nv_rs_kms_retained_luts *ll3 = calloc(1, sizeof(*ll3));
        void *ls3_handle;
        INIT_LIST_HEAD(&ls3->link);
        INIT_LIST_HEAD(&ls3->retained_mem_list);
        ls3->gpu_id = 0x54U; ls3->h_client = 0xc540U;
        ls3->core_pb = make_mock_dma_buf(0x54U);
        ls3_handle = ls3->core_pb.os_handle;
        ls3->unquiesced_vrr_count = 1U;
        ls3->unquiesced_vrr[0].vrr_pending = true;
        ls3->unquiesced_vrr[0].dpy_id = 0x541U;
        ls3->unquiesced_vrr[0].park = make_mock_vrr_park();
        list_add_tail(&ls3->link, &nv_rs_retained_session_list);

        INIT_LIST_HEAD(&ll3->link);
        INIT_LIST_HEAD(&ll3->retained_vram_list);
        ll3->gpu_id = 0x54U; ll3->h_client = 0xc540U;
        ll3->vram_tokens[0] = 0x5401ULL;
        ll3->vram_parks[0] = make_mock_vram_park();
        list_add_tail(&ll3->link, &nv_rs_retained_lut_list);

        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x54U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x540U;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();

        mock_rm_free_op_expect_client = 0xc540U;
        mock_rm_free_op_status = 0x65U;
        dma_before = mock_dma_free_calls;
        vram_before = mock_vram_free_calls;
        kms_vrr_drain_and_park_at_exit();
        assert(mock_dma_free_calls == dma_before && mock_vram_free_calls == vram_before);
        assert(count_parked_dma(0x54U) == 2U && count_parked_vram(0x54U) == 1U);
        assert(nv_rs_modeset_vrr_has_unquiesced(0x54U));
        {
            /* Verify exact parked entries still belong to 0xc540U! */
            struct nv_rs_retained_dma *pd;
            struct nv_rs_modeset_parked_vram *pv;
            struct nv_rs_modeset_parked_vrr *pvr;
            bool saw_n54 = false, saw_l54 = false, saw_v54 = false, saw_r54 = false;
            list_for_each_entry(pd, &nv_rs_retained_dma_list, link) {
                if (pd->gpu_id == 0x54U) {
                    assert(pd->h_client == 0xc540U);
                    if (pd->buf.os_handle == notif54_handle) saw_n54 = true;
                    if (pd->buf.os_handle == ls3_handle) saw_l54 = true;
                }
            }
            list_for_each_entry(pv, &nv_rs_retained_vram_list, link) {
                if (pv->gpu_id == 0x54U) {
                    assert(pv->h_client == 0xc540U && pv->token == 0x5401ULL);
                    saw_v54 = true;
                }
            }
            list_for_each_entry(pvr, &nv_rs_parked_vrr_list, link) {
                if (pvr->gpu_id == 0x54U && pvr->dpy_id == 0x541U) {
                    assert(pvr->h_client == 0xc540U && pvr->vrr_pending == 1U);
                    saw_r54 = true;
                }
            }
            assert(saw_n54 && saw_l54 && saw_v54 && saw_r54);
        }
        /* Confirmed retry releases both DMA buffers and token 0x5401ULL exactly once! */
        mock_rm_free_op_status = 0U;
        nv_rs_modeset_dma_reclaim(0x54U);
        mock_rm_free_op_expect_client = 0U;
        assert(mock_dma_free_calls == dma_before + 2);
        assert((mock_dma_freed_handles[dma_before] == notif54_handle &&
                mock_dma_freed_handles[dma_before + 1] == ls3_handle) ||
               (mock_dma_freed_handles[dma_before] == ls3_handle &&
                mock_dma_freed_handles[dma_before + 1] == notif54_handle));
        assert(mock_vram_free_calls == vram_before + 1 && mock_vram_freed_tokens[vram_before] == 0x5401ULL);
        assert(count_parked_dma(0x54U) == 0U && count_parked_vram(0x54U) == 0U);
        assert(!nv_rs_modeset_vrr_has_unquiesced(0x54U));
        tmp_out = NULL;
        assert(nv_rs_modeset_vrr_take_one_ready(0x54U, &tmp_out) && tmp_out && tmp_out->dpy_id == 0x541U);
        free(tmp_out);

        /* 5c-4 (PRRT_kwDOV-kH5s7FUAhe + PRRT_kwDOV-kH5s7GW0u-): A GPU whose ONLY pending display
         * cleanup is an unquiesced retained session MUST still be scheduled into
         * kms_vrr_exit_drain_gpu(), so confirmed root FREE drains its GPU/RM-side VRR
         * (KMS_VRR_STEP_RM) immediately in the same unload pass while retiring sink-side
         * AUX and monitor power-off without sink-continuity evidence! */
        struct nv_rs_kms_retained_session *ls4 = calloc(1, sizeof(*ls4));
        void *ls4_handle;
        INIT_LIST_HEAD(&ls4->link);
        INIT_LIST_HEAD(&ls4->retained_mem_list);
        ls4->gpu_id = 0x55U; ls4->h_client = 0xc550U;
        ls4->core_pb = make_mock_dma_buf(0x55U);
        ls4_handle = ls4->core_pb.os_handle;
        ls4->unquiesced_vrr_count = 1U;
        ls4->unquiesced_vrr[0].vrr_pending = true;
        ls4->unquiesced_vrr[0].power_off_pending = true;
        ls4->unquiesced_vrr[0].dpy_id = 0x551U;
        ls4->unquiesced_vrr[0].park = make_mock_vrr_park();
        list_add_tail(&ls4->link, &nv_rs_retained_session_list);

        mock_rm_free_op_expect_client = 0xc550U;
        mock_rm_free_op_seq_len = 1U; mock_rm_free_op_seq_idx = 0U;
        mock_rm_free_op_seq[0] = 0U;
        mock_rm_free_op_status = 0x33U;
        dma_before = mock_dma_free_calls;
        vrr_before = mock_vrr_teardown_calls;
        pwr_before = mock_pwr_off_calls;
        free_ops_before = mock_rm_free_op_calls;
        mock_exit_ev_n = 0U;
        kms_vrr_drain_and_park_at_exit();
        mock_rm_free_op_seq_len = 0U;
        mock_rm_free_op_expect_client = 0U;
        mock_rm_free_op_status = 0U;
        assert(mock_rm_free_op_calls == free_ops_before + 1U);
        assert(mock_dma_free_calls == dma_before + 1 &&
               mock_dma_freed_handles[dma_before] == ls4_handle);
        assert(count_parked_dma(0x55U) == 0U);
        assert(!nv_rs_modeset_vrr_has_unquiesced(0x55U));
        assert(mock_vrr_teardown_calls == vrr_before + 1 &&
               mock_pwr_off_calls == pwr_before);
        {
            u32 k, vrr_551 = 0U, pwr_551 = 0U;
            for (k = 0U; k < mock_exit_ev_n; k++) {
                if (mock_exit_ev_type[k] == EXIT_EV_VRR &&
                    mock_exit_ev_dpy[k] == 0x551U) {
                    assert(mock_exit_ev_steps[k] == KMS_VRR_STEP_RM);
                    vrr_551++;
                }
                if (mock_exit_ev_type[k] == EXIT_EV_PWR &&
                    mock_exit_ev_dpy[k] == 0x551U)
                    pwr_551++;
            }
            assert(vrr_551 == 1U && pwr_551 == 0U);
        }
        assert(count_core_parked(0x55U) == 0U);

        /* 5c-5 (PRRT_kwDOV-kH5s7GW0u-): Unquiesced DP session with DSC sink+FEC+FEC-ready+power-off
         * masks AND sink-only AUX+power-off VRR entry parked during exit -> root FREE confirmed ->
         * exit drain retires ALL sink-side work (ZERO sink DSC AUX, ZERO FEC-ready AUX, ZERO VRR
         * AUX, ZERO monitor power-off) while retaining and draining GPU source-side fec_mask! */
        {
            struct nv_rs_kms_retained_session *ls5 = calloc(1, sizeof(*ls5));
            INIT_LIST_HEAD(&ls5->link);
            INIT_LIST_HEAD(&ls5->retained_mem_list);
            ls5->gpu_id = 0x56U; ls5->h_client = 0xc560U;
            ls5->unquiesced_sink_mask = 0x04U | 0x08U;
            ls5->unquiesced_fec_mask = 0x04U;
            ls5->unquiesced_fec_ready_mask = 0x04U | 0x08U;
            ls5->unquiesced_power_off_mask = 0x04U | 0x08U;
            ls5->dsc_park = make_mock_vrr_park();
            ls5->unquiesced_vrr_count = 1U;
            ls5->unquiesced_vrr[0].vrr_pending = true;
            ls5->unquiesced_vrr[0].vrr_steps = KMS_VRR_STEP_AUX;
            ls5->unquiesced_vrr[0].power_off_pending = true;
            ls5->unquiesced_vrr[0].dpy_id = 0x08U;
            ls5->unquiesced_vrr[0].park = make_mock_vrr_park();
            list_add_tail(&ls5->link, &nv_rs_retained_session_list);

            mock_rm_free_op_expect_client = 0xc560U;
            mock_rm_free_op_seq_len = 1U; mock_rm_free_op_seq_idx = 0U;
            mock_rm_free_op_seq[0] = 0U;
            mock_rm_free_op_status = 0x33U;
            mock_dsc_teardown_calls = 0;
            mock_dsc_seen_sink_mask = 0U;
            mock_dsc_seen_fec_mask = 0U;
            mock_dsc_seen_fec_ready_mask = 0U;
            vrr_before = mock_vrr_teardown_calls;
            pwr_before = mock_pwr_off_calls;
            kms_vrr_drain_and_park_at_exit();
            mock_rm_free_op_seq_len = 0U;
            mock_rm_free_op_expect_client = 0U;
            mock_rm_free_op_status = 0U;
            /* ONLY GPU source-side fec_mask for 0x04U runs; sink-only 0x08U & all sink masks retire! */
            assert(mock_dsc_teardown_calls == 1);
            assert(mock_dsc_seen_sink_mask == 0U && mock_dsc_seen_fec_ready_mask == 0U &&
                   mock_dsc_seen_fec_mask == 0x04U);
            assert(mock_vrr_teardown_calls == vrr_before && mock_pwr_off_calls == pwr_before);
            assert(count_core_parked(0x56U) == 0U);
        }
    }

    /* 6. Finding 4 regression: retained LUT DMA buffers, head LUT VRAM tokens,
     *    retained_vram_list entries, and tokenless RM roots are transferred to core at
     *    modeset unload when root FREE still fails, stay pinned while unconfirmed, and
     *    retire cleanly on confirmed root FREE (or quiesced drain)! */
    struct nv_rs_kms_retained_luts *rl1 = calloc(1, sizeof(*rl1));
    INIT_LIST_HEAD(&rl1->link);
    INIT_LIST_HEAD(&rl1->retained_vram_list);
    rl1->gpu_id = 0x60U; rl1->h_client = 0xc1d00060U;
    rl1->bufs[0] = make_mock_dma_buf(0x60U);
    rl1->vram_tokens[1] = 0x6001ULL;
    rl1->vram_parks[1] = make_mock_vram_park();
    struct nv_rs_kms_mem_entry *ve = calloc(1, sizeof(*ve));
    INIT_LIST_HEAD(&ve->link);
    ve->mem.vram_token = 0x6002ULL;
    ve->vram_park = make_mock_vram_park();
    list_add_tail(&ve->link, &rl1->retained_vram_list);
    list_add_tail(&rl1->link, &nv_rs_retained_lut_list);

    struct nv_rs_kms_retained_luts *rl2 = calloc(1, sizeof(*rl2));
    INIT_LIST_HEAD(&rl2->link);
    INIT_LIST_HEAD(&rl2->retained_vram_list);
    rl2->gpu_id = 0x60U; rl2->h_client = 0xc1d00061U; /* Tokenless RM LUT handles */
    rl2->root_park = make_mock_root_park();
    list_add_tail(&rl2->link, &nv_rs_retained_lut_list);

    mock_rm_free_status_val = 0x65U;
    kms_retire_retained_luts();
    assert(!list_empty(&nv_rs_retained_lut_list));
    kms_park_retained_luts_at_exit();
    assert(list_empty(&nv_rs_retained_lut_list));
    assert(count_parked_dma(0x60U) == 1U && count_parked_vram(0x60U) == 2U);
    assert(count_parked_roots(0x60U) == 1U);
    assert(mock_retained_slots_held == 1);

    /* Unconfirmed reclaim leaves LUT DMA + VRAM + root parked! */
    mock_rm_free_op_status = 0x65U;
    dma_free_before = mock_dma_free_calls;
    vram_free_before = mock_vram_free_calls;
    assert(nv_rs_modeset_dma_reclaim(0x60U) == 0U);
    assert(mock_dma_free_calls == dma_free_before && mock_vram_free_calls == vram_free_before);
    assert(count_parked_dma(0x60U) == 1U && count_parked_vram(0x60U) == 2U && count_parked_roots(0x60U) == 1U);

    /* Confirmed reclaim releases LUT DMA + slot, both VRAM tokens, and tokenless root! */
    mock_rm_free_op_status = 0U;
    assert(nv_rs_modeset_dma_reclaim(0x60U) == 3U); /* 1 DMA + 2 VRAM */
    assert(mock_dma_free_calls == dma_free_before + 1 && mock_retained_slots_held == 0);
    assert(mock_vram_free_calls == vram_free_before + 2);
    assert(count_parked_dma(0x60U) == 0U && count_parked_vram(0x60U) == 0U && count_parked_roots(0x60U) == 0U);

    /* PR #1233 r2 Finding 2 regression: unload parking of retained VRAM tokens requires ZERO
     * allocations and has NO pool cap! Queue 80 tokens (head LUT + retained_vram_list) and
     * force OOM (kzalloc returns NULL) during kms_park_retained_luts_at_exit(); ALL 80 tokens
     * MUST park in core with 0 allocations and ALL 80 MUST free on confirmed root reclaim! */
    struct nv_rs_kms_retained_luts *rl_oom = calloc(1, sizeof(*rl_oom));
    INIT_LIST_HEAD(&rl_oom->link);
    INIT_LIST_HEAD(&rl_oom->retained_vram_list);
    rl_oom->gpu_id = 0x68U; rl_oom->h_client = 0xc1d00068U;
    for (u32 k = 0; k < NV_RS_KMS_MAX_HEADS; k++) {
        rl_oom->vram_tokens[k] = 0x6800ULL + k + 1ULL;
        rl_oom->vram_parks[k] = make_mock_vram_park();
    }
    for (u32 k = 0; k < 76U; k++) {
        struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));
        INIT_LIST_HEAD(&e->link);
        e->mem.vram_token = 0x6900ULL + k + 1ULL;
        e->vram_park = make_mock_vram_park();
        list_add_tail(&e->link, &rl_oom->retained_vram_list);
    }
    list_add_tail(&rl_oom->link, &nv_rs_retained_lut_list);
    u32 kzalloc_before = mock_kzalloc_calls;
    mock_oom = true;
    kms_park_retained_luts_at_exit();
    mock_oom = false;
    assert(mock_kzalloc_calls == kzalloc_before); /* ZERO allocations during unload parking! */
    assert(list_empty(&nv_rs_retained_lut_list));
    assert(count_parked_vram(0x68U) == 80U);
    mock_rm_free_op_status = 0U;
    vram_free_before = mock_vram_free_calls;
    assert(nv_rs_modeset_dma_reclaim(0x68U) == 80U);
    assert(mock_vram_free_calls == vram_free_before + 80);
    assert(count_parked_vram(0x68U) == 0U);

    /* Case 6b (PRRT_kwDOV-kH5s7FCGVp + PRRT_kwDOV-kH5s7FDQxP + PRRT_kwDOV-kH5s7FD8i8):
     * parked RM roots are UNBOUNDED and allocation-free at exit! Queue 40 (>32) tokenless
     * retained LUT roots and force OOM during unload parking -> ALL 40 roots park with ZERO
     * kzalloc calls, every reclaim pass sends exactly one (client, 0, client) FREE per distinct
     * parked root, mixed FREE results remove & kfree() ONLY confirmed roots (exactly once each),
     * and the final pass clears & kfree()s the remaining odd roots cleanly! */
    memset(mock_root_park_track, 0, sizeof(mock_root_park_track));
    memset(mock_root_park_frees, 0, sizeof(mock_root_park_frees));
    for (u32 k = 0; k < 40U; k++) {
        struct nv_rs_kms_retained_luts *rl_r = calloc(1, sizeof(*rl_r));
        INIT_LIST_HEAD(&rl_r->link);
        INIT_LIST_HEAD(&rl_r->retained_vram_list);
        rl_r->gpu_id = 0x69U;
        rl_r->h_client = 0xc1d69000U + k;
        rl_r->root_park = make_mock_root_park();
        mock_root_park_track[k] = rl_r->root_park;
        list_add_tail(&rl_r->link, &nv_rs_retained_lut_list);
    }
    kzalloc_before = mock_kzalloc_calls;
    mock_oom = true;
    kms_park_retained_luts_at_exit();
    mock_oom = false;
    assert(mock_kzalloc_calls == kzalloc_before);
    assert(list_empty(&nv_rs_retained_lut_list));
    assert(count_parked_roots(0x69U) == 40U);

    /* Pass 1: all 40 fail (0x65) -> exactly 1 (client, 0, client) FREE per distinct root;
     * all 40 stay parked and ZERO parked root records are freed. */
    mock_rm_free_req_record = true;
    mock_rm_free_req_n = 0U;
    mock_rm_free_op_status = 0x65U;
    nv_rs_modeset_dma_reclaim(0x69U);
    assert(count_parked_roots(0x69U) == 40U && mock_rm_free_req_n == 40U);
    {
        u8 seen[40];
        memset(seen, 0, sizeof(seen));
        for (u32 i = 0; i < mock_rm_free_req_n; i++) {
            u32 c = mock_rm_free_reqs[i].h_root;
            assert(mock_rm_free_reqs[i].h_parent == 0U && mock_rm_free_reqs[i].h_old == c);
            assert(c >= 0xc1d69000U && c < 0xc1d69000U + 40U);
            seen[c - 0xc1d69000U]++;
        }
        for (u32 k = 0; k < 40U; k++) {
            assert(seen[k] == 1U);
            assert(mock_root_park_frees[k] == 0U);
        }
    }

    /* Pass 2: mixed results (even clients return 0, odd clients return 0x65) -> all 40 probed
     * once each, ONLY the 20 confirmed even roots are removed and kfree()d exactly once each,
     * and all 20 odd roots stay parked with 0 frees. */
    mock_rm_free_req_n = 0U;
    mock_rm_free_fail_odd_client = true;
    nv_rs_modeset_dma_reclaim(0x69U);
    mock_rm_free_fail_odd_client = false;
    assert(count_parked_roots(0x69U) == 20U && mock_rm_free_req_n == 40U);
    {
        u8 seen[40], rem[40];
        struct nv_rs_modeset_parked_root *pr;
        memset(seen, 0, sizeof(seen));
        memset(rem, 0, sizeof(rem));
        for (u32 i = 0; i < mock_rm_free_req_n; i++) {
            u32 c = mock_rm_free_reqs[i].h_root;
            assert(mock_rm_free_reqs[i].h_parent == 0U && mock_rm_free_reqs[i].h_old == c);
            assert(c >= 0xc1d69000U && c < 0xc1d69000U + 40U);
            seen[c - 0xc1d69000U]++;
        }
        list_for_each_entry(pr, &nv_rs_parked_root_list, link) {
            if (pr->gpu_id == 0x69U) {
                assert(pr->h_client >= 0xc1d69000U && pr->h_client < 0xc1d69000U + 40U);
                rem[pr->h_client - 0xc1d69000U]++;
            }
        }
        for (u32 k = 0; k < 40U; k++) {
            assert(seen[k] == 1U);
            assert(rem[k] == ((k & 1U) ? 1U : 0U));
            assert(mock_root_park_frees[k] == ((k & 1U) ? 0U : 1U));
        }
    }

    /* Pass 3: confirm remaining 20 odd roots -> exactly 1 (client, 0, client) FREE per odd root,
     * zero requests for already-confirmed even roots, each odd record kfree()d exactly once
     * (even records untouched at 1), and 0 roots remain parked. */
    mock_rm_free_req_n = 0U;
    mock_rm_free_op_status = 0U;
    nv_rs_modeset_dma_reclaim(0x69U);
    mock_rm_free_req_record = false;
    assert(count_parked_roots(0x69U) == 0U && mock_rm_free_req_n == 20U);
    {
        u8 seen[40];
        memset(seen, 0, sizeof(seen));
        for (u32 i = 0; i < mock_rm_free_req_n; i++) {
            u32 c = mock_rm_free_reqs[i].h_root;
            assert(mock_rm_free_reqs[i].h_parent == 0U && mock_rm_free_reqs[i].h_old == c);
            assert(c >= 0xc1d69000U && c < 0xc1d69000U + 40U);
            seen[c - 0xc1d69000U]++;
        }
        for (u32 k = 0; k < 40U; k++) {
            assert(seen[k] == ((k & 1U) ? 1U : 0U));
            assert(mock_root_park_frees[k] == 1U);
        }
    }
    memset(mock_root_park_track, 0, sizeof(mock_root_park_track));

    /* PR #1233 r3 Finding 4 regression: core VRR parking is UNBOUNDED and allocation-free at
     * exit! Queue 50 distinct cleanups (32 in nv_rs_retained_vrr_cleanups[] + 18 across
     * retained sessions, including both ready and gated entries + duplicate merges), force OOM
     * during kms_vrr_drain_and_park_at_exit() -> ALL 50 distinct cleanups MUST park with ZERO
     * drops, survive settle/reclaim, and preserve core cancel_power_off + drain! */
    for (u32 k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
        nv_rs_retained_vrr_cleanups[k].active = true;
        nv_rs_retained_vrr_cleanups[k].gpu_id = 0x80U;
        /* Step 3 (retained_session_list) parks s_rdy's 0x800U (VRR only) first under OOM;
         * step 4 then parks nv_rs_retained_vrr_cleanups[0] (power-off only) as the duplicate
         * that merges power_off_pending into the existing 0x800U record and frees its park once! */
        nv_rs_retained_vrr_cleanups[k].entry.vrr_pending = (k != 0U);
        nv_rs_retained_vrr_cleanups[k].entry.power_off_pending = (k == 0U);
        if (k == 0U)
            nv_rs_retained_vrr_cleanups[k].entry.head = 3U; /* Distinct power-off owner head */
        nv_rs_retained_vrr_cleanups[k].entry.dpy_id = 0x800U + k;
        nv_rs_retained_vrr_cleanups[k].entry.park = make_mock_vrr_park();
    }
    mock_tracked_kfree_ptr = nv_rs_retained_vrr_cleanups[0].entry.park;
    mock_tracked_kfree_hits = 0U;
    /* Two overflow sessions: 10 ready (h_client=0) + 8 gated (distinct h_clients) = 18 more,
     * plus the first (0x80, 0x800, 0) record carrying VRR teardown only. */
    struct nv_rs_kms_retained_session *s_rdy = calloc(1, sizeof(*s_rdy));
    INIT_LIST_HEAD(&s_rdy->link);
    INIT_LIST_HEAD(&s_rdy->retained_mem_list);
    s_rdy->gpu_id = 0x80U; s_rdy->h_client = 0U; s_rdy->unquiesced_vrr_count = 11U;
    for (u32 k = 0; k < 10U; k++) {
        s_rdy->unquiesced_vrr[k].vrr_pending = true;
        s_rdy->unquiesced_vrr[k].dpy_id = 0x820U + k;
        s_rdy->unquiesced_vrr[k].park = make_mock_vrr_park();
    }
    s_rdy->unquiesced_vrr[10].vrr_pending = true;
    s_rdy->unquiesced_vrr[10].power_off_pending = false;
    s_rdy->unquiesced_vrr[10].has_vrr_head = true;
    s_rdy->unquiesced_vrr[10].vrr_head = 2U; /* Distinct VRR owner head + teardown metadata */
    s_rdy->unquiesced_vrr[10].sor_proto = 9U;
    s_rdy->unquiesced_vrr[10].mode.pixel_clock_khz = 594000U;
    s_rdy->unquiesced_vrr[10].dpy_id = 0x800U;
    s_rdy->unquiesced_vrr[10].park = make_mock_vrr_park();
    list_add_tail(&s_rdy->link, &nv_rs_retained_session_list);

    for (u32 c = 0; c < 8U; c++) {
        struct nv_rs_kms_retained_session *s_g = calloc(1, sizeof(*s_g));
        INIT_LIST_HEAD(&s_g->link);
        INIT_LIST_HEAD(&s_g->retained_mem_list);
        s_g->gpu_id = 0x80U; s_g->h_client = 0xc1d08000U + c; s_g->unquiesced_vrr_count = 1U;
        s_g->unquiesced_vrr[0].vrr_pending = true;
        s_g->unquiesced_vrr[0].dpy_id = 0x840U + c;
        s_g->unquiesced_vrr[0].park = make_mock_vrr_park();
        list_add_tail(&s_g->link, &nv_rs_retained_session_list);
    }

    mock_rm_free_op_status = 0x65U;
    mock_oom = true;
    kms_vrr_drain_and_park_at_exit();
    mock_oom = false;
    assert(list_empty(&nv_rs_retained_session_list));
    assert(mock_tracked_kfree_hits == 1U); /* Duplicate park record freed exactly once on merge! */
    mock_tracked_kfree_ptr = NULL;
    assert(count_core_parked(0x80U) == 50U); /* 32 + 10 + 8 = 50 distinct parked, ZERO dropped! */
    assert(nv_rs_modeset_vrr_has_unquiesced(0x80U));
    /* Verify BOTH flags, BOTH distinct cleanup owners (vrr_head=2, head=3), and VRR teardown
     * metadata survived the merge on 0x800U BEFORE cancel! */
    {
        struct nv_rs_modeset_parked_vrr *p800 = NULL, *cur_p;
        list_for_each_entry(cur_p, &nv_rs_parked_vrr_list, link) {
            if (cur_p->gpu_id == 0x80U && cur_p->dpy_id == 0x800U) {
                assert(p800 == NULL);
                p800 = cur_p;
            }
        }
        assert(p800 != NULL && p800->vrr_pending == 1U && p800->power_off_pending == 1U);
        assert(p800->head == 3U && p800->has_vrr_head == 1U && p800->vrr_head == 2U);
        assert(p800->sor_proto == 9U && p800->mode.pixel_clock_khz == 594000U);
    }
    for (u32 k = 0; k < 32U; k++)
        assert(nv_rs_modeset_vrr_has_parked_dpy(0x80U, 0x800U + k));
    for (u32 k = 0; k < 10U; k++)
        assert(nv_rs_modeset_vrr_has_parked_dpy(0x80U, 0x820U + k));
    for (u32 c = 0; c < 8U; c++)
        assert(nv_rs_modeset_vrr_has_parked_dpy(0x80U, 0x840U + c));

    /* Settle all 8 gated clients -> all 50 become ready and take cleanly! */
    mock_rm_free_op_seq_len = 0U;
    mock_rm_free_op_status = 0U;
    nv_rs_modeset_dma_reclaim(0x80U);
    assert(!nv_rs_modeset_vrr_has_unquiesced(0x80U));

    /* Also verify nv_rs_modeset_vrr_cancel_power_off() on core parked entries:
     * - 0x800U has vrr_pending + power_off_pending -> clears ONLY power_off_pending!
     * - 0x899U has power_off_pending only -> dropped and freed! */
    nv_rs_modeset_vrr_park_rec(make_parked_vrr_rec(0x80U, 0U, 0x899U, 0U, 1U));
    assert(count_core_parked(0x80U) == 51U);
    nv_rs_modeset_vrr_cancel_power_off(0x80U, 0x800U);
    nv_rs_modeset_vrr_cancel_power_off(0x80U, 0x899U);
    assert(count_core_parked(0x80U) == 50U);
    assert(nv_rs_modeset_vrr_has_parked_dpy(0x80U, 0x800U));
    assert(!nv_rs_modeset_vrr_has_parked_dpy(0x80U, 0x899U));

    /* Verify taking all 50 ready entries yields 50 distinct records and 0x800U has
     * power_off_pending==0 && vrr_pending==1! */
    u32 taken_80 = 0U;
    bool saw_800 = false;
    while (nv_rs_modeset_vrr_take_one_ready(0x80U, &tmp_out)) {
        assert(tmp_out != NULL);
        if (tmp_out->dpy_id == 0x800U) {
            assert(tmp_out->vrr_pending == 1U && tmp_out->power_off_pending == 0U);
            saw_800 = true;
        }
        free(tmp_out);
        taken_80++;
    }
    assert(taken_80 == 50U && saw_800 && count_core_parked(0x80U) == 0U);

    /* Also exercise non-OOM kms_vrr_exit_drain_gpu() parking 40 failing displays on one GPU
     * (32 retained + 8 overflow) through the unbounded multi-pass exit drain with 0 drops! */
    for (u32 k = 0; k < NV_RS_KMS_MAX_RETAINED_VRR; k++) {
        nv_rs_retained_vrr_cleanups[k].active = true;
        nv_rs_retained_vrr_cleanups[k].gpu_id = 0x81U;
        nv_rs_retained_vrr_cleanups[k].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[k].entry.dpy_id = 0x900U + k;
        nv_rs_retained_vrr_cleanups[k].entry.park = make_mock_vrr_park();
    }
    struct nv_rs_kms_retained_session *s_81 = calloc(1, sizeof(*s_81));
    INIT_LIST_HEAD(&s_81->link);
    INIT_LIST_HEAD(&s_81->retained_mem_list);
    s_81->gpu_id = 0x81U; s_81->h_client = 0U; s_81->unquiesced_vrr_count = 8U;
    for (u32 k = 0; k < 8U; k++) {
        s_81->unquiesced_vrr[k].vrr_pending = true;
        s_81->unquiesced_vrr[k].dpy_id = 0x920U + k;
        s_81->unquiesced_vrr[k].park = make_mock_vrr_park();
    }
    list_add_tail(&s_81->link, &nv_rs_retained_session_list);
    mock_fail_vrr_all = true;
    u32 parked_81 = 0U, dropped_81 = 0U;
    kms_vrr_exit_drain_gpu(0x81U, &parked_81, &dropped_81);
    mock_fail_vrr_all = false;
    assert(parked_81 == 40U && dropped_81 == 0U && count_core_parked(0x81U) == 40U);
    assert(list_empty(&nv_rs_retained_session_list));
    u32 taken_81 = 0U;
    while (nv_rs_modeset_vrr_take_one_ready(0x81U, &tmp_out)) {
        free(tmp_out);
        taken_81++;
    }
    assert(taken_81 == 40U && count_core_parked(0x81U) == 0U);

    /* PRRT_kwDOV-kH5s7Ervrx: a live VRR-enabled head reserves a slot in
     * dev->vrr_pending_cleanups[] so another display cannot steal the last free slot. */
    {
        struct nv_rs_kms_device d_res;
        memset(&d_res, 0, sizeof(d_res));
        for (u32 k = 0; k < NV_RS_KMS_MAX_CONNECTORS - 1U; k++) {
            d_res.vrr_pending_cleanups[k].vrr_pending = true;
            d_res.vrr_pending_cleanups[k].dpy_id = (1U << k);
        }
        d_res.heads[0].hw_vrr_enabled = true;
        d_res.heads[0].hw_dpy_id = (1U << 20);
        assert(kms_vrr_count_free_cleanup_slots(&d_res) == 1U);
        assert(kms_vrr_count_reserved_head_slots(&d_res, 0U, 0U) == 1U);
        /* Adopting an unrelated retained slot must NOT steal head 0's reserved slot! */
        struct nv_rs_kms_vrr_cleanup extra;
        memset(&extra, 0, sizeof(extra));
        extra.vrr_pending = true;
        extra.dpy_id = (1U << 21);
        assert(!kms_vrr_adopt_slot_locked(&d_res, &extra));
        assert(kms_vrr_count_free_cleanup_slots(&d_res) == 1U);
    }

    /* PRRT_kwDOV-kH5s7Ervr1 + PRRT_kwDOV-kH5s7FAtly: retained DSC power_off_mask rejected at exit
     * AND unquiesced retained-session unquiesced_power_off_mask MUST both park in core (preserving
     * quiescence gating on h_client != 0) using pre-reserved storage without exit-time allocation! */
    nv_rs_retained_dsc_cleanups[0].active = true;
    nv_rs_retained_dsc_cleanups[0].gpu_id = 0x82U;
    nv_rs_retained_dsc_cleanups[0].power_off_mask = (1U << 5);
    nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
    struct nv_rs_kms_retained_session *s_82 = calloc(1, sizeof(*s_82));
    INIT_LIST_HEAD(&s_82->link);
    INIT_LIST_HEAD(&s_82->retained_mem_list);
    s_82->gpu_id = 0x82U;
    s_82->h_client = 0xc1d00082U;
    s_82->unquiesced_power_off_mask = (1U << 6);
    s_82->dsc_park = make_mock_vrr_park();
    list_add_tail(&s_82->link, &nv_rs_retained_session_list);
    mock_rm_free_op_status = 0x65U;
    mock_fail_power_off = true;
    kms_vrr_drain_and_park_at_exit();
    mock_fail_power_off = false;
    assert(count_core_parked(0x82U) == 2U);
    /* (1 << 5) was already quiesced (h_client == 0) so take_one_ready returns it now;
     * (1 << 6) stays gated until client 0xc1d00082 is settled! */
    assert(nv_rs_modeset_vrr_take_one_ready(0x82U, &tmp_out) &&
           tmp_out->dsc_power_off_mask == (1U << 5) &&
           tmp_out->vrr_pending == 0U && tmp_out->h_client == 0U);
    free(tmp_out);
    assert(!nv_rs_modeset_vrr_take_one_ready(0x82U, &tmp_out));
    mock_rm_free_op_status = 0U;
    nv_rs_modeset_vrr_settle_gpu(0x82U, true);
    assert(nv_rs_modeset_vrr_take_one_ready(0x82U, &tmp_out) &&
           tmp_out->dsc_power_off_mask == (1U << 6) &&
           tmp_out->vrr_pending == 0U);
    free(tmp_out);
    assert(count_core_parked(0x82U) == 0U);

    /* Core unload drain: quiesced GPU releases parked VRAM token; unquiesced GPU keeps it;
     * and remaining parked VRR records are freed cleanly! */
    nv_rs_modeset_vram_park_rec(make_mock_vram_park(), 0x70U, 0xc1d00070U, 0x7001ULL);
    nv_rs_modeset_vram_park_rec(make_mock_vram_park(), 0x71U, 0xc1d00071U, 0x7101ULL);
    nv_rs_modeset_vrr_park_rec(make_parked_vrr_rec(0x72U, 0U, 0x720U, 1U, 0U));
    mock_quiesced_gpu = 0x70U;
    vram_free_before = mock_vram_free_calls;
    nv_rs_modeset_dma_drain();
    assert(mock_vram_free_calls == vram_free_before + 1 &&
           mock_vram_freed_tokens[vram_free_before] == 0x7001ULL);
    assert(count_parked_vram(0x70U) == 0U && count_parked_vram(0x71U) == 0U);
    assert(count_core_parked_all() == 0U);
    assert(mock_rm_free_op_calls > 0U);

    /* Case 11 (PRRT_kwDOV-kH5s7EtMUx): DSC/FEC cleanup prerequisites survive exit drain,
     * session-mask handoff, and fallback-table handoff into core parking, and reload
     * restores them to dev->dsc_teardown_* (NOT a power-off-only VRR slot). */
    {
        struct nv_rs_kms_device dev_reload;
        struct nv_rs_kms_retained_session *sess;
        mock_open_gpu_rc = 0;
        mock_fail_power_off = false;
        mock_pwr_off_calls = 0;
        memset(nv_rs_retained_dsc_cleanups, 0, sizeof(nv_rs_retained_dsc_cleanups));

        /* 11a (PRRT_kwDOV-kH5s7FAtly): Main exit drain path when DSC/FEC teardown fails under OOM
         * (gpu 0x710, dpy 0x04 has sink+fec+power_off): bits stay set, power-off stays deferred,
         * and all prerequisites park using pre-reserved dsc_park with ZERO exit-time kzalloc! */
        mock_fail_dsc_teardown = true;
        mock_oom_on_dsc_fail = true;
        mock_dsc_teardown_calls = 0;
        nv_rs_retained_dsc_cleanups[0].active = true;
        nv_rs_retained_dsc_cleanups[0].gpu_id = 0x710U;
        nv_rs_retained_dsc_cleanups[0].sink_mask = 0x04U;
        nv_rs_retained_dsc_cleanups[0].fec_mask = 0x04U;
        nv_rs_retained_dsc_cleanups[0].fec_ready_mask = 0x04U;
        nv_rs_retained_dsc_cleanups[0].power_off_mask = 0x04U;
        nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
        kms_vrr_drain_and_park_at_exit();
        mock_fail_dsc_teardown = false;
        mock_oom_on_dsc_fail = false;
        mock_oom = false;
        assert(mock_dsc_teardown_calls == 1);
        /* Must NOT power off while DSC/FEC cleanup is still pending! */
        assert(mock_pwr_off_calls == 0);
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x710U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x710U);
        assert(dev_reload.dsc_teardown_sink_mask == 0U);
        assert(dev_reload.dsc_teardown_fec_mask == 0x04U);
        assert(dev_reload.dsc_teardown_fec_ready_mask == 0U);
        assert(dev_reload.dsc_pending_power_off_mask == 0U);
        assert(dev_reload.vrr_pending_cleanups[0].dpy_id == 0U);
        free(dev_reload.dsc_park);

        /* 11d (PRRT_kwDOV-kH5s7EvCdM / PRRT_kwDOV-kH5s7Eva1J): When DSC/FEC teardown succeeds
         * at exit for a display with BOTH DSC/FEC prerequisites AND a pending VRR cleanup,
         * DSC teardown MUST run BEFORE VRR teardown and monitor power-off for dpy 0x20,
         * leaving nothing parked. */
        mock_fail_dsc_teardown = false;
        mock_dsc_teardown_calls = 0;
        mock_vrr_teardown_calls = 0;
        mock_pwr_off_calls = 0;
        mock_exit_ev_n = 0U;
        nv_rs_retained_dsc_cleanups[0].active = true;
        nv_rs_retained_dsc_cleanups[0].gpu_id = 0x713U;
        nv_rs_retained_dsc_cleanups[0].sink_mask = 0x20U;
        nv_rs_retained_dsc_cleanups[0].fec_mask = 0x20U;
        nv_rs_retained_dsc_cleanups[0].fec_ready_mask = 0x20U;
        nv_rs_retained_dsc_cleanups[0].power_off_mask = 0U;
        nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
        memset(&nv_rs_retained_vrr_cleanups[0], 0, sizeof(nv_rs_retained_vrr_cleanups[0]));
        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x713U;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x20U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
        kms_vrr_drain_and_park_at_exit();
        assert(mock_dsc_teardown_calls == 1 && mock_vrr_teardown_calls == 1 && mock_pwr_off_calls == 1);
        assert(mock_exit_ev_n == 3U);
        assert(mock_exit_ev_type[0] == EXIT_EV_DSC && mock_exit_ev_dpy[0] == 0x20U);
        assert(mock_exit_ev_type[1] == EXIT_EV_VRR && mock_exit_ev_dpy[1] == 0x20U);
        assert(mock_exit_ev_type[2] == EXIT_EV_PWR && mock_exit_ev_dpy[2] == 0x20U);
        assert(count_core_parked(0x713U) == 0U);
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x713U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x713U);
        assert(dev_reload.dsc_teardown_sink_mask == 0U &&
               dev_reload.dsc_teardown_fec_mask == 0U &&
               dev_reload.dsc_teardown_fec_ready_mask == 0U &&
               dev_reload.dsc_pending_power_off_mask == 0U &&
               dev_reload.vrr_pending_cleanups[0].dpy_id == 0U);

        /* 11e (PRRT_kwDOV-kH5s7E1M9l + PRRT_kwDOV-kH5s7FAtly): failed DSC teardown under OOM with
         * power-off pending ONLY in a VRR slot (dsc power_off_mask == 0) MUST NOT attempt monitor
         * power-off, and reload MUST recover BOTH DSC prerequisites and the deferred power-off
         * VRR slot (plus head retry bit) with ZERO exit-time allocation! */
        mock_fail_dsc_teardown = true;
        mock_oom_on_dsc_fail = true;
        mock_dsc_teardown_calls = 0;
        mock_vrr_teardown_calls = 0;
        mock_pwr_off_calls = 0;
        memset(nv_rs_retained_dsc_cleanups, 0, sizeof(nv_rs_retained_dsc_cleanups));
        nv_rs_retained_dsc_cleanups[0].active = true;
        nv_rs_retained_dsc_cleanups[0].gpu_id = 0x714U;
        nv_rs_retained_dsc_cleanups[0].sink_mask = 0x40U;
        nv_rs_retained_dsc_cleanups[0].fec_mask = 0x40U;
        nv_rs_retained_dsc_cleanups[0].fec_ready_mask = 0x40U;
        nv_rs_retained_dsc_cleanups[0].power_off_mask = 0U;
        nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
        memset(&nv_rs_retained_vrr_cleanups[0], 0, sizeof(nv_rs_retained_vrr_cleanups[0]));
        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x714U;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x40U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.head = 0U;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
        kms_vrr_drain_and_park_at_exit();
        mock_fail_dsc_teardown = false;
        mock_oom_on_dsc_fail = false;
        mock_oom = false;
        assert(mock_dsc_teardown_calls == 1 && mock_vrr_teardown_calls == 1 && mock_pwr_off_calls == 0);
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x714U;
        dev_reload.num_heads = 2U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x714U);
        /* Arch #2: GPU-side source FEC mask survives reload while sink-side DSC & power-off
         * are retired so a replacement sink on display 0x40U is never powered off! */
        assert(dev_reload.dsc_teardown_sink_mask == 0U &&
               dev_reload.dsc_teardown_fec_mask == 0x40U &&
               dev_reload.dsc_teardown_fec_ready_mask == 0U &&
               dev_reload.vrr_pending_cleanups[0].dpy_id == 0U &&
               dev_reload.dsc_pending_power_off_mask == 0U);
        free(dev_reload.dsc_park);

        /* 11b (PRRT_kwDOV-kH5s7FAtly): Session-mask handoff under OOM (gpu 0x711, unquiesced
         * h_client 0xc711, dpy 0x08) uses pre-reserved s->dsc_park with ZERO exit-time kzalloc! */
        sess = calloc(1, sizeof(*sess));
        INIT_LIST_HEAD(&sess->link);
        INIT_LIST_HEAD(&sess->retained_mem_list);
        sess->gpu_id = 0x711U;
        sess->h_client = 0xc711U;
        sess->unquiesced_sink_mask = 0x08U;
        sess->unquiesced_fec_mask = 0x08U;
        sess->unquiesced_power_off_mask = 0x08U;
        sess->dsc_park = make_mock_vrr_park();
        list_add_tail(&sess->link, &nv_rs_retained_session_list);
        {
            u32 kz_before = mock_kzalloc_calls;
            mock_rm_free_op_status = 0x65U;
            mock_oom = true;
            kms_vrr_drain_and_park_at_exit();
            mock_oom = false;
            assert(mock_kzalloc_calls == kz_before);
        }
        mock_rm_free_op_status = 0U;
        mock_rm_free_op_expect_client = 0U;
        nv_rs_modeset_dma_reclaim(0x711U);
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x711U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x711U);
        assert(dev_reload.dsc_teardown_sink_mask == 0U);
        assert(dev_reload.dsc_teardown_fec_mask == 0x08U);
        assert(dev_reload.dsc_pending_power_off_mask == 0U);
        free(dev_reload.dsc_park);

        /* 11c (PRRT_kwDOV-kH5s7FAtly): Fallback-table handoff under OOM when exit drain cannot
         * open GPU (gpu 0x712, dpy 0x10) uses pre-reserved r->park with ZERO exit-time kzalloc;
         * on reload, source-side fec_mask survives while sink-side masks retire cleanly. */
        mock_open_gpu_rc = -ENODEV;
        nv_rs_retained_dsc_cleanups[0].active = true;
        nv_rs_retained_dsc_cleanups[0].gpu_id = 0x712U;
        nv_rs_retained_dsc_cleanups[0].sink_mask = 0x10U;
        nv_rs_retained_dsc_cleanups[0].fec_mask = 0x10U;
        nv_rs_retained_dsc_cleanups[0].fec_ready_mask = 0x10U;
        nv_rs_retained_dsc_cleanups[0].power_off_mask = 0x10U;
        nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
        mock_oom = true;
        kms_vrr_drain_and_park_at_exit();
        mock_oom = false;
        mock_open_gpu_rc = 0;
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x712U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x712U);
        assert(dev_reload.dsc_teardown_sink_mask == 0U);
        assert(dev_reload.dsc_teardown_fec_mask == 0x10U);
        assert(dev_reload.dsc_teardown_fec_ready_mask == 0U);
        assert(dev_reload.dsc_pending_power_off_mask == 0U);
        free(dev_reload.dsc_park);

        /* 11d (PRRT_kwDOV-kH5s7E72r_): Even if dsc_pending_power_off_mask has a bit with no
         * DSC teardown bits remaining, exit-time drain MUST NOT power off the display while
         * VRR teardown for that same dpy_id failed and was parked! */
        mock_vrr_teardown_calls = 0;
        mock_pwr_off_calls = 0;
        mock_fail_vrr_all = true;
        nv_rs_retained_dsc_cleanups[0].active = true;
        nv_rs_retained_dsc_cleanups[0].gpu_id = 0x715U;
        nv_rs_retained_dsc_cleanups[0].power_off_mask = 0x80U;
        nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x715U;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x80U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.head = 0U;
        nv_rs_retained_vrr_cleanups[0].entry.park = make_mock_vrr_park();
        kms_vrr_drain_and_park_at_exit();
        mock_fail_vrr_all = false;
        assert(mock_vrr_teardown_calls == 1 && mock_pwr_off_calls == 0);
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x715U;
        dev_reload.num_heads = 2U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x715U);
        assert(dev_reload.dsc_pending_power_off_mask == 0U);
        assert(dev_reload.vrr_pending_cleanups[0].vrr_pending &&
               dev_reload.vrr_pending_cleanups[0].vrr_steps == KMS_VRR_STEP_RM &&
               !dev_reload.vrr_pending_cleanups[0].power_off_pending &&
               dev_reload.vrr_pending_cleanups[0].dpy_id == 0x80U);
        free(dev_reload.vrr_pending_cleanups[0].park);

        /* 11f (PRRT_kwDOV-kH5s7FCGVi): DSC/FEC-only cleanups (power_off_mask == 0, no VRR) in
         * BOTH nv_rs_retained_dsc_cleanups[] AND quiesced retained sessions (h_client == 0)
         * MUST be collected into drain_gpus[] and attempted at module exit (draining cleanly on
         * success, and parking zero-alloc under OOM on failure)! */
        mock_dsc_teardown_calls = 0;
        mock_fail_dsc_teardown = false;
        nv_rs_retained_dsc_cleanups[0].active = true;
        nv_rs_retained_dsc_cleanups[0].gpu_id = 0x716U;
        nv_rs_retained_dsc_cleanups[0].sink_mask = 0x20U;
        nv_rs_retained_dsc_cleanups[0].fec_mask = 0x20U;
        nv_rs_retained_dsc_cleanups[0].power_off_mask = 0U;
        nv_rs_retained_dsc_cleanups[0].park = make_mock_vrr_park();
        kms_vrr_drain_and_park_at_exit();
        assert(mock_dsc_teardown_calls == 1 && !nv_rs_retained_dsc_cleanups[0].active);
        assert(count_core_parked(0x716U) == 0U);

        mock_dsc_teardown_calls = 0;
        mock_fail_dsc_teardown = true;
        mock_oom_on_dsc_fail = true;
        sess = calloc(1, sizeof(*sess));
        INIT_LIST_HEAD(&sess->link);
        INIT_LIST_HEAD(&sess->retained_mem_list);
        sess->gpu_id = 0x717U;
        sess->h_client = 0U;
        sess->unquiesced_sink_mask = 0x40U;
        sess->unquiesced_fec_mask = 0x40U;
        sess->unquiesced_fec_ready_mask = 0x40U;
        sess->unquiesced_power_off_mask = 0U;
        sess->dsc_park = make_mock_vrr_park();
        list_add_tail(&sess->link, &nv_rs_retained_session_list);
        kms_vrr_drain_and_park_at_exit();
        mock_oom = false;
        mock_oom_on_dsc_fail = false;
        mock_fail_dsc_teardown = false;
        assert(mock_dsc_teardown_calls == 1 && list_empty(&nv_rs_retained_session_list));
        assert(count_core_parked(0x717U) == 1U);
        memset(&dev_reload, 0, sizeof(dev_reload));
        dev_reload.gpu_id = 0x717U;
        kms_vrr_reclaim_parked_locked(&dev_reload, 0x717U);
        assert(dev_reload.dsc_teardown_sink_mask == 0U &&
               dev_reload.dsc_teardown_fec_mask == 0x40U &&
               dev_reload.dsc_teardown_fec_ready_mask == 0U &&
               dev_reload.dsc_pending_power_off_mask == 0U);
        free(dev_reload.dsc_park);
    }

    /* Case 12 (PRRT_kwDOV-kH5s7EtoV7): Retained sysmem entries in s->retained_mem_list are
     * transferred into core-owned retention on unload when h_client != 0, stay alive while
     * RM free fails, and release DMA/pages/device refs once reclaim confirms root teardown;
     * when h_client == 0, unload releases them immediately. */
    {
        struct nv_rs_kms_retained_session *sess;
        struct nv_rs_kms_mem_entry *ent;
        struct device fake_dev = { .refs = 2 };
        struct page fake_pg = { .dummy = 1 };
        struct page **pg_arr = calloc(1, sizeof(*pg_arr));
        struct sg_table *sgt = calloc(1, sizeof(*sgt));
        pg_arr[0] = &fake_pg;

        mock_dma_unmap_sgt_calls = 0;
        mock_sg_free_calls = 0;
        mock_put_device_calls = 0;
        mock_put_page_calls = 0;
        mock_release_pin_calls = 0;

        sess = calloc(1, sizeof(*sess));
        INIT_LIST_HEAD(&sess->link);
        INIT_LIST_HEAD(&sess->retained_mem_list);
        sess->gpu_id = 0x720U;
        sess->h_client = 0xc720U;
        ent = calloc(1, sizeof(*ent));
        INIT_LIST_HEAD(&ent->link);
        ent->mem.pages = pg_arr;
        ent->mem.page_count = 1U;
        ent->mem.sysmem_pin_token = 0x999ULL;
        ent->sysmem_dma_sgt = sgt;
        ent->sysmem_dma_dev = &fake_dev;
        ent->sysmem_park = calloc(1, sizeof(*ent->sysmem_park));
        mock_sysmem_track[0] = ent;
        mock_sysmem_track[1] = ent->sysmem_park;
        mock_sysmem_track[2] = pg_arr;
        mock_sysmem_track[3] = sgt;
        memset(mock_sysmem_frees, 0, sizeof(mock_sysmem_frees));
        list_add_tail(&ent->link, &sess->retained_mem_list);
        list_add_tail(&sess->link, &nv_rs_retained_session_list);

        kms_vrr_drain_and_park_at_exit();
        /* Unload frees the original mem_entry on handoff while parking record, page array,
         * and sg_table stay live while h_client 0xc720 is unconfirmed. */
        assert(mock_sysmem_frees[0] == 1U && mock_sysmem_frees[1] == 0U &&
               mock_sysmem_frees[2] == 0U && mock_sysmem_frees[3] == 0U);
        assert(mock_dma_unmap_sgt_calls == 0 && mock_put_device_calls == 0 &&
               mock_put_page_calls == 0 && mock_release_pin_calls == 0);
        assert(!list_empty(&nv_rs_retained_sysmem_list));

        /* Failed reclaim keeps sysmem parked; FREE must target owning RM root 0xc720. */
        mock_rm_free_op_expect_client = 0xc720U;
        mock_rm_free_op_status = 0x65U;
        assert(nv_rs_modeset_dma_reclaim(0x720U) == 0U);
        assert(mock_sysmem_frees[0] == 1U && mock_sysmem_frees[1] == 0U &&
               mock_sysmem_frees[2] == 0U && mock_sysmem_frees[3] == 0U);
        assert(mock_dma_unmap_sgt_calls == 0 && !list_empty(&nv_rs_retained_sysmem_list));

        /* Confirmed reclaim releases DMA, sg_table, device ref, pages, and pin token,
         * freeing park, page array, and sg_table exactly once with strict unmap/pin ordering. */
        mock_expect_dma_dev = &fake_dev;
        mock_expect_dma_sgt = sgt;
        mock_expect_dma_dir = DMA_TO_DEVICE;
        mock_expect_page = &fake_pg;
        mock_expect_pin_token = 0x999ULL;
        mock_rel_n = 0U;
        mock_rm_free_op_expect_client = 0xc720U;
        mock_rm_free_op_status = 0U;
        assert(nv_rs_modeset_dma_reclaim(0x720U) == 1U);
        mock_rm_free_op_expect_client = 0U;
        assert(list_empty(&nv_rs_retained_sysmem_list));
        assert(mock_sysmem_frees[0] == 1U && mock_sysmem_frees[1] == 1U &&
               mock_sysmem_frees[2] == 1U && mock_sysmem_frees[3] == 1U);
        assert(mock_dma_unmap_sgt_calls == 1 && mock_sg_free_calls == 1 &&
               mock_put_device_calls == 1 && mock_put_page_calls == 1 &&
               mock_release_pin_calls == 1 && fake_dev.refs == 1);
        {
            int i_unmap = mock_rel_first_index(REL_EV_DMA_UNMAP);
            int i_sg = mock_rel_first_index(REL_EV_SG_FREE);
            int i_dev = mock_rel_first_index(REL_EV_PUT_DEV);
            int i_page = mock_rel_first_index(REL_EV_PUT_PAGE);
            int i_pin = mock_rel_first_index(REL_EV_PIN);
            assert(i_unmap >= 0 && i_sg > i_unmap && i_dev > i_unmap && i_page > i_unmap && i_pin > i_page);
        }

        /* Confirmed-teardown session (h_client == 0) releases immediately at unload without RM FREE,
         * freeing all 4 allocations (ent, park, pg_arr, sgt) once with strict unmap/pin ordering. */
        u32 free_ops_before_zero = mock_rm_free_op_calls;
        pg_arr = calloc(1, sizeof(*pg_arr));
        sgt = calloc(1, sizeof(*sgt));
        pg_arr[0] = &fake_pg;
        sess = calloc(1, sizeof(*sess));
        INIT_LIST_HEAD(&sess->link);
        INIT_LIST_HEAD(&sess->retained_mem_list);
        sess->gpu_id = 0x721U;
        sess->h_client = 0U;
        ent = calloc(1, sizeof(*ent));
        INIT_LIST_HEAD(&ent->link);
        ent->mem.pages = pg_arr;
        ent->mem.page_count = 1U;
        ent->mem.sysmem_pin_token = 0xaaaULL;
        ent->sysmem_dma_sgt = sgt;
        ent->sysmem_dma_dev = &fake_dev;
        ent->sysmem_park = calloc(1, sizeof(*ent->sysmem_park));
        mock_sysmem_track[0] = ent;
        mock_sysmem_track[1] = ent->sysmem_park;
        mock_sysmem_track[2] = pg_arr;
        mock_sysmem_track[3] = sgt;
        memset(mock_sysmem_frees, 0, sizeof(mock_sysmem_frees));
        list_add_tail(&ent->link, &sess->retained_mem_list);
        list_add_tail(&sess->link, &nv_rs_retained_session_list);
        mock_expect_dma_dev = &fake_dev;
        mock_expect_dma_sgt = sgt;
        mock_expect_dma_dir = DMA_TO_DEVICE;
        mock_expect_page = &fake_pg;
        mock_expect_pin_token = 0xaaaULL;
        mock_rel_n = 0U;
        kms_vrr_drain_and_park_at_exit();
        mock_expect_dma_dev = NULL;
        mock_expect_dma_sgt = NULL;
        mock_expect_page = NULL;
        mock_expect_pin_token = 0ULL;
        assert(mock_rm_free_op_calls == free_ops_before_zero);
        assert(mock_sysmem_frees[0] == 1U && mock_sysmem_frees[1] == 1U &&
               mock_sysmem_frees[2] == 1U && mock_sysmem_frees[3] == 1U);
        memset(mock_sysmem_track, 0, sizeof(mock_sysmem_track));
        assert(mock_dma_unmap_sgt_calls == 2 && mock_sg_free_calls == 2 &&
               mock_put_device_calls == 2 && mock_put_page_calls == 2 &&
               mock_release_pin_calls == 2 &&
               fake_dev.refs == 0 && list_empty(&nv_rs_retained_sysmem_list));
        {
            int i_unmap = mock_rel_first_index(REL_EV_DMA_UNMAP);
            int i_sg = mock_rel_first_index(REL_EV_SG_FREE);
            int i_dev = mock_rel_first_index(REL_EV_PUT_DEV);
            int i_page = mock_rel_first_index(REL_EV_PUT_PAGE);
            int i_pin = mock_rel_first_index(REL_EV_PIN);
            assert(i_unmap >= 0 && i_sg > i_unmap && i_dev > i_unmap && i_page > i_unmap && i_pin > i_page);
        }
    }

    /* 13. PRRT_kwDOV-kH5s7E2_1g + PRRT_kwDOV-kH5s7E3aXv: invoke production nv_rs_modeset_exit()
     * directly with BOTH a retained VRR cleanup and a retained LUT DMA buffer whose exit-side
     * kms_rm_free_status() fails -> verifies module exit attempts root FREE for 0xc730U, executes
     * BOTH kms_vrr_drain_and_park_at_exit() AND kms_park_retained_luts_at_exit(), preserves the
     * parked DMA slot and owning client 0xc730U, and reclaims cleanly back to baseline. */
    {
        int slots_base = mock_retained_slots_held;
        u32 free_st_before = mock_rm_free_status_calls;
        struct nv_rs_kms_retained_luts *rlut = calloc(1, sizeof(*rlut));
        int dummy_wq = 1;
        assert(rlut);
        INIT_LIST_HEAD(&rlut->link);
        INIT_LIST_HEAD(&rlut->retained_vram_list);
        rlut->gpu_id = 0x730U;
        rlut->h_client = 0xc730U;
        rlut->bufs[0] = make_mock_dma_buf(0x730U);
        rlut->bufs[0].cpu_va = (void *)0xdeadbeefULL;
        rlut->bufs[0].dma_addr = 0x730000ULL;
        rlut->bufs[0].size = 0x5000ULL;
        assert(mock_retained_slots_held == slots_base + 1);
        list_add_tail(&rlut->link, &nv_rs_retained_lut_list);

        memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));
        nv_rs_retained_vrr_cleanups[0].active = true;
        nv_rs_retained_vrr_cleanups[0].gpu_id = 0x730U;
        nv_rs_retained_vrr_cleanups[0].entry.dpy_id = 0x400U;
        nv_rs_retained_vrr_cleanups[0].entry.vrr_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.power_off_pending = true;
        nv_rs_retained_vrr_cleanups[0].entry.park = calloc(1, sizeof(*nv_rs_retained_vrr_cleanups[0].entry.park));

        mock_open_gpu_rc = -EBUSY;
        mock_rm_free_status_val = 0x65U; /* Explicit exit-side kms_rm_free_status() failure so LUT parks */
        mock_rm_free_status_last_root = 0U;
        mock_rm_free_status_last_parent = ~0U;
        mock_rm_free_status_last_old = 0U;
        nv_rs_sysfs_nvidia_modeset_linked = true;
        nv_rs_modeset_compat_registered = true;
        nv_rs_kms_wq = &dummy_wq;

        nv_rs_modeset_exit();

        assert(mock_exit_bar1_unreg == 1 && mock_exit_cb_unreg == 1 &&
               mock_exit_sysfs_rm == 1 && mock_exit_retire_sess == 1 &&
               mock_exit_misc_dereg == 2 && mock_exit_wq_destroy == 1);
        assert(!nv_rs_sysfs_nvidia_modeset_linked && !nv_rs_modeset_compat_registered && nv_rs_kms_wq == NULL);
        /* PRRT_kwDOV-kH5s7FAtmf: verify all three handles (h_root, h_parent, h_old) on exit-side root FREE. */
        assert(mock_rm_free_status_calls == free_st_before + 1U &&
               mock_rm_free_status_last_root == 0xc730U &&
               mock_rm_free_status_last_parent == 0U &&
               mock_rm_free_status_last_old == 0xc730U);
        assert(!nv_rs_retained_vrr_cleanups[0].active);
        assert(!nv_rs_modeset_vrr_has_unquiesced(0x730U) &&
               nv_rs_modeset_vrr_has_parked_dpy(0x730U, 0x400U));
        assert(list_empty(&nv_rs_retained_lut_list));
        assert(!list_empty(&nv_rs_retained_dma_list));
        {
            struct nv_rs_retained_dma *parked =
                list_first_entry(&nv_rs_retained_dma_list, struct nv_rs_retained_dma, link);
            assert(parked->gpu_id == 0x730U && parked->h_client == 0xc730U);
        }
        assert(mock_retained_slots_held == slots_base + 1);

        /* Clean up parked test state, requiring reclaim FREE to target client 0xc730U. */
        mock_rm_free_op_expect_client = 0xc730U;
        mock_rm_free_op_status = 0U;
        assert(nv_rs_modeset_dma_reclaim(0x730U) == 1U);
        mock_rm_free_op_expect_client = 0U;
        mock_rm_free_status_val = 0U;
        assert(list_empty(&nv_rs_retained_dma_list) && mock_retained_slots_held == slots_base);
        {
            struct nv_rs_modeset_parked_vrr *tmp_v = NULL;
            assert(nv_rs_modeset_vrr_take_one_ready(0x730U, &tmp_v) && tmp_v != NULL);
            assert(tmp_v->dpy_id == 0x400U);
            free(tmp_v);
        }
        mock_open_gpu_rc = 0;
    }

    /* 14. PRRT_kwDOV-kH5s7GazqR: 17 ready core records on one GPU while all 32 local
     * retention slots belong to other GPUs MUST refill tmp_dev from core in batches so
     * record #17 is attempted; a failed record is kept out of the current pass (never
     * retried indefinitely) and re-parked cleanly once the drain finishes. */
    {
        u32 idx;
        int rm_calls_before = mock_vrr_teardown_calls;

        memset(nv_rs_retained_vrr_cleanups, 0, sizeof(nv_rs_retained_vrr_cleanups));
        for (idx = 0U; idx < NV_RS_KMS_MAX_RETAINED_VRR; idx++) {
            nv_rs_retained_vrr_cleanups[idx].active = true;
            nv_rs_retained_vrr_cleanups[idx].gpu_id = 0x790U;
            nv_rs_retained_vrr_cleanups[idx].entry.dpy_id = 1U << (idx & 15U);
            nv_rs_retained_vrr_cleanups[idx].entry.vrr_pending = true;
            nv_rs_retained_vrr_cleanups[idx].entry.vrr_steps = KMS_VRR_STEP_RM;
            nv_rs_retained_vrr_cleanups[idx].entry.park = make_mock_vrr_park();
        }
        for (idx = 0U; idx < 17U; idx++) {
            struct nv_rs_modeset_parked_vrr *rec = make_mock_vrr_park();
            rec->gpu_id = 0x740U;
            rec->h_client = 0U;
            rec->dpy_id = 1U << idx;
            rec->vrr_pending = 1U;
            rec->vrr_steps = KMS_VRR_STEP_RM;
            nv_rs_modeset_vrr_park_rec(rec);
        }
        assert(count_core_parked(0x740U) == 17U);

        /* Fail only dpy_id == BIT(0) so batch 1 fails 1 record + drains 15, batch 2
         * refills from core and drains record #17 (BIT(16)) without retrying BIT(0). */
        mock_fail_vrr_dpy = 1U << 0;
        mock_open_gpu_rc = 0;
        {
            u32 parked = 0U, dropped = 0U;
            kms_vrr_exit_drain_gpu(0x740U, &parked, &dropped);
            assert(parked == 1U && dropped == 0U);
        }
        mock_fail_vrr_dpy = 0U;
        assert(mock_vrr_teardown_calls == rm_calls_before + 17);
        assert(count_core_parked(0x740U) == 1U);
        assert(nv_rs_modeset_vrr_has_parked_dpy(0x740U, 1U << 0));
        assert(!nv_rs_modeset_vrr_has_parked_dpy(0x740U, 1U << 16));

        /* Clean up test state. */
        {
            struct nv_rs_modeset_parked_vrr *tmp_v = NULL;
            assert(nv_rs_modeset_vrr_take_one_ready(0x740U, &tmp_v) && tmp_v != NULL);
            assert(tmp_v->dpy_id == (1U << 0));
            free(tmp_v);
        }
        for (idx = 0U; idx < NV_RS_KMS_MAX_RETAINED_VRR; idx++) {
            free(nv_rs_retained_vrr_cleanups[idx].entry.park);
            memset(&nv_rs_retained_vrr_cleanups[idx], 0,
                   sizeof(nv_rs_retained_vrr_cleanups[idx]));
        }
    }
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_vrr_exit_drain_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, core_funcs, modeset_funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)



# cc_cmd() is defined near the top of this module so all fixtures honor CC.


class TestDrmSemsurfRefcount(unittest.TestCase):
    def test_drm_semsurf_wait_cb_fifo_and_atomic_safety(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static void nv_rs_semsurf_put_wcb("),
                extract_function(source, "static void nv_rs_semsurf_drop_wait_list("),
                extract_function(source, "static void nv_rs_semsurf_drop_queued("),
                extract_function(source, "static int nv_rs_semsurf_signal_retry("),
                extract_function(source, "static void nv_rs_semsurf_drain_pending("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_work("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_fn("),
            ]
        )
        harness = r"""
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint64_t u64;
typedef int atomic_t;
typedef int spinlock_t;
typedef struct { int refs; } refcount_t;
struct mutex { int dummy; };
struct completion { bool done; };

#define THIS_MODULE ((void *)0x1)
#define pr_err_ratelimited(...) ((void)0)
#define usleep_range(lo, hi) ((void)(lo), (void)(hi))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define lockdep_assert_held(m) ((void)(m))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define spin_lock(l) do { *(l) = 1; } while (0)
#define spin_unlock(l) do { *(l) = 0; } while (0)
#define spin_lock_irqsave(l, f) do { *(l) = 1; (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { *(l) = 0; (void)(f); } while (0)
#define atomic_cmpxchg(p, old, nv) ({ int _cur = *(p); if (_cur == (old)) *(p) = (nv); _cur; })
#define atomic_read(p) (*(p))
static inline void init_completion(struct completion *c) { c->done = false; }
static inline void complete_all(struct completion *c) { c->done = true; }

static inline void refcount_set(refcount_t *r, int n) { r->refs = n; }
static inline void refcount_inc(refcount_t *r) { assert(r->refs > 0); r->refs++; }
static inline void refcount_dec(refcount_t *r) { assert(r->refs > 1); r->refs--; }
static inline bool refcount_dec_and_test(refcount_t *r) {
    assert(r->refs > 0);
    return --r->refs == 0;
}

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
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
#define list_first_entry(h, type, member) container_of((h)->next, type, member)
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_entry((head)->next, typeof(*pos), member), \
         n = list_entry(pos->member.next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = n, n = list_entry(n->member.next, typeof(*n), member))

struct dma_fence { int refs; };
struct dma_fence_cb { int dummy; };
struct work_struct { int dummy; };
struct workqueue_struct { int dummy; };
struct nv_rs_kms_semsurf { int id; };
struct drm_gem_object { int refs; };

struct nv_rs_gem_object {
    struct drm_gem_object base;
    struct nv_rs_kms_semsurf *semsurf;
    spinlock_t fence_signal_lock;
    struct list_head fence_signal_list;
    struct mutex fence_signal_mutex;
    struct mutex fence_ctx_lifecycle_lock;
    atomic_t fence_signal_err;
    unsigned int fence_ctx_open_handles;
    u64 fence_ctx_gen;
    bool fence_ctx_closing;
};

struct nv_rs_semsurf_wait_cb {
    struct dma_fence_cb cb;
    struct list_head node;
    struct list_head pending_link;
    struct work_struct signal_work;
    struct completion handoff_done;
    struct dma_fence *in_fence;
    refcount_t refs;
    struct nv_rs_kms_semsurf *semsurf;
    struct nv_rs_gem_object *ctx_gem;
    u64 ctx_gen;
    u64 index;
    u64 pre_wait_value;
    u64 post_wait_value;
    bool fired;
    bool drop_only;
    unsigned int retry_us;
};

static spinlock_t nv_rs_pending_waits_lock;
static struct workqueue_struct dummy_wq;
static struct workqueue_struct *nv_rs_fence_wq = &dummy_wq;
static bool nv_rs_drm_exiting = false;
static bool in_atomic_ctx = false;
static bool mock_queue_fail = false;
static struct work_struct *queued_wq_work = NULL;
static struct work_struct *scheduled_sys_work = NULL;
static int mod_refs = 0;
static int live_allocs = 0;
static int mock_signal_calls = 0;
static int mock_eagain_budget = 0;
static int mock_signal_rc = 0;
static u64 signaled_log[8];
static int signaled_log_n = 0;

static void module_put(void *m) {
    (void)m;
    assert(!in_atomic_ctx);
    assert(mod_refs > 0);
    mod_refs--;
}
static void drm_gem_object_put(struct drm_gem_object *obj) {
    assert(!in_atomic_ctx);
    assert(obj->refs > 0);
    obj->refs--;
}
static void dma_fence_put(struct dma_fence *f) {
    assert(!in_atomic_ctx);
    assert(f && f->refs > 0);
    f->refs--;
}
static void kfree(void *p) {
    assert(!in_atomic_ctx);
    assert(live_allocs > 0);
    live_allocs--;
    free(p);
}
static bool queue_work(struct workqueue_struct *wq, struct work_struct *w) {
    assert(wq == &dummy_wq);
    /* Handoff invariant: nv_rs_pending_waits_lock must remain held across
     * pending_link removal and queue_work so close cannot slip in between. */
    if (in_atomic_ctx)
        assert(nv_rs_pending_waits_lock == 1);
    if (mock_queue_fail) return false;
    queued_wq_work = w;
    return true;
}
static bool schedule_work(struct work_struct *w) {
    if (in_atomic_ctx)
        assert(nv_rs_pending_waits_lock == 1);
    if (mock_queue_fail) return false;
    scheduled_sys_work = w;
    return true;
}

static int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 idx, u64 pre, u64 val) {
    assert(pre < val);
    (void)ss; (void)idx;
    assert(!in_atomic_ctx);
    mock_signal_calls++;
    if (mock_eagain_budget > 0) {
        mock_eagain_budget--;
        return -EAGAIN;
    }
    if (mock_signal_rc != 0)
        return mock_signal_rc;
    assert(signaled_log_n < 8);
    signaled_log[signaled_log_n++] = val;
    return 0;
}


"""
        cases = r"""
static struct nv_rs_semsurf_wait_cb *alloc_wcb(struct nv_rs_gem_object *gem,
                                               struct nv_rs_kms_semsurf *ss,
                                               struct dma_fence *fence,
                                               u64 val) {
    struct nv_rs_semsurf_wait_cb *wcb = calloc(1, sizeof(*wcb));
    assert(wcb);
    live_allocs++;
    INIT_LIST_HEAD(&wcb->node);
    INIT_LIST_HEAD(&wcb->pending_link);
    init_completion(&wcb->handoff_done);
    refcount_set(&wcb->refs, 1);
    wcb->in_fence = fence;
    fence->refs++;
    wcb->semsurf = ss;
    wcb->ctx_gem = gem;
    wcb->index = 3;
    wcb->post_wait_value = val;
    gem->base.refs++;
    mod_refs++;
    return wcb;
}

int main(void) {
    struct nv_rs_kms_semsurf ss = { .id = 7 };
    struct nv_rs_gem_object gem;
    struct dma_fence fence = { .refs = 0 };
    struct nv_rs_semsurf_wait_cb *wcb;

    memset(&gem, 0, sizeof(gem));
    gem.base.refs = 1;
    gem.semsurf = &ss;
    INIT_LIST_HEAD(&gem.fence_signal_list);

    /* 1. Atomic dma_fence_cb enqueues & schedules signal_work without signaling in atomic ctx. */
    wcb = alloc_wcb(&gem, &ss, &fence, 99);
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(wcb->fired && queued_wq_work == &wcb->signal_work);
    assert(mock_signal_calls == 0 && gem.base.refs == 2 && mod_refs == 1 && fence.refs == 1);

    /* 2. Transient -EAGAIN retries in worker and succeeds; all refs drop cleanly. */
    mock_eagain_budget = 2;
    nv_rs_semsurf_wait_cb_work(queued_wq_work);
    assert(mock_signal_calls == 3 && signaled_log_n == 1 && signaled_log[0] == 99);
    assert(list_empty(&gem.fence_signal_list));
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);

    /* A deferred registration keeps its original work and list references
     * across allocation pressure, then publishes exactly once. */
    wcb = alloc_wcb(&gem, &ss, &fence, 100);
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    mock_signal_rc = -ENOMEM;
    queued_wq_work = NULL;
    nv_rs_semsurf_wait_cb_work(&wcb->signal_work);
    assert(!list_empty(&gem.fence_signal_list) && queued_wq_work == &wcb->signal_work);
    assert(wcb->refs.refs == 2 && !atomic_read(&gem.fence_signal_err));
    assert(wcb->retry_us == 1000);
    for (unsigned i = 0; i < 6; i++)
        nv_rs_semsurf_wait_cb_work(queued_wq_work);
    assert(wcb->retry_us == 16000 && wcb->refs.refs == 2);
    mock_signal_rc = 0;
    nv_rs_semsurf_wait_cb_work(queued_wq_work);
    assert(signaled_log_n == 2 && signaled_log[1] == 100);
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);

    /* 3. Strict FIFO ordering: queued callback (val=5) drains BEFORE inline wait (val=1). */
    signaled_log_n = 0;
    queued_wq_work = NULL;
    wcb = alloc_wcb(&gem, &ss, &fence, 5);
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(queued_wq_work == &wcb->signal_work);
    /* Inline -ENOENT path drains pending first, then signals val=1. */
    nv_rs_semsurf_drain_pending(&gem);
    assert(nv_rs_semsurf_signal_retry(&gem, &ss, 3, 0, 1) == 0);
    assert(signaled_log_n == 2 && signaled_log[0] == 5 && signaled_log[1] == 1);
    /* Deferred worker runs later on empty list and drops its worker ref cleanly. */
    nv_rs_semsurf_wait_cb_work(queued_wq_work);
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);

    /* 4. Fallback to schedule_work when nv_rs_fence_wq == NULL, plus error propagation. */
    nv_rs_fence_wq = NULL;
    scheduled_sys_work = NULL;
    wcb = alloc_wcb(&gem, &ss, &fence, 123);
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(scheduled_sys_work == &wcb->signal_work);
    mock_signal_rc = -ERANGE;
    nv_rs_semsurf_wait_cb_work(scheduled_sys_work);
    mock_signal_rc = 0;
    assert(atomic_read(&gem.fence_signal_err) == -ERANGE);
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);
    nv_rs_fence_wq = &dummy_wq;

    /* 5. Rejected queue_work leaves wcb on fence_signal_list without freeing in atomic ctx,
     *    and nv_rs_semsurf_drop_queued cleans it up safely in process context! */
    wcb = alloc_wcb(&gem, &ss, &fence, 201);
    mock_queue_fail = true;
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    mock_queue_fail = false;
    assert(!list_empty(&gem.fence_signal_list) && wcb->refs.refs == 1);
    assert(gem.base.refs == 2 && mod_refs == 1 && fence.refs == 1 && live_allocs == 1);
    nv_rs_semsurf_drop_queued(&gem);
    assert(list_empty(&gem.fence_signal_list));
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);

    /* 6. fence_ctx_closing stops -EAGAIN retry loop after 1 attempt (no 20-retry spin). */
    gem.fence_ctx_closing = true;
    mock_signal_calls = 0;
    mock_eagain_budget = 20;
    assert(nv_rs_semsurf_signal_retry(&gem, &ss, 3, 0, 77) == -EAGAIN);
    assert(mock_signal_calls == 1);
    mock_eagain_budget = 0;

    /* 7. Fired callback racing after fence_ctx_closing: must NOT drop GEM/module/fence
     *    refs in atomic context, must mark drop_only=true, and worker drops all refs
     *    in process context without calling semsurf_signal. */
    mock_signal_calls = 0;
    queued_wq_work = NULL;
    wcb = alloc_wcb(&gem, &ss, &fence, 303);
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(wcb->fired && wcb->drop_only && wcb->handoff_done.done);
    assert(queued_wq_work == &wcb->signal_work);
    assert(gem.base.refs == 2 && mod_refs == 1 && fence.refs == 1 && live_allocs == 1);
    nv_rs_semsurf_wait_cb_work(queued_wq_work);
    assert(mock_signal_calls == 0);
    assert(list_empty(&gem.fence_signal_list));
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);

    /* 8. Fired callback after fence_ctx_closing with rejected queue_work: still atomic-safe,
     *    dropped safely in process context by drop_queued with zero semsurf_signal calls. */
    mock_signal_calls = 0;
    wcb = alloc_wcb(&gem, &ss, &fence, 404);
    mock_queue_fail = true;
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    mock_queue_fail = false;
    assert(wcb->fired && wcb->drop_only && wcb->handoff_done.done);
    assert(!list_empty(&gem.fence_signal_list) && wcb->refs.refs == 1);
    assert(gem.base.refs == 2 && mod_refs == 1 && fence.refs == 1);
    nv_rs_semsurf_drop_queued(&gem);
    assert(mock_signal_calls == 0 && list_empty(&gem.fence_signal_list));
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);

    /* 9. Stale generation wcb firing after context reopened to new generation: marked
     *    drop_only and never signals the reopened context. */
    gem.fence_ctx_closing = false;
    gem.fence_ctx_gen = 2;
    mock_signal_calls = 0;
    queued_wq_work = NULL;
    wcb = alloc_wcb(&gem, &ss, &fence, 505);
    wcb->ctx_gen = 1;
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(wcb->drop_only && queued_wq_work == &wcb->signal_work);
    nv_rs_semsurf_wait_cb_work(queued_wq_work);
    assert(mock_signal_calls == 0);
    assert(gem.base.refs == 1 && mod_refs == 0 && fence.refs == 0 && live_allocs == 0);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "drm_semsurf_wait_cb_fifo_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_drm_module_refcount_zero_on_orphan_wait_and_fence_teardown_races(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                "static bool nv_rs_cancel_active_fences(struct nv_rs_gem_object *match_ctx);",
                "static bool nv_rs_cancel_pending_waits(struct nv_rs_gem_object *match_ctx);",
                "static void nv_rs_semsurf_drop_queued(struct nv_rs_gem_object *ctx_gem);",
                extract_function(source, "static int nv_rs_gem_open_object("),
                extract_function(source, "static void nv_rs_gem_close_object("),
                extract_function(source, "static void nv_rs_fence_release_work("),
                extract_function(source, "static void nv_rs_fence_release("),
                extract_function(source, "static void nv_rs_semsurf_waiter_fired("),
                extract_function(source, "static void nv_rs_semsurf_timeout_work("),
                extract_function(source, "static bool nv_rs_cancel_active_fences("),
                extract_function(source, "static bool nv_rs_prime_fence_read_sem("),
                extract_function(source, "static void nv_rs_prime_poll_work("),
                extract_function(source, "static struct dma_fence *nv_rs_create_prime_fence("),
                extract_function(source, "static struct dma_fence *nv_rs_create_semsurf_fence("),
                extract_function(source, "static void nv_rs_semsurf_put_wcb("),
                extract_function(source, "static void nv_rs_semsurf_drop_wcb_if_queued("),
                extract_function(source, "static bool nv_rs_cancel_pending_waits("),
                extract_function(source, "static void nv_rs_semsurf_drop_wait_list("),
                extract_function(source, "static void nv_rs_semsurf_drop_queued("),
                extract_function(source, "static int nv_rs_semsurf_signal_retry("),
                extract_function(source, "static void nv_rs_semsurf_drain_pending("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_work("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_fn("),
                extract_function(source, "static int nv_rs_ioctl_semsurf_fence_wait("),
            ]
        )
        harness = r"""
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t  u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;
typedef int atomic_t;
typedef long long atomic64_t;
typedef int spinlock_t;
typedef struct { int refs; } refcount_t;
struct mutex { int dummy; };
struct completion { bool done; };

#define THIS_MODULE ((void *)0x1)
#define GFP_KERNEL 0
#define NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS 5000U
#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095L)
#define PTR_ERR(p) ((int)(intptr_t)(p))
#define msecs_to_jiffies(ms) ((unsigned long)(ms))
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
#define pr_err_ratelimited(...) ((void)0)
#define usleep_range(lo, hi) ((void)(lo), (void)(hi))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define __iomem
#define __force
#define readl(p) (*(const volatile u32 *)(p))
#define spin_lock_init(l) do { *(l) = 0; } while (0)
#define spin_lock(l) do { *(l) = 1; } while (0)
#define spin_unlock(l) do { *(l) = 0; } while (0)
#define spin_lock_irqsave(l, f) do { *(l) = 1; (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { *(l) = 0; (void)(f); } while (0)
#define lockdep_assert_held(m) ((void)(m))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define atomic_read(p) (*(p))
#define atomic_set(p, v) do { *(p) = (v); } while (0)
#define atomic_xchg(p, nv) ({ int _old = *(p); *(p) = (nv); _old; })
#define atomic_cmpxchg(p, old, nv) ({ int _cur = *(p); if (_cur == (old)) *(p) = (nv); _cur; })
#define atomic64_inc_return(p) (++(*(p)))
static inline void init_completion(struct completion *c) { c->done = false; }
static inline void complete_all(struct completion *c) { c->done = true; }
static inline void wait_for_completion(struct completion *c) { assert(c->done); }

static inline void refcount_set(refcount_t *r, int n) { r->refs = n; }
static inline void refcount_inc(refcount_t *r) { assert(r->refs > 0); r->refs++; }
static inline void refcount_dec(refcount_t *r) { assert(r->refs > 1); r->refs--; }
static inline bool refcount_dec_and_test(refcount_t *r) {
    assert(r->refs > 0);
    return --r->refs == 0;
}

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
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
#define list_first_entry(h, type, member) container_of((h)->next, type, member)
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_entry((head)->next, typeof(*pos), member), \
         n = list_entry(pos->member.next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = n, n = list_entry(n->member.next, typeof(*n), member))

enum nv_rs_gem_kind {
    NV_RS_GEM_NVKMS = 0,
    NV_RS_GEM_DMABUF = 1,
    NV_RS_GEM_USERMEMORY = 2,
    NV_RS_GEM_FENCE_CTX = 3,
    NV_RS_GEM_PRIME_FENCE_CTX = 4,
};

struct dma_fence;
struct dma_fence_cb;
typedef void (*dma_fence_func_t)(struct dma_fence *fence, struct dma_fence_cb *cb);
struct dma_fence_ops {
    void (*release)(struct dma_fence *fence);
};
struct dma_fence_cb {
    struct list_head node;
    dma_fence_func_t func;
};
struct dma_fence {
    const struct dma_fence_ops *ops;
    spinlock_t *lock;
    struct list_head cb_list;
    int refs;
    int error;
    bool signaled;
};

struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct {
    work_func_t func;
    bool queued;
};
struct delayed_work {
    struct work_struct work;
    bool pending;
};
struct workqueue_struct { int dummy; };

struct drm_device { void *dev_private; };
struct drm_file { int unused; };
struct nv_rs_kms_memory {
    void *kmap_addr;
    size_t size;
    bool is_vidmem;
    u64 bar1_cookie;
    struct mutex bar1_lock;
    bool bar1_revoked;
};
struct nv_rs_kms_semsurf { int id; };
struct nv_rs_kms_semsurf_waiter { int id; };
struct drm_gem_object {
    int refs;
    u32 handle_count;
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    enum nv_rs_gem_kind kind;
    struct nv_rs_kms_memory *kms_mem;
    void __iomem *prime_bar1_io;
    struct nv_rs_kms_semsurf *semsurf;
    u64 fence_ctx_id;
    u64 fence_sem_index;
    atomic64_t fence_seqno;
    spinlock_t fence_signal_lock;
    struct list_head fence_signal_list;
    struct mutex fence_signal_mutex;
    struct mutex fence_ctx_lifecycle_lock;
    atomic_t fence_signal_err;
    unsigned int fence_ctx_open_handles;
    u64 fence_ctx_gen;
    bool fence_ctx_closing;
};
struct nv_rs_semsurf_fence {
    struct dma_fence base;
    spinlock_t lock;
    struct list_head active_link;
    struct nv_rs_gem_object *ctx_gem;
    struct nv_rs_kms_semsurf *semsurf;
    struct nv_rs_kms_semsurf_waiter *waiter;
    struct delayed_work timeout_work;
    struct work_struct release_work;
    u64 ctx_gen;
    u32 prime_thresh;
    unsigned long prime_deadline;
    bool done;
    bool timeout_armed;
};
struct nv_rs_semsurf_wait_cb {
    struct dma_fence_cb cb;
    struct list_head node;
    struct list_head pending_link;
    struct work_struct signal_work;
    struct completion handoff_done;
    struct dma_fence *in_fence;
    refcount_t refs;
    struct nv_rs_kms_semsurf *semsurf;
    struct nv_rs_gem_object *ctx_gem;
    u64 ctx_gen;
    u64 index;
    u64 pre_wait_value;
    u64 post_wait_value;
    bool fired;
    bool drop_only;
    unsigned int retry_us;
};
struct drm_nvidia_semsurf_fence_wait_params {
    u32 fence_context_handle;
    s32 fd;
    u64 pre_wait_value;
    u64 post_wait_value;
};

static bool nv_rs_drm_exiting = false;
static unsigned long jiffies = 1000UL;
static struct workqueue_struct dummy_wq;
static struct workqueue_struct *nv_rs_fence_wq = &dummy_wq;
static spinlock_t nv_rs_active_fences_lock;
static struct list_head nv_rs_active_fences = { &nv_rs_active_fences, &nv_rs_active_fences };
static spinlock_t nv_rs_pending_waits_lock;
static struct list_head nv_rs_pending_waits = { &nv_rs_pending_waits, &nv_rs_pending_waits };

static int g_mod_refs = 0;
static int g_mod_get_calls = 0;
static int g_mod_put_calls = 0;
static int g_live_allocs = 0;
static bool g_try_mod_fail = false;
static bool g_oom_fail = false;
static bool g_queue_w_fail = false;
static bool g_queue_dw_fail = false;
static int g_add_cb_mode = 0; /* 0=normal, 1=fire+drain immediately, 2=close ctx during add_cb, 3=return -EINVAL */
static bool g_fire_during_remove_cb = false;
static int g_reg_waiter_mode = 0; /* 0=pending, 1=already signaled, 2=error, 3=fire immediately, 4=close ctx during reg */
static struct nv_rs_kms_semsurf_waiter g_fake_waiter = { .id = 1 };
static bool g_waiter_live = false;
static int g_cancel_waiter_calls = 0;
static int g_signal_calls = 0;
static int g_signal_rc = 0;
static struct nv_rs_gem_object *g_lookup_gem = NULL;
static struct dma_fence *g_sync_fd_fence = NULL;
static struct work_struct *g_wq_items[64];
static int g_wq_count = 0;

static void nv_rs_fence_release(struct dma_fence *fence);
static const struct dma_fence_ops nv_rs_semsurf_fence_ops = {
    .release = nv_rs_fence_release,
};

static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *o) {
    return (struct nv_rs_gem_object *)o;
}
static bool drm_dev_enter(struct drm_device *d, int *idx) { (void)d; *idx = 0; return true; }
static void drm_dev_exit(int idx) { (void)idx; }
static bool try_module_get(void *m) {
    (void)m;
    if (g_try_mod_fail) return false;
    g_mod_refs++;
    g_mod_get_calls++;
    return true;
}
static void module_put(void *m) {
    (void)m;
    assert(g_mod_refs > 0);
    g_mod_refs--;
    g_mod_put_calls++;
}
static void *kzalloc(size_t sz, int fl) {
    (void)fl;
    if (g_oom_fail) return NULL;
    void *p = calloc(1, sz);
    assert(p);
    g_live_allocs++;
    return p;
}
static void kfree(void *p) {
    if (!p) return;
    assert(g_live_allocs > 0);
    g_live_allocs--;
    free(p);
}
static void drm_gem_object_get(struct drm_gem_object *o) { o->refs++; }
static void drm_gem_object_put(struct drm_gem_object *o) { assert(o && o->refs > 0); o->refs--; }
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *fp, u32 h) {
    (void)fp; (void)h;
    if (!g_lookup_gem) return NULL;
    g_lookup_gem->base.refs++;
    return &g_lookup_gem->base;
}
static void INIT_WORK(struct work_struct *w, work_func_t fn) { w->func = fn; w->queued = false; }
static void INIT_DELAYED_WORK(struct delayed_work *dw, work_func_t fn) {
    dw->work.func = fn; dw->work.queued = false; dw->pending = false;
}
static bool queue_work(struct workqueue_struct *wq, struct work_struct *w) {
    (void)wq;
    if (g_queue_w_fail || w->queued) return false;
    w->queued = true;
    assert(g_wq_count < 64);
    g_wq_items[g_wq_count++] = w;
    return true;
}
static bool schedule_work(struct work_struct *w) { return queue_work(NULL, w); }
static bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long d) {
    (void)wq; (void)d;
    if (g_queue_dw_fail || dw->pending) return false;
    dw->pending = true;
    return true;
}
static bool schedule_delayed_work(struct delayed_work *dw, unsigned long d) {
    return queue_delayed_work(NULL, dw, d);
}
static bool cancel_delayed_work(struct delayed_work *dw) {
    if (!dw->pending) return false;
    dw->pending = false;
    return true;
}
static bool cancel_delayed_work_sync(struct delayed_work *dw) {
    return cancel_delayed_work(dw);
}
static void flush_workqueue(struct workqueue_struct *wq) {
    (void)wq;
    while (g_wq_count > 0) {
        struct work_struct *w = g_wq_items[0];
        memmove(&g_wq_items[0], &g_wq_items[1], (size_t)(g_wq_count - 1) * sizeof(w));
        g_wq_count--;
        w->queued = false;
        w->func(w);
    }
}
static bool flush_work(struct work_struct *target) {
    for (int i = 0; i < g_wq_count; i++) {
        if (g_wq_items[i] == target) {
            memmove(&g_wq_items[i], &g_wq_items[i + 1], (size_t)(g_wq_count - i - 1) * sizeof(target));
            g_wq_count--;
            target->queued = false;
            target->func(target);
            return true;
        }
    }
    return false;
}

static void dma_fence_init(struct dma_fence *f, const struct dma_fence_ops *ops,
                           spinlock_t *lock, u64 ctx, u64 seqno) {
    (void)ctx; (void)seqno;
    f->ops = ops;
    f->lock = lock;
    INIT_LIST_HEAD(&f->cb_list);
    f->refs = 1;
    f->error = 0;
    f->signaled = false;
}
static void dma_fence_get(struct dma_fence *f) { assert(f && f->refs > 0); f->refs++; }
static struct dma_fence *dma_fence_get_rcu(struct dma_fence *f) {
    if (!f || f->refs <= 0) return NULL;
    f->refs++;
    return f;
}
static void dma_fence_put(struct dma_fence *f) {
    assert(f && f->refs > 0);
    f->refs--;
    if (f->refs == 0 && f->ops && f->ops->release)
        f->ops->release(f);
}
static void dma_fence_free(struct dma_fence *f) { kfree(f); }
static void dma_fence_set_error(struct dma_fence *f, int err) { f->error = err; }
static void dma_fence_signal(struct dma_fence *f) {
    struct dma_fence_cb *cb, *tmp;
    if (f->signaled) return;
    f->signaled = true;
    list_for_each_entry_safe(cb, tmp, &f->cb_list, node) {
        list_del_init(&cb->node);
        cb->func(f, cb);
    }
}
static struct dma_fence *sync_file_get_fence(int fd) {
    (void)fd;
    if (!g_sync_fd_fence) return NULL;
    dma_fence_get(g_sync_fd_fence);
    return g_sync_fd_fence;
}
static int dma_fence_add_callback(struct dma_fence *f, struct dma_fence_cb *cb,
                                  dma_fence_func_t func) {
    if (g_add_cb_mode == 3) return -EINVAL;
    if (f->signaled) return -ENOENT;
    INIT_LIST_HEAD(&cb->node);
    cb->func = func;
    list_add_tail(&cb->node, &f->cb_list);
    if (g_add_cb_mode == 1) {
        /* Simulate immediate signal + full worker drain before ioctl resumes! */
        dma_fence_signal(f);
        flush_workqueue(nv_rs_fence_wq);
    } else if (g_add_cb_mode == 2) {
        /* Simulate concurrent close marking context closing while add_callback runs! */
        g_lookup_gem->fence_ctx_closing = true;
    }
    return 0;
}
static bool dma_fence_remove_callback(struct dma_fence *f, struct dma_fence_cb *cb) {
    if (g_fire_during_remove_cb && !f->signaled) {
        g_fire_during_remove_cb = false;
        dma_fence_signal(f);
        return false;
    }
    if (list_empty(&cb->node)) return false;
    list_del_init(&cb->node);
    return true;
}

static int mock_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss, u64 idx, u64 wv,
                                        void (*cb)(void *), void *ctx,
                                        struct nv_rs_kms_semsurf_waiter **out_w) {
    (void)ss; (void)idx; (void)wv;
    *out_w = NULL;
    if (g_reg_waiter_mode == 1) return 1;
    if (g_reg_waiter_mode == 2) return -EAGAIN;
    if (g_reg_waiter_mode == 3) {
        /* Waiter fires synchronously BEFORE create arms timeout_work! */
        cb(ctx);
        return 0;
    }
    g_waiter_live = true;
    *out_w = &g_fake_waiter;
    if (g_reg_waiter_mode == 4)
        g_lookup_gem->fence_ctx_closing = true;
    return 0;
}
static bool mock_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *ss,
                                       struct nv_rs_kms_semsurf_waiter *w) {
    (void)ss; (void)w;
    g_cancel_waiter_calls++;
    if (!g_waiter_live) return false;
    g_waiter_live = false;
    return true;
}
static int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 idx, u64 pre, u64 val) {
    assert(pre < val);
    (void)ss; (void)idx; (void)val;
    g_signal_calls++;
    return g_signal_rc;
}
static struct {
    int (*semsurf_register_waiter)(struct nv_rs_kms_semsurf *, u64, u64,
                                   void (*)(void *), void *,
                                   struct nv_rs_kms_semsurf_waiter **);
    bool (*semsurf_cancel_waiter)(struct nv_rs_kms_semsurf *,
                                  struct nv_rs_kms_semsurf_waiter *);
} nv_kms = {
    .semsurf_register_waiter = mock_semsurf_register_waiter,
    .semsurf_cancel_waiter = mock_semsurf_cancel_waiter,
};
static bool cancel_ok = true;
static bool nv_rs_kms_semsurf_cancel_advances(struct nv_rs_kms_semsurf *ss) {
    (void)ss;
    return cancel_ok;
}
"""
        cases = r"""
static void init_semsurf_ctx(struct nv_rs_gem_object *gem, struct nv_rs_kms_semsurf *ss) {
    struct drm_file fp = { 0 };
    memset(gem, 0, sizeof(*gem));
    gem->base.refs = 1;
    gem->base.handle_count = 1;
    gem->kind = NV_RS_GEM_FENCE_CTX;
    gem->semsurf = ss;
    gem->fence_ctx_id = 1;
    INIT_LIST_HEAD(&gem->fence_signal_list);
    assert(nv_rs_gem_open_object(&gem->base, &fp) == 0);
}

static void init_foreign_fence(struct dma_fence *f, bool signaled) {
    memset(f, 0, sizeof(*f));
    INIT_LIST_HEAD(&f->cb_list);
    f->refs = 1;
    f->signaled = signaled;
}

int main(void) {
    struct drm_device dev = { .dev_private = (void *)1 };
    struct drm_file fp = { 0 };
    struct nv_rs_kms_semsurf ss = { .id = 42 };
    struct nv_rs_gem_object gem, gem2;
    struct dma_fence foreign, foreign2;
    struct drm_nvidia_semsurf_fence_wait_params wp = {
        .fence_context_handle = 1, .fd = 7, .pre_wait_value = 1, .post_wait_value = 2,
    };

    /* 1. PRIMARY REFCOUNT LEAK REPRODUCER: orphaned unsignaled foreign in_fence in SEMSURF_FENCE_WAIT.
     * Caller drops sync_file immediately; driver MUST retain in_fence while armed and
     * cancel via dma_fence_remove_callback on nv_rs_gem_close_object -> mod_refs == 0! */
    init_semsurf_ctx(&gem, &ss);
    init_foreign_fence(&foreign, false);
    g_lookup_gem = &gem;
    g_sync_fd_fence = &foreign;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign); /* Userspace closes sync_file FD immediately. */
    assert(foreign.refs == 1); /* Driver retains in_fence ref while cb is armed! */
    assert(g_mod_refs == 1 && gem.base.refs == 2 && !list_empty(&nv_rs_pending_waits));

    nv_rs_gem_close_object(&gem.base, &fp); /* Client exits without foreign fence signaling. */
    assert(foreign.refs == 0);
    assert(list_empty(&foreign.cb_list) && list_empty(&nv_rs_pending_waits));
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 2. Fast-fire race: in_fence signals & signal_work drains BEFORE ioctl publishes wcb. */
    init_semsurf_ctx(&gem, &ss);
    init_foreign_fence(&foreign, false);
    g_add_cb_mode = 1;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    g_add_cb_mode = 0;
    dma_fence_put(&foreign);
    assert(foreign.refs == 0 && list_empty(&nv_rs_pending_waits));
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0 && g_signal_calls == 1);

    /* 3. Concurrent close race during dma_fence_add_callback in SEMSURF_FENCE_WAIT:
     *    callback removed before firing -> returns -ENODEV and balances all refs. */
    init_semsurf_ctx(&gem, &ss);
    init_foreign_fence(&foreign, false);
    g_add_cb_mode = 2;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == -ENODEV);
    g_add_cb_mode = 0;
    dma_fence_put(&foreign);
    assert(foreign.refs == 0 && list_empty(&foreign.cb_list) && list_empty(&nv_rs_pending_waits));
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 4. Error & already-signaled paths of SEMSURF_FENCE_WAIT all balance mod_refs == 0. */
    init_semsurf_ctx(&gem, &ss);
    init_foreign_fence(&foreign, true); /* -ENOENT inline path */
    gem.fence_signal_err = -EIO; /* An older failure must not reject this accepted advance. */
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    assert(gem.fence_signal_err == -EIO);
    gem.fence_signal_err = 0;
    dma_fence_put(&foreign);
    assert(foreign.refs == 0 && gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    init_foreign_fence(&foreign, false);
    g_add_cb_mode = 3; /* -EINVAL from dma_fence_add_callback */
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == -EINVAL);
    g_add_cb_mode = 0;
    dma_fence_put(&foreign);
    assert(foreign.refs == 0 && gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    init_foreign_fence(&foreign, false);
    g_oom_fail = true;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == -ENOMEM);
    g_oom_fail = false;
    dma_fence_put(&foreign);
    assert(foreign.refs == 0 && gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    init_foreign_fence(&foreign, false);
    g_try_mod_fail = true;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == -ENODEV);
    g_try_mod_fail = false;
    dma_fence_put(&foreign);
    assert(foreign.refs == 0 && gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 5. Concurrent signal right as nv_rs_cancel_pending_waits calls dma_fence_remove_callback. */
    init_semsurf_ctx(&gem, &ss);
    init_foreign_fence(&foreign, false);
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    g_fire_during_remove_cb = true;
    nv_rs_gem_close_object(&gem.base, &fp);
    assert(foreign.refs == 0 && list_empty(&nv_rs_pending_waits));
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 6a. LEAK #2 REPRODUCER: nv_rs_prime_poll_work re-queue refused while cancel_delayed_work_sync
     * is canceling -> MUST fall back to nv_rs_semsurf_timeout_work and drop timeout_work ref! */
    u32 prime_sem[4] = { 0, 0, 0, 0 };
    struct nv_rs_kms_memory prime_mem = { .kmap_addr = prime_sem, .size = sizeof(prime_sem), .is_vidmem = false };
    struct nv_rs_gem_object pgem;
    memset(&pgem, 0, sizeof(pgem));
    pgem.base.refs = 1;
    pgem.base.handle_count = 1;
    pgem.kind = NV_RS_GEM_PRIME_FENCE_CTX;
    pgem.kms_mem = &prime_mem;
    pgem.fence_ctx_id = 2;
    INIT_LIST_HEAD(&pgem.fence_signal_list);
    assert(nv_rs_gem_open_object(&pgem.base, &fp) == 0);
    struct dma_fence *pf = nv_rs_create_prime_fence(&pgem, 5U);
    assert(!IS_ERR(pf) && g_mod_refs == 1);
    struct nv_rs_semsurf_fence *pnf = container_of(pf, struct nv_rs_semsurf_fence, base);
    pnf->timeout_work.pending = false;
    g_queue_dw_fail = true;
    nv_rs_prime_poll_work(&pnf->timeout_work.work);
    g_queue_dw_fail = false;
    assert(pf->signaled && pf->error == -ETIMEDOUT);
    dma_fence_put(pf);
    flush_workqueue(nv_rs_fence_wq);
    assert(pgem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0 && list_empty(&nv_rs_active_fences));

    /* 6b. nv_rs_create_prime_fence on already-closing ctx or failed queue falls back cleanly. */
    pgem.fence_ctx_closing = true;
    pf = nv_rs_create_prime_fence(&pgem, 5U);
    assert(!IS_ERR(pf) && pf->signaled && pf->error == -ETIMEDOUT);
    dma_fence_put(pf);
    flush_workqueue(nv_rs_fence_wq);
    assert(pgem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0 && list_empty(&nv_rs_active_fences));
    pgem.fence_ctx_closing = false;

    /* 7a. LEAK #3a: waiter fires synchronously BEFORE timeout_work is armed -> no dangling timer! */
    init_semsurf_ctx(&gem, &ss);
    g_reg_waiter_mode = 3;
    struct dma_fence *sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    g_reg_waiter_mode = 0;
    assert(!IS_ERR(sf) && sf->signaled && g_mod_refs == 1);
    struct nv_rs_semsurf_fence *snf = container_of(sf, struct nv_rs_semsurf_fence, base);
    assert(!snf->timeout_work.pending && !snf->timeout_armed && list_empty(&nv_rs_active_fences));
    dma_fence_put(sf);
    flush_workqueue(nv_rs_fence_wq);
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 7b. LEAK #3b: concurrent close during semsurf_register_waiter cancels timeout & waiter! */
    init_semsurf_ctx(&gem, &ss);
    g_reg_waiter_mode = 4;
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    g_reg_waiter_mode = 0;
    assert(!IS_ERR(sf) && sf->signaled && sf->error == -ETIMEDOUT && !g_waiter_live);
    dma_fence_put(sf);
    flush_workqueue(nv_rs_fence_wq);
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 7c. Normal unsignaled semsurf fence canceled by nv_rs_gem_close_object -> mod_refs == 0! */
    init_semsurf_ctx(&gem, &ss);
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    assert(!IS_ERR(sf) && !sf->signaled && g_waiter_live && g_mod_refs == 1);
    dma_fence_put(sf); /* Caller already dropped its ref (e.g. sync_file closed). */
    nv_rs_gem_close_object(&gem.base, &fp);
    assert(!g_waiter_live && gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 7d. semsurf_register_waiter already-signaled (1), error (-EAGAIN), deferred err, and !queued. */
    init_semsurf_ctx(&gem, &ss);
    g_reg_waiter_mode = 1;
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    assert(!IS_ERR(sf) && sf->signaled);
    dma_fence_put(sf);
    flush_workqueue(nv_rs_fence_wq);
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    g_reg_waiter_mode = 2;
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    g_reg_waiter_mode = 0;
    assert(IS_ERR(sf) && PTR_ERR(sf) == -EAGAIN);
    flush_workqueue(nv_rs_fence_wq);
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    gem.fence_signal_err = -EIO;
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    assert(IS_ERR(sf) && PTR_ERR(sf) == -EIO && !g_waiter_live);
    flush_workqueue(nv_rs_fence_wq);
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    g_queue_dw_fail = true;
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    g_queue_dw_fail = false;
    assert(!IS_ERR(sf) && sf->signaled && sf->error == -ETIMEDOUT && !g_waiter_live);
    dma_fence_put(sf);
    flush_workqueue(nv_rs_fence_wq);
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* 8. Stranded fence_signal_list on !queued in wait_cb_fn cleaned by nv_rs_gem_close_object! */
    init_semsurf_ctx(&gem, &ss);
    init_foreign_fence(&foreign, false);
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    g_queue_w_fail = true;
    dma_fence_signal(&foreign); /* Enqueues wcb, queue_work fails -> stranded on fence_signal_list! */
    g_queue_w_fail = false;
    assert(!list_empty(&gem.fence_signal_list) && g_mod_refs == 1);
    nv_rs_gem_close_object(&gem.base, &fp); /* nv_rs_semsurf_drop_queued cleans up stranded wcb! */
    assert(list_empty(&gem.fence_signal_list) && foreign.refs == 0 && gem.base.refs == 1);
    assert(g_mod_refs == 0 && g_live_allocs == 0);

    /* 9. Module exit wildcard cancel (match_ctx == NULL) drains waits & fences across contexts. */
    init_semsurf_ctx(&gem, &ss);
    init_semsurf_ctx(&gem2, &ss);
    init_foreign_fence(&foreign, false);
    init_foreign_fence(&foreign2, false);
    g_lookup_gem = &gem;
    g_sync_fd_fence = &foreign;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    g_lookup_gem = &gem2;
    g_sync_fd_fence = &foreign2;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign2);
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    assert(!IS_ERR(sf));
    dma_fence_put(sf);
    assert(g_mod_refs == 3);
    assert(nv_rs_cancel_pending_waits(NULL));
    assert(nv_rs_cancel_active_fences(NULL));
    flush_workqueue(nv_rs_fence_wq);
    assert(foreign.refs == 0 && foreign2.refs == 0 && !g_waiter_live);
    assert(gem.base.refs == 1 && gem2.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);
    assert(list_empty(&nv_rs_pending_waits) && list_empty(&nv_rs_active_fences));

    /* 10. Two-handle close with stale obj->handle_count == 2: first close keeps
     *     context open & usable; second (last) close tears down exactly once. */
    init_semsurf_ctx(&gem, &ss);
    assert(nv_rs_gem_open_object(&gem.base, &fp) == 0); /* 2nd handle (e.g. PRIME import) */
    gem.base.handle_count = 2; /* DRM decrements handle_count AFTER .close returns! */
    init_foreign_fence(&foreign, false);
    g_lookup_gem = &gem;
    g_sync_fd_fence = &foreign;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    assert(!IS_ERR(sf) && !sf->signaled && g_waiter_live);
    dma_fence_put(sf);
    assert(g_mod_refs == 2);

    /* First close: handle_count is still 2, open_handles goes 2 -> 1. Must NOT tear down! */
    nv_rs_gem_close_object(&gem.base, &fp);
    assert(!gem.fence_ctx_closing && gem.fence_ctx_open_handles == 1);
    assert(!list_empty(&nv_rs_pending_waits) && !list_empty(&nv_rs_active_fences) && g_waiter_live);
    assert(g_mod_refs == 2);

    /* Second close (still seeing obj->handle_count == 2 as in concurrent DRM closes):
     * open_handles goes 1 -> 0 -> MUST tear down everything cleanly! */
    nv_rs_gem_close_object(&gem.base, &fp);
    assert(gem.fence_ctx_closing && gem.fence_ctx_open_handles == 0);
    assert(foreign.refs == 0 && !g_waiter_live);
    assert(list_empty(&nv_rs_pending_waits) && list_empty(&nv_rs_active_fences));
    assert(gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    cancel_ok = false;
    assert(nv_rs_gem_open_object(&gem.base, &fp) == -EBUSY);
    assert(gem.fence_ctx_closing && gem.fence_ctx_gen == 1);
    cancel_ok = true;

    /* 11. PRIME reimport after last-handle close reopens both SEMSURF and PRIME fence contexts. */
    assert(nv_rs_gem_open_object(&gem.base, &fp) == 0);
    assert(!gem.fence_ctx_closing && gem.fence_ctx_open_handles == 1 && gem.fence_ctx_gen == 2);
    init_foreign_fence(&foreign, false);
    g_lookup_gem = &gem;
    g_sync_fd_fence = &foreign;
    g_signal_calls = 0;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    assert(!list_empty(&nv_rs_pending_waits) && g_mod_refs == 1);
    dma_fence_signal(&foreign);
    flush_workqueue(nv_rs_fence_wq);
    assert(g_signal_calls == 1 && foreign.refs == 0 && g_mod_refs == 0);

    sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
    assert(!IS_ERR(sf) && !sf->signaled && g_waiter_live && g_mod_refs == 1);
    dma_fence_put(sf);
    nv_rs_gem_close_object(&gem.base, &fp);
    assert(!g_waiter_live && gem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);

    /* PRIME fence context reopen after close: unmet threshold stays pending instead of -ETIMEDOUT. */
    nv_rs_gem_close_object(&pgem.base, &fp);
    assert(pgem.fence_ctx_closing && pgem.fence_ctx_open_handles == 0);
    assert(nv_rs_gem_open_object(&pgem.base, &fp) == 0);
    assert(!pgem.fence_ctx_closing && pgem.fence_ctx_open_handles == 1 && pgem.fence_ctx_gen == 2);
    prime_sem[0] = 0;
    pf = nv_rs_create_prime_fence(&pgem, 5U);
    assert(!IS_ERR(pf) && !pf->signaled && g_mod_refs == 1 && !list_empty(&nv_rs_active_fences));
    prime_sem[0] = 5;
    pnf = container_of(pf, struct nv_rs_semsurf_fence, base);
    pnf->timeout_work.pending = false;
    nv_rs_prime_poll_work(&pnf->timeout_work.work);
    assert(pf->signaled && pf->error == 0);
    dma_fence_put(pf);
    flush_workqueue(nv_rs_fence_wq);
    assert(pgem.base.refs == 1 && g_mod_refs == 0 && g_live_allocs == 0);
    nv_rs_gem_close_object(&pgem.base, &fp);

    /* Final global invariant: exact conservation of module references across all paths. */
    assert(g_cancel_waiter_calls >= 5);
    assert(g_mod_get_calls > 0 && g_mod_get_calls == g_mod_put_calls && g_mod_refs == 0);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "drm_refleak_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_drm_concurrent_close_reopen_and_callback_handoff_races(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                "static bool nv_rs_cancel_active_fences(struct nv_rs_gem_object *match_ctx);",
                "static bool nv_rs_cancel_pending_waits(struct nv_rs_gem_object *match_ctx);",
                "static void nv_rs_semsurf_drop_queued(struct nv_rs_gem_object *ctx_gem);",
                extract_function(source, "static int nv_rs_gem_open_object("),
                extract_function(source, "static void nv_rs_gem_close_object("),
                extract_function(source, "static void nv_rs_fence_release_work("),
                extract_function(source, "static void nv_rs_fence_release("),
                extract_function(source, "static void nv_rs_semsurf_waiter_fired("),
                extract_function(source, "static void nv_rs_semsurf_timeout_work("),
                extract_function(source, "static bool nv_rs_cancel_active_fences("),
                extract_function(source, "static struct dma_fence *nv_rs_create_semsurf_fence("),
                extract_function(source, "static void nv_rs_semsurf_put_wcb("),
                extract_function(source, "static void nv_rs_semsurf_drop_wcb_if_queued("),
                extract_function(source, "static bool nv_rs_cancel_pending_waits("),
                extract_function(source, "static void nv_rs_semsurf_drop_wait_list("),
                extract_function(source, "static void nv_rs_semsurf_drop_queued("),
                extract_function(source, "static int nv_rs_semsurf_signal_retry("),
                extract_function(source, "static void nv_rs_semsurf_drain_pending("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_work("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_fn("),
                extract_function(source, "static int nv_rs_ioctl_semsurf_fence_wait("),
            ]
        )
        harness = r"""
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef uint8_t  u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;
typedef _Atomic int atomic_t;
typedef _Atomic long long atomic64_t;
typedef pthread_mutex_t spinlock_t;
typedef struct { _Atomic int refs; } refcount_t;
struct mutex { pthread_mutex_t m; };
struct completion {
    pthread_mutex_t m;
    pthread_cond_t cv;
    bool done;
};

#define THIS_MODULE ((void *)0x1)
#define GFP_KERNEL 0
#define NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS 5000U
#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095L)
#define PTR_ERR(p) ((int)(intptr_t)(p))
#define msecs_to_jiffies(ms) ((unsigned long)(ms))
#define pr_err_ratelimited(...) ((void)0)
#define usleep_range(lo, hi) ((void)(lo), (void)(hi))
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define READ_ONCE(x) (*(volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile typeof(x) *)&(x) = (v))
#define spin_lock_init(l) pthread_mutex_init((l), NULL)
#define spin_lock(l) pthread_mutex_lock(l)
#define spin_unlock(l) pthread_mutex_unlock(l)
#define spin_lock_irqsave(l, f) do { (f) = 0; pthread_mutex_lock(l); } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(f); pthread_mutex_unlock(l); } while (0)
#define lockdep_assert_held(mx) ((void)(mx))
#define mutex_init(mx) pthread_mutex_init(&(mx)->m, NULL)
static void (*g_on_mutex_lock)(struct mutex *mx) = NULL;
static inline void mutex_lock(struct mutex *mx) {
    if (g_on_mutex_lock)
        g_on_mutex_lock(mx);
    pthread_mutex_lock(&mx->m);
}
#define mutex_unlock(mx) pthread_mutex_unlock(&(mx)->m)
#define atomic_read(p) atomic_load(p)
#define atomic_set(p, v) atomic_store((p), (v))
#define atomic_xchg(p, nv) atomic_exchange((p), (nv))
static inline int atomic_cmpxchg(atomic_t *p, int old, int nv) {
    int exp = old;
    atomic_compare_exchange_strong(p, &exp, nv);
    return exp;
}
#define atomic64_inc_return(p) (atomic_fetch_add((p), 1) + 1)

static inline void refcount_set(refcount_t *r, int n) { atomic_store(&r->refs, n); }
static inline void refcount_inc(refcount_t *r) {
    int prev = atomic_fetch_add(&r->refs, 1);
    assert(prev > 0);
}
static inline void refcount_dec(refcount_t *r) {
    int prev = atomic_fetch_sub(&r->refs, 1);
    assert(prev > 1);
}
static inline bool refcount_dec_and_test(refcount_t *r) {
    int prev = atomic_fetch_sub(&r->refs, 1);
    assert(prev > 0);
    return prev == 1;
}

static inline void init_completion(struct completion *c) {
    pthread_mutex_init(&c->m, NULL);
    pthread_cond_init(&c->cv, NULL);
    c->done = false;
}
static inline void complete_all(struct completion *c) {
    pthread_mutex_lock(&c->m);
    c->done = true;
    pthread_cond_broadcast(&c->cv);
    pthread_mutex_unlock(&c->m);
}
static inline void wait_for_completion(struct completion *c) {
    pthread_mutex_lock(&c->m);
    while (!c->done)
        pthread_cond_wait(&c->cv, &c->m);
    pthread_mutex_unlock(&c->m);
}

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}
static inline void list_splice_init(struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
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
#define list_first_entry(h, type, member) container_of((h)->next, type, member)
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = list_entry((head)->next, typeof(*pos), member), \
         n = list_entry(pos->member.next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = n, n = list_entry(n->member.next, typeof(*n), member))

enum nv_rs_gem_kind {
    NV_RS_GEM_NVKMS = 0,
    NV_RS_GEM_DMABUF = 1,
    NV_RS_GEM_USERMEMORY = 2,
    NV_RS_GEM_FENCE_CTX = 3,
    NV_RS_GEM_PRIME_FENCE_CTX = 4,
};

struct dma_fence;
struct dma_fence_cb;
typedef void (*dma_fence_func_t)(struct dma_fence *fence, struct dma_fence_cb *cb);
struct dma_fence_ops { void (*release)(struct dma_fence *fence); };
struct dma_fence_cb {
    struct list_head node;
    dma_fence_func_t func;
};
struct dma_fence {
    const struct dma_fence_ops *ops;
    spinlock_t *lock;
    struct list_head cb_list;
    _Atomic int refs;
    int error;
    _Atomic bool signaled;
};

struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct {
    work_func_t func;
    bool queued;
};
struct delayed_work {
    struct work_struct work;
    bool pending;
};
struct workqueue_struct { int dummy; };
struct drm_device { void *dev_private; };
struct drm_file { int unused; };
struct nv_rs_kms_semsurf { int id; };
struct nv_rs_kms_semsurf_waiter { int id; };
struct drm_gem_object {
    _Atomic int refs;
    u32 handle_count;
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    enum nv_rs_gem_kind kind;
    struct nv_rs_kms_semsurf *semsurf;
    u64 fence_ctx_id;
    u64 fence_sem_index;
    atomic64_t fence_seqno;
    spinlock_t fence_signal_lock;
    struct list_head fence_signal_list;
    struct mutex fence_signal_mutex;
    struct mutex fence_ctx_lifecycle_lock;
    atomic_t fence_signal_err;
    unsigned int fence_ctx_open_handles;
    u64 fence_ctx_gen;
    bool fence_ctx_closing;
};
struct nv_rs_semsurf_fence {
    struct dma_fence base;
    spinlock_t lock;
    struct list_head active_link;
    struct nv_rs_gem_object *ctx_gem;
    struct nv_rs_kms_semsurf *semsurf;
    struct nv_rs_kms_semsurf_waiter *waiter;
    struct delayed_work timeout_work;
    struct work_struct release_work;
    u64 ctx_gen;
    u32 prime_thresh;
    unsigned long prime_deadline;
    bool done;
    bool timeout_armed;
};
struct nv_rs_semsurf_wait_cb {
    struct dma_fence_cb cb;
    struct list_head node;
    struct list_head pending_link;
    struct work_struct signal_work;
    struct completion handoff_done;
    struct dma_fence *in_fence;
    refcount_t refs;
    struct nv_rs_kms_semsurf *semsurf;
    struct nv_rs_gem_object *ctx_gem;
    u64 ctx_gen;
    u64 index;
    u64 pre_wait_value;
    u64 post_wait_value;
    bool fired;
    bool drop_only;
    unsigned int retry_us;
};
struct drm_nvidia_semsurf_fence_wait_params {
    u32 fence_context_handle;
    s32 fd;
    u64 pre_wait_value;
    u64 post_wait_value;
};

static bool nv_rs_drm_exiting = false;
static struct workqueue_struct dummy_wq;
static struct workqueue_struct *nv_rs_fence_wq = &dummy_wq;
static spinlock_t nv_rs_active_fences_lock = PTHREAD_MUTEX_INITIALIZER;
static struct list_head nv_rs_active_fences = { &nv_rs_active_fences, &nv_rs_active_fences };
static spinlock_t nv_rs_pending_waits_lock = PTHREAD_MUTEX_INITIALIZER;
static struct list_head nv_rs_pending_waits = { &nv_rs_pending_waits, &nv_rs_pending_waits };
static pthread_mutex_t g_wq_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t g_fence_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t g_waiter_lock = PTHREAD_MUTEX_INITIALIZER;

static _Atomic int g_mod_refs = 0;
static _Atomic int g_live_allocs = 0;
static _Atomic int g_signal_calls = 0;
static _Atomic int g_flush_wq_calls = 0;
static _Atomic bool g_waiter_live = false;
static struct nv_rs_kms_semsurf_waiter g_fake_waiter = { .id = 1 };
static struct nv_rs_gem_object *g_lookup_gem = NULL;
static struct dma_fence *g_sync_fd_fence = NULL;
static struct work_struct *g_wq_items[64];
static int g_wq_count = 0;
static __thread bool tls_in_callback = false;

/* Hooks to deterministically force cross-thread interleavings. */
static void (*g_on_flush_wq)(void) = NULL;
static void (*g_on_remove_cb_miss)(struct dma_fence *f, struct dma_fence_cb *cb) = NULL;
static _Atomic bool g_force_remove_cb_miss = false;

static void nv_rs_fence_release(struct dma_fence *fence);
static const struct dma_fence_ops nv_rs_semsurf_fence_ops = {
    .release = nv_rs_fence_release,
};

static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *o) {
    return (struct nv_rs_gem_object *)o;
}
static bool drm_dev_enter(struct drm_device *d, int *idx) { (void)d; *idx = 0; return true; }
static void drm_dev_exit(int idx) { (void)idx; }
static bool try_module_get(void *m) { (void)m; atomic_fetch_add(&g_mod_refs, 1); return true; }
static void module_put(void *m) {
    (void)m;
    assert(!tls_in_callback);
    int prev = atomic_fetch_sub(&g_mod_refs, 1);
    assert(prev > 0);
}
static void *kzalloc(size_t sz, int fl) {
    (void)fl;
    void *p = calloc(1, sz);
    assert(p);
    atomic_fetch_add(&g_live_allocs, 1);
    return p;
}
static void kfree(void *p) {
    if (!p) return;
    assert(!tls_in_callback);
    int prev = atomic_fetch_sub(&g_live_allocs, 1);
    assert(prev > 0);
    free(p);
}
static void drm_gem_object_get(struct drm_gem_object *o) { atomic_fetch_add(&o->refs, 1); }
static void drm_gem_object_put(struct drm_gem_object *o) {
    assert(!tls_in_callback);
    int prev = atomic_fetch_sub(&o->refs, 1);
    assert(prev > 0);
}
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *fp, u32 h) {
    (void)fp; (void)h;
    if (!g_lookup_gem) return NULL;
    drm_gem_object_get(&g_lookup_gem->base);
    return &g_lookup_gem->base;
}
static void INIT_WORK(struct work_struct *w, work_func_t fn) { w->func = fn; w->queued = false; }
static void INIT_DELAYED_WORK(struct delayed_work *dw, work_func_t fn) {
    dw->work.func = fn; dw->work.queued = false; dw->pending = false;
}
static bool queue_work(struct workqueue_struct *wq, struct work_struct *w) {
    (void)wq;
    pthread_mutex_lock(&g_wq_lock);
    if (w->queued) {
        pthread_mutex_unlock(&g_wq_lock);
        return false;
    }
    w->queued = true;
    assert(g_wq_count < 64);
    g_wq_items[g_wq_count++] = w;
    pthread_mutex_unlock(&g_wq_lock);
    return true;
}
static bool schedule_work(struct work_struct *w) { return queue_work(NULL, w); }
static bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long d) {
    (void)wq; (void)d;
    pthread_mutex_lock(&g_wq_lock);
    if (dw->pending) {
        pthread_mutex_unlock(&g_wq_lock);
        return false;
    }
    dw->pending = true;
    pthread_mutex_unlock(&g_wq_lock);
    return true;
}
static bool schedule_delayed_work(struct delayed_work *dw, unsigned long d) {
    return queue_delayed_work(NULL, dw, d);
}
static bool cancel_delayed_work(struct delayed_work *dw) {
    bool ret;
    pthread_mutex_lock(&g_wq_lock);
    ret = dw->pending;
    dw->pending = false;
    pthread_mutex_unlock(&g_wq_lock);
    return ret;
}
static bool cancel_delayed_work_sync(struct delayed_work *dw) {
    return cancel_delayed_work(dw);
}
static void flush_workqueue(struct workqueue_struct *wq) {
    (void)wq;
    atomic_fetch_add(&g_flush_wq_calls, 1);
    if (g_on_flush_wq)
        g_on_flush_wq();
    for (;;) {
        struct work_struct *w = NULL;
        pthread_mutex_lock(&g_wq_lock);
        if (g_wq_count > 0) {
            w = g_wq_items[0];
            memmove(&g_wq_items[0], &g_wq_items[1], (size_t)(g_wq_count - 1) * sizeof(w));
            g_wq_count--;
            w->queued = false;
        }
        pthread_mutex_unlock(&g_wq_lock);
        if (!w) break;
        w->func(w);
    }
}
static bool flush_work(struct work_struct *target) {
    struct work_struct *w = NULL;
    pthread_mutex_lock(&g_wq_lock);
    for (int i = 0; i < g_wq_count; i++) {
        if (g_wq_items[i] == target) {
            w = g_wq_items[i];
            memmove(&g_wq_items[i], &g_wq_items[i + 1], (size_t)(g_wq_count - i - 1) * sizeof(w));
            g_wq_count--;
            w->queued = false;
            break;
        }
    }
    pthread_mutex_unlock(&g_wq_lock);
    if (w) {
        w->func(w);
        return true;
    }
    return false;
}

static void dma_fence_init(struct dma_fence *f, const struct dma_fence_ops *ops,
                           spinlock_t *lock, u64 ctx, u64 seqno) {
    (void)ctx; (void)seqno;
    f->ops = ops;
    f->lock = lock;
    INIT_LIST_HEAD(&f->cb_list);
    atomic_store(&f->refs, 1);
    f->error = 0;
    atomic_store(&f->signaled, false);
}
static void dma_fence_get(struct dma_fence *f) {
    int prev = atomic_fetch_add(&f->refs, 1);
    assert(prev > 0);
}
static struct dma_fence *dma_fence_get_rcu(struct dma_fence *f) {
    int cur = atomic_load(&f->refs);
    while (cur > 0) {
        if (atomic_compare_exchange_weak(&f->refs, &cur, cur + 1))
            return f;
    }
    return NULL;
}
static void dma_fence_put(struct dma_fence *f) {
    assert(!tls_in_callback);
    int prev = atomic_fetch_sub(&f->refs, 1);
    assert(prev > 0);
    if (prev == 1 && f->ops && f->ops->release)
        f->ops->release(f);
}
static void dma_fence_free(struct dma_fence *f) { kfree(f); }
static void dma_fence_set_error(struct dma_fence *f, int err) { f->error = err; }
static void dma_fence_signal(struct dma_fence *f) {
    LIST_HEAD(local);
    struct dma_fence_cb *cb, *tmp;
    pthread_mutex_lock(&g_fence_lock);
    if (atomic_load(&f->signaled)) {
        pthread_mutex_unlock(&g_fence_lock);
        return;
    }
    atomic_store(&f->signaled, true);
    list_splice_init(&f->cb_list, &local);
    pthread_mutex_unlock(&g_fence_lock);
    list_for_each_entry_safe(cb, tmp, &local, node) {
        list_del_init(&cb->node);
        tls_in_callback = true;
        cb->func(f, cb);
        tls_in_callback = false;
    }
}
static struct dma_fence *sync_file_get_fence(int fd) {
    (void)fd;
    if (!g_sync_fd_fence) return NULL;
    dma_fence_get(g_sync_fd_fence);
    return g_sync_fd_fence;
}
static int dma_fence_add_callback(struct dma_fence *f, struct dma_fence_cb *cb,
                                  dma_fence_func_t func) {
    pthread_mutex_lock(&g_fence_lock);
    if (atomic_load(&f->signaled)) {
        pthread_mutex_unlock(&g_fence_lock);
        return -ENOENT;
    }
    INIT_LIST_HEAD(&cb->node);
    cb->func = func;
    list_add_tail(&cb->node, &f->cb_list);
    pthread_mutex_unlock(&g_fence_lock);
    return 0;
}
static bool dma_fence_remove_callback(struct dma_fence *f, struct dma_fence_cb *cb) {
    if (atomic_exchange(&g_force_remove_cb_miss, false)) {
        /* Simulate dma_fence_signal on another CPU unlinking cb just before
         * remove_callback, while the callback thread hasn't run wait_cb_fn yet. */
        pthread_mutex_lock(&g_fence_lock);
        if (!list_empty(&cb->node))
            list_del_init(&cb->node);
        atomic_store(&f->signaled, true);
        pthread_mutex_unlock(&g_fence_lock);
        if (g_on_remove_cb_miss)
            g_on_remove_cb_miss(f, cb);
        return false;
    }
    pthread_mutex_lock(&g_fence_lock);
    bool removed = !list_empty(&cb->node);
    if (removed)
        list_del_init(&cb->node);
    pthread_mutex_unlock(&g_fence_lock);
    return removed;
}
static int mock_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss, u64 idx, u64 wv,
                                        void (*cb)(void *), void *ctx,
                                        struct nv_rs_kms_semsurf_waiter **out_w) {
    (void)ss; (void)idx; (void)wv; (void)cb; (void)ctx;
    pthread_mutex_lock(&g_waiter_lock);
    atomic_store(&g_waiter_live, true);
    *out_w = &g_fake_waiter;
    pthread_mutex_unlock(&g_waiter_lock);
    return 0;
}
static bool mock_semsurf_cancel_waiter(struct nv_rs_kms_semsurf *ss,
                                       struct nv_rs_kms_semsurf_waiter *w) {
    bool was_live;
    (void)ss; (void)w;
    pthread_mutex_lock(&g_waiter_lock);
    was_live = atomic_exchange(&g_waiter_live, false);
    pthread_mutex_unlock(&g_waiter_lock);
    return was_live;
}
static int nv_rs_kms_semsurf_advance(struct nv_rs_kms_semsurf *ss, u64 idx, u64 pre, u64 val) {
    assert(pre < val);
    (void)ss; (void)idx; (void)val;
    assert(!tls_in_callback);
    atomic_fetch_add(&g_signal_calls, 1);
    return 0;
}
static struct {
    int (*semsurf_register_waiter)(struct nv_rs_kms_semsurf *, u64, u64,
                                   void (*)(void *), void *,
                                   struct nv_rs_kms_semsurf_waiter **);
    bool (*semsurf_cancel_waiter)(struct nv_rs_kms_semsurf *,
                                  struct nv_rs_kms_semsurf_waiter *);
} nv_kms = {
    .semsurf_register_waiter = mock_semsurf_register_waiter,
    .semsurf_cancel_waiter = mock_semsurf_cancel_waiter,
};
static bool cancel_ok = true;
static bool nv_rs_kms_semsurf_cancel_advances(struct nv_rs_kms_semsurf *ss) {
    (void)ss;
    return cancel_ok;
}
"""
        cases = r"""
static void init_ctx(struct nv_rs_gem_object *gem, struct nv_rs_kms_semsurf *ss) {
    struct drm_file fp = { 0 };
    memset(gem, 0, sizeof(*gem));
    atomic_store(&gem->base.refs, 1);
    gem->base.handle_count = 1;
    gem->kind = NV_RS_GEM_FENCE_CTX;
    gem->semsurf = ss;
    gem->fence_ctx_id = 1;
    spin_lock_init(&gem->fence_signal_lock);
    INIT_LIST_HEAD(&gem->fence_signal_list);
    mutex_init(&gem->fence_signal_mutex);
    mutex_init(&gem->fence_ctx_lifecycle_lock);
    assert(nv_rs_gem_open_object(&gem->base, &fp) == 0);
}

static void init_fence(struct dma_fence *f) {
    memset(f, 0, sizeof(*f));
    INIT_LIST_HEAD(&f->cb_list);
    atomic_store(&f->refs, 1);
    atomic_store(&f->signaled, false);
}

/* Scenario A: true concurrent 2-thread close with obj->handle_count == 2. */
struct close_race_arg {
    struct nv_rs_gem_object *gem;
    pthread_barrier_t *bar;
};
static void *close_worker(void *arg) {
    struct close_race_arg *a = arg;
    struct drm_file fp = { 0 };
    pthread_barrier_wait(a->bar);
    nv_rs_gem_close_object(&a->gem->base, &fp);
    return NULL;
}

/* Scenario B: PRIME reimport (.open) racing while last .close is mid-drain. */
static struct nv_rs_gem_object *g_reopen_gem = NULL;
static pthread_mutex_t g_reopen_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_reopen_cv = PTHREAD_COND_INITIALIZER;
static bool g_close_in_drain = false;
static bool g_open_hit_lifecycle_lock = false;
static bool g_open_finished = false;
static __thread bool tls_in_reopen_worker = false;
static void on_mutex_lock_for_reopen_race(struct mutex *mx) {
    if (tls_in_reopen_worker && g_reopen_gem &&
        mx == &g_reopen_gem->fence_ctx_lifecycle_lock) {
        pthread_mutex_lock(&g_reopen_mu);
        g_open_hit_lifecycle_lock = true;
        pthread_cond_broadcast(&g_reopen_cv);
        pthread_mutex_unlock(&g_reopen_mu);
    }
}
static void on_flush_wq_for_reopen_race(void) {
    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += 5;

    pthread_mutex_lock(&g_reopen_mu);
    g_close_in_drain = true;
    pthread_cond_broadcast(&g_reopen_cv);
    /* Wait deterministically until .open attempts fence_ctx_lifecycle_lock. */
    while (!g_open_hit_lifecycle_lock && !g_open_finished) {
        if (pthread_cond_timedwait(&g_reopen_cv, &g_reopen_mu, &deadline) == ETIMEDOUT)
            break;
    }
    /* .open MUST have hit the lock, still be blocked, and fence_ctx_closing MUST remain true! */
    assert(g_open_hit_lifecycle_lock);
    assert(!g_open_finished);
    assert(READ_ONCE(g_reopen_gem->fence_ctx_closing) == true);
    pthread_mutex_unlock(&g_reopen_mu);
}
static void *reopen_worker(void *arg) {
    struct nv_rs_gem_object *gem = arg;
    struct drm_file fp = { 0 };
    pthread_mutex_lock(&g_reopen_mu);
    while (!g_close_in_drain)
        pthread_cond_wait(&g_reopen_cv, &g_reopen_mu);
    pthread_mutex_unlock(&g_reopen_mu);
    tls_in_reopen_worker = true;
    assert(nv_rs_gem_open_object(&gem->base, &fp) == 0);
    tls_in_reopen_worker = false;
    pthread_mutex_lock(&g_reopen_mu);
    g_open_finished = true;
    pthread_cond_broadcast(&g_reopen_cv);
    pthread_mutex_unlock(&g_reopen_mu);
    return NULL;
}

/* Scenario C: fired callback racing with close handoff across two threads. */
struct delayed_cb_arg {
    struct dma_fence *f;
    struct dma_fence_cb *cb;
};
static pthread_t g_cb_thread;
static void *delayed_cb_worker(void *arg) {
    struct delayed_cb_arg *a = arg;
    /* Delay slightly so close definitely hits wait_for_completion(&wcb->handoff_done)! */
    usleep(15000);
    tls_in_callback = true;
    a->cb->func(a->f, a->cb);
    tls_in_callback = false;
    free(a);
    return NULL;
}
static void spawn_delayed_cb(struct dma_fence *f, struct dma_fence_cb *cb) {
    struct delayed_cb_arg *a = malloc(sizeof(*a));
    assert(a);
    a->f = f;
    a->cb = cb;
    assert(pthread_create(&g_cb_thread, NULL, delayed_cb_worker, a) == 0);
}

int main(void) {
    struct drm_device dev = { .dev_private = (void *)1 };
    struct drm_file fp = { 0 };
    struct nv_rs_kms_semsurf ss = { .id = 9 };
    struct nv_rs_gem_object gem;
    struct dma_fence foreign;
    struct drm_nvidia_semsurf_fence_wait_params wp = {
        .fence_context_handle = 1, .fd = 7, .pre_wait_value = 1, .post_wait_value = 2,
    };

    /* A. Concurrent 2-handle close (repeated to catch any scheduling race):
     *    obj->handle_count stays 2 for BOTH closes, yet exactly ONE close tears down. */
    for (int iter = 0; iter < 8; iter++) {
        init_ctx(&gem, &ss);
        assert(nv_rs_gem_open_object(&gem.base, &fp) == 0);
        gem.base.handle_count = 2; /* Both closes read handle_count == 2! */
        init_fence(&foreign);
        g_lookup_gem = &gem;
        g_sync_fd_fence = &foreign;
        assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
        dma_fence_put(&foreign);
        struct dma_fence *sf = nv_rs_create_semsurf_fence(&gem, 10ULL, 5000U);
        assert(!IS_ERR(sf));
        dma_fence_put(sf);
        assert(atomic_load(&g_mod_refs) == 2);

        atomic_store(&g_flush_wq_calls, 0);
        pthread_barrier_t bar;
        pthread_barrier_init(&bar, NULL, 2);
        struct close_race_arg arg = { .gem = &gem, .bar = &bar };
        pthread_t t1, t2;
        assert(pthread_create(&t1, NULL, close_worker, &arg) == 0);
        assert(pthread_create(&t2, NULL, close_worker, &arg) == 0);
        pthread_join(t1, NULL);
        pthread_join(t2, NULL);
        pthread_barrier_destroy(&bar);

        /* Exactly ONE close ran teardown! */
        assert(atomic_load(&g_flush_wq_calls) == 1);
        assert(gem.fence_ctx_closing && gem.fence_ctx_open_handles == 0);
        assert(atomic_load(&foreign.refs) == 0 && !atomic_load(&g_waiter_live));
        assert(atomic_load(&gem.base.refs) == 1 && atomic_load(&g_mod_refs) == 0);
        assert(atomic_load(&g_live_allocs) == 0);
    }

    /* B. Concurrent PRIME reimport (.open) while last .close is mid-drain:
     *    .open MUST wait until close finishes draining before clearing fence_ctx_closing. */
    init_ctx(&gem, &ss);
    init_fence(&foreign);
    g_lookup_gem = &gem;
    g_sync_fd_fence = &foreign;
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    g_reopen_gem = &gem;
    g_close_in_drain = false;
    g_open_hit_lifecycle_lock = false;
    g_open_finished = false;
    g_on_mutex_lock = on_mutex_lock_for_reopen_race;
    g_on_flush_wq = on_flush_wq_for_reopen_race;
    pthread_t topen;
    assert(pthread_create(&topen, NULL, reopen_worker, &gem) == 0);
    nv_rs_gem_close_object(&gem.base, &fp);
    pthread_join(topen, NULL);
    g_on_flush_wq = NULL;
    g_on_mutex_lock = NULL;

    /* Reopened cleanly in Generation 2 after Generation 1 completely drained! */
    assert(g_open_finished && !gem.fence_ctx_closing);
    assert(gem.fence_ctx_open_handles == 1 && gem.fence_ctx_gen == 2);
    assert(atomic_load(&foreign.refs) == 0 && atomic_load(&g_mod_refs) == 0);
    /* Verify reopened context accepts & signals a new wait cleanly. */
    init_fence(&foreign);
    g_sync_fd_fence = &foreign;
    atomic_store(&g_signal_calls, 0);
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    dma_fence_signal(&foreign);
    flush_workqueue(nv_rs_fence_wq);
    assert(atomic_load(&g_signal_calls) == 1 && atomic_load(&g_mod_refs) == 0);
    nv_rs_gem_close_object(&gem.base, &fp);

    /* C. Fired callback racing with close handoff across two threads:
     *    dma_fence_remove_callback loses to dma_fence_signal BEFORE wait_cb_fn runs.
     *    Close MUST wait on handoff_done, drain signal_work, NOT signal semaphore,
     *    NOT drop GEM ref in callback context, and leave mod_refs == 0 upon return! */
    init_ctx(&gem, &ss);
    init_fence(&foreign);
    g_lookup_gem = &gem;
    g_sync_fd_fence = &foreign;
    atomic_store(&g_signal_calls, 0);
    assert(nv_rs_ioctl_semsurf_fence_wait(&dev, &wp, &fp) == 0);
    dma_fence_put(&foreign);
    assert(atomic_load(&g_mod_refs) == 1 && atomic_load(&gem.base.refs) == 2);

    g_on_remove_cb_miss = spawn_delayed_cb;
    atomic_store(&g_force_remove_cb_miss, true);
    nv_rs_gem_close_object(&gem.base, &fp);
    pthread_join(g_cb_thread, NULL);
    g_on_remove_cb_miss = NULL;

    assert(atomic_load(&g_signal_calls) == 0);
    assert(atomic_load(&foreign.refs) == 0 && atomic_load(&gem.base.refs) == 1);
    assert(atomic_load(&g_mod_refs) == 0 && atomic_load(&g_live_allocs) == 0);
    assert(list_empty(&nv_rs_pending_waits) && list_empty(&gem.fence_signal_list));
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "drm_concurrent_races_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-pthread", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_semsurf_lock_decoupled_fast_path_invariants(self) -> None:
        """Verify 0x00da hot paths bypass global RM locks (NO_API_LOCK|NO_GPUS_LOCK) and drain safely on teardown."""
        root = DRM_SOURCE.parents[2]
        ffi_src = (root / "src/nvidia/kernel/modeset_ffi.rs").read_text(encoding="utf-8")
        route_src = (root / "src/nvidia/kernel/gsp_route.rs").read_text(encoding="utf-8")
        events_src = (root / "src/nvidia/kernel/ga10x_events.rs").read_text(encoding="utf-8")
        node_rs_src = (root / "src/nvidia/kernel/rmapi_node.rs").read_text(encoding="utf-8")
        node_c_src = (root / "kernel-open/nvidia/rmapi_node.c").read_text(encoding="utf-8")

        op_body = ffi_src[ffi_src.index('pub unsafe extern "C" fn nv_rs_modeset_op(') :]
        op_body = op_body[: op_body.index("\n/// Contiguous VRAM scanout")]
        self.assertLess(
            op_body.index("crate::gsp_route::fast_semsurf_control("),
            op_body.index("LockGuard::acquire()"),
            "0x00da fast_semsurf_control must execute BEFORE nv_rs_rm_api_lock",
        )
        self.assertLess(
            op_body.index("unpublish_fast_semsurf("),
            op_body.index("execute_kernel_rmapi_op("),
            "unpublish_fast_semsurf must drain in-flight pins BEFORE RM free",
        )

        post_body = events_src[events_src.index("fn post(") :]
        post_body = post_body[: post_body.index("\n// ---- GA10x ----")]
        self.assertLess(
            post_body.index("crate::gsp_route::pump_fast_semsurf_waiters(gpu);"),
            post_body.index("nv_rs_rmapi_engine_events(gpu, p)"),
            "pump_fast_semsurf_waiters must execute BEFORE nv_rs_rmapi_engine_events",
        )

        rel_body = node_rs_src[node_rs_src.index('pub unsafe extern "C" fn nv_rs_rmapi_gpu_release(') :]
        rel_body = rel_body[: rel_body.index("gpu_release_full(")]
        self.assertIn("crate::gsp_route::unpublish_fast_semsurf_gpu(gpu_id);", rel_body)

        close_body = node_rs_src[node_rs_src.index('pub unsafe extern "C" fn nv_rs_rmapi_close(') :]
        close_body = close_body[: close_body.index("crate::gsp_route::close(")]
        self.assertIn("crate::gsp_route::unpublish_fast_semsurf_client(client);", close_body)

        self.assertIn("pub(crate) fn pump_fast_semsurf_waiters(gpu: u32)", route_src)
        self.assertIn("FAST_SEMSURF_INFLIGHT", route_src)

        kcb_guard_src = events_src[events_src.index("struct KcbLockGuard<") :]
        kcb_guard_src = kcb_guard_src[: kcb_guard_src.index("impl Events {")]
        self.assertIn("nv_rs_kcb_lock_acquire()", kcb_guard_src)
        self.assertIn("nv_rs_kcb_lock_release(", kcb_guard_src)
        cancel_src = events_src[events_src.index("pub(crate) fn cancel_scoped(") :]
        cancel_src = cancel_src[: cancel_src.index("pub(crate) fn has_pending(")]
        self.assertIn("spin_then_sleep_pause(", cancel_src)
        stop_drain_src = events_src[events_src.index("pub(crate) fn stop_drain(") :]
        stop_drain_src = stop_drain_src[: stop_drain_src.index("impl Events {")]
        self.assertIn("spin_then_sleep_pause(", stop_drain_src)
        inval_src = route_src[route_src.index("pub(crate) fn invalidate_fast_nonstall_table(") :]
        inval_src = inval_src[: inval_src.index("fn active_nonstall_slot_mask(")]
        self.assertIn("spin_then_sleep_pause(", inval_src)
        unpub_src = route_src[route_src.index("fn unpublish_fast_semsurf_matching<") :]
        unpub_src = unpub_src[: unpub_src.index("pub(crate) fn unpublish_fast_semsurf(")]
        self.assertEqual(unpub_src.count("spin_then_sleep_pause("), 2)

        funcs = "\n".join(
            [
                extract_function(node_c_src, "void nv_rs_fast_semsurf_lock_acquire("),
                extract_function(node_c_src, "void nv_rs_fast_semsurf_lock_release("),
                extract_function(node_c_src, "unsigned long nv_rs_kcb_lock_acquire("),
                extract_function(node_c_src, "void nv_rs_kcb_lock_release("),
            ]
        )
        harness = r"""
#include <assert.h>
typedef struct { int depth; int acquires; int releases; unsigned long saved_flags; } spinlock_t;
#define DEFINE_SPINLOCK(name) static spinlock_t name = { 0, 0, 0, 0 }
static spinlock_t nv_rs_fast_semsurf_lock = { 0, 0, 0, 0 };
static spinlock_t nv_rs_kcb_lock = { 0, 0, 0, 0 };
static unsigned long mock_irq_flags = 0xdeadbeefcafe1234UL;
static inline void spin_lock(spinlock_t *l) { assert(l->depth == 0); l->depth = 1; l->acquires++; }
static inline void spin_unlock(spinlock_t *l) { assert(l->depth == 1); l->depth = 0; l->releases++; }
#define spin_lock_irqsave(l, flags) do { \
    assert((l)->depth == 0); \
    (l)->depth = 1; \
    (l)->acquires++; \
    (l)->saved_flags = mock_irq_flags; \
    (flags) = mock_irq_flags; \
} while (0)
#define spin_unlock_irqrestore(l, flags) do { \
    assert((l)->depth == 1); \
    assert((flags) == (l)->saved_flags); \
    (l)->depth = 0; \
    (l)->releases++; \
} while (0)
"""
        cases = r"""
int main(void) {
    nv_rs_fast_semsurf_lock_acquire();
    assert(nv_rs_fast_semsurf_lock.depth == 1 && nv_rs_fast_semsurf_lock.acquires == 1);
    nv_rs_fast_semsurf_lock_release();
    assert(nv_rs_fast_semsurf_lock.depth == 0 && nv_rs_fast_semsurf_lock.releases == 1);

    unsigned long flags = nv_rs_kcb_lock_acquire();
    assert(flags == mock_irq_flags);
    assert(nv_rs_kcb_lock.depth == 1 && nv_rs_kcb_lock.acquires == 1);
    nv_rs_kcb_lock_release(flags);
    assert(nv_rs_kcb_lock.depth == 0 && nv_rs_kcb_lock.releases == 1);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "fast_semsurf_spinlock_test"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)


class TestLazyCtxDmaPrepareScanout(unittest.TestCase):
    def test_lazy_ctxdma_prepare_scanout_and_ida_slots_compiled_c(self) -> None:
        """Verify lazy ContextDma in kms_import_memory_fd + kms_prepare_scanout + IDA slot reuse."""
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static bool kms_rm_free_confirmed("),
                extract_function(source, "static void kms_init_mem_entry_sync("),
                extract_function(source, "static void kms_destroy_mem_entry_sync("),
                extract_function(source, "static void kms_zap_mem_bar1_revokers("),
                extract_function(source, "static bool kms_release_entry_rm_handles("),
                extract_function(source, "static void kms_release_sysmem_pages("),
                extract_function(source, "static void kms_release_sysmem_dma("),
                extract_function(source, "static void kms_free_memory_entry("),
                extract_function(source, "static void kms_free_memory("),
                extract_function(source, "static struct nv_rs_kms_memory *kms_import_memory_fd("),
                extract_function(source, "static int kms_prepare_scanout("),
            ]
        )
        harness = r"""
#include <assert.h>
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
#define PAGE_ALIGN(x) (((x) + PAGE_SIZE - 1ULL) & ~(PAGE_SIZE - 1ULL))
#define GFP_KERNEL 0
#define EINVAL 22
#define ENOMEM 12
#define ENODEV 19
#define EBUSY 16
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
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define smp_load_acquire(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define smp_store_release(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))

struct page { int dummy; };
typedef struct { int64_t v; } atomic64_t;
static atomic64_t nv_rs_kms_handle_gen = { 1 };
static inline int64_t atomic64_inc_return(atomic64_t *a) { return ++a->v; }

struct mutex { int locked; int lock_count; };
static struct mutex nv_rs_kms_lock;
static inline void mutex_init(struct mutex *m) { m->locked = 0; m->lock_count = 0; }
static inline void mutex_destroy(struct mutex *m) { (void)m; }
static inline void mutex_lock(struct mutex *m) { m->locked++; m->lock_count++; }
static inline void mutex_unlock(struct mutex *m) { m->locked--; }

struct ida { uint64_t bits[1024]; };
static int live_ida_slots = 0;
static int fail_ida_alloc = 0;
static inline void ida_init(struct ida *ida) { memset(ida, 0, sizeof(*ida)); }
static inline void ida_destroy(struct ida *ida) { memset(ida, 0, sizeof(*ida)); }
static inline int ida_alloc_range(struct ida *ida, unsigned int min, unsigned int max, int gfp) {
    unsigned int s;
    (void)gfp;
    if (fail_ida_alloc) return -28;
    for (s = min; s <= max && s < 65536U; s++) {
        uint64_t mask = 1ULL << (s & 63U);
        if ((ida->bits[s >> 6] & mask) == 0ULL) {
            ida->bits[s >> 6] |= mask;
            live_ida_slots++;
            return (int)s;
        }
    }
    return -28;
}
static inline void ida_free(struct ida *ida, unsigned int id) {
    if (id < 65536U) {
        uint64_t mask = 1ULL << (id & 63U);
        if (ida->bits[id >> 6] & mask) {
            ida->bits[id >> 6] &= ~mask;
            live_ida_slots--;
        }
    }
}

static struct page mock_sysmem_pages[16];
static struct page **mock_acquired_pages_arr = NULL;
static u32 mock_page_puts = 0U;
static u32 mock_page_put_counts[16];
static u32 mock_page_put_counts_at_pin_release[16];
static u32 mock_arr_freed_count = 0U;
static u32 mock_arr_freed_at_pin_release = 0U;
static u32 mock_pin_release_count = 0U;
static u64 mock_pin_released_token = 0ULL;
static u32 mock_page_puts_at_pin_release = 0U;
static inline void *kzalloc(size_t sz, int g) { (void)g; return calloc(1, sz); }
static inline void kfree(void *p) { free(p); }
static inline void kvfree(void *p) {
    if (p != NULL && p == (void *)mock_acquired_pages_arr) {
        mock_arr_freed_count++;
        mock_acquired_pages_arr = NULL;
    }
    free(p);
}
static inline void iounmap(void *p) { (void)p; }
static inline void vunmap(void *p) { (void)p; }
static inline void put_page(struct page *p) {
    if (p >= &mock_sysmem_pages[0] && p < &mock_sysmem_pages[16]) {
        mock_page_put_counts[p - &mock_sysmem_pages[0]]++;
        mock_page_puts++;
    }
}
#define DMA_TO_DEVICE 1
static inline void dma_unmap_sgtable(void *dev, void *sgt, int dir, unsigned long attrs) {
    (void)dev; (void)sgt; (void)dir; (void)attrs;
}
static inline void sg_free_table(void *sgt) { (void)sgt; }
static inline void put_device(void *dev) { (void)dev; }
#define spin_lock_irqsave(l, f) do { (void)(l); (f) = 0UL; } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(l); (void)(f); } while (0)

struct nv_rs_kms_gpu_caps { u32 window_channel_class; };
struct nv_rs_modeset_vram_alloc {
    u64 vram_offset; u64 bar1_phys; u64 size; u64 token;
    u8 pte_kind; u8 bar1_mappable; u8 pad[6];
};
struct nv_rs_kms_bar1_revoker {
    struct list_head link;
    void (*revoke)(struct nv_rs_kms_bar1_revoker *rev);
};
struct nv_rs_kms_memory {
    u64 handle_id; u64 size; u32 page_count;
    u8 block_linear; u8 compressible; u8 is_vidmem; u8 no_scanout;
    u64 vram_offset; u64 vram_token; u64 bar1_phys; u64 bar1_cookie;
    bool bar1_revoked; bool bar1_zap_done;
    struct mutex bar1_lock; struct mutex bar1_revoke_lock;
    struct list_head bar1_revokers;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
    struct page **pages; void *kmap_addr; u64 sysmem_pin_token; u32 refcount;
};
struct nv_rs_kms_mem_entry {
    struct list_head link;
    struct nv_rs_kms_memory mem;
    void *vram_park;
    u64 export_token;
    u32 fb_slot;
    u8 scanout_vram_valid;
    u32 unconfirmed_ctxdma_handle;
    bool exported;
    void *sysmem_dma_sgt;
    void *sysmem_dma_dev;
    void *sysmem_park;
};
struct nv_rs_kms_device {
    u32 gpu_id; u32 h_client;
    bool rm_disp_ready; bool hw_channels_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
    struct list_head mem_list;
    struct list_head retained_mem_list;
    int retained_mem_lock;
    u64 bar1_revoke_epoch;
    struct ida fb_slot_ida;
    struct mutex scanout_bind_lock;
};

static int live_mem_handles = 0;
static int live_ctx_handles = 0;
static int alloc_ctx_calls = 0;
static int bind_calls = 0;
static int fail_import_ctrl = 0;
static int query_rm_mem_rc = 0;
static int fail_sysmem_rc = -EINVAL;
static int fail_alloc_ctx = 0;
static int fail_bind_at = 0;
static u64 query_vram_size = 65536ULL;

static u32 kms_rm_control(u32 h_client, u32 h_object, u32 cmd, void *params, u32 size) {
    (void)h_client; (void)h_object; (void)params; (void)size;
    if (cmd == 0x00003d06U) {
        if (fail_import_ctrl) return 1;
        live_mem_handles++;
        return 0;
    }
    return 1;
}
static int nv_rs_modeset_query_rm_mem(u32 h_client, u32 h_memory,
                                      struct nv_rs_modeset_vram_alloc *out) {
    (void)h_client; (void)h_memory;
    if (query_rm_mem_rc != 0) return query_rm_mem_rc;
    out->vram_offset = 0x100000ULL;
    out->bar1_phys = 0xf0000000ULL;
    out->size = query_vram_size;
    out->pte_kind = 6;
    return 0;
}
static int nv_rs_modeset_bar1_map(u32 gpu_id, u64 off, u64 size, u64 *out_phys, u64 *out_cookie) {
    (void)gpu_id; (void)off; (void)size; (void)out_phys; (void)out_cookie;
    return -1;
}
static void nv_rs_modeset_bar1_unmap(u32 gpu_id, u64 cookie) { (void)gpu_id; (void)cookie; }
static int nv_rs_modeset_acquire_rm_sysmem_pages(u32 h_client, u32 h_mem,
                                                 struct page ***out_pages, u32 *out_cnt,
                                                 u64 *out_size, u64 *out_token) {
    (void)h_client; (void)h_mem;
    if (fail_sysmem_rc != 0)
        return fail_sysmem_rc;
    u32 cnt = 16U;
    struct page **arr = calloc(cnt, sizeof(*arr));
    if (!arr)
        return -ENOMEM;
    for (u32 i = 0; i < cnt; i++) {
        mock_sysmem_pages[i].dummy = (int)(i + 1U);
        arr[i] = &mock_sysmem_pages[i];
        mock_page_put_counts[i] = 0U;
        mock_page_put_counts_at_pin_release[i] = 0U;
    }
    mock_acquired_pages_arr = arr;
    mock_page_puts = 0U;
    mock_arr_freed_count = 0U;
    mock_arr_freed_at_pin_release = 0U;
    mock_pin_release_count = 0U;
    mock_pin_released_token = 0ULL;
    mock_page_puts_at_pin_release = 0U;
    *out_pages = arr;
    *out_cnt = cnt;
    *out_size = (u64)cnt * PAGE_SIZE;
    *out_token = 0x5150ULL;
    return 0;
}
static void nv_rs_rmapi_os_release_kms_pages(u64 token) {
    mock_pin_release_count++;
    mock_pin_released_token = token;
    mock_page_puts_at_pin_release = mock_page_puts;
    mock_arr_freed_at_pin_release = mock_arr_freed_count;
    for (u32 i = 0; i < 16U; i++)
        mock_page_put_counts_at_pin_release[i] = mock_page_put_counts[i];
}
static u32 nv_rs_modeset_gsp_alloc_ctxdma(u32 gpu_id, u32 h_client, u32 h_device,
                                          u32 h_subdevice, u32 h_ctxdma, u32 h_memory,
                                          u32 flags, u64 offset, u64 limit) {
    (void)gpu_id; (void)h_client; (void)h_device; (void)h_subdevice;
    (void)h_ctxdma; (void)h_memory; (void)flags; (void)offset; (void)limit;
    alloc_ctx_calls++;
    if (fail_alloc_ctx) return 1;
    live_ctx_handles++;
    return 0;
}
static u32 nv_rs_modeset_gsp_bind_ctxdma(u32 gpu_id, u32 h_client, u32 h_channel, u32 h_ctxdma) {
    (void)gpu_id; (void)h_client; (void)h_channel; (void)h_ctxdma;
    bind_calls++;
    if (fail_bind_at > 0 && bind_calls == fail_bind_at) return 1;
    return 0;
}
static u32 rm_free_status_rc = 0U;
static u32 kms_rm_free_status(u32 h_root, u32 h_parent, u32 h_old) {
    (void)h_root; (void)h_parent;
    if (rm_free_status_rc == 0U || rm_free_status_rc == 0x57U) {
        if ((h_old & 0xffff0000U) == NV_KMS_H_FB_CTX_BASE) live_ctx_handles--;
        else if ((h_old & 0xffff0000U) == NV_KMS_H_FB_MEM_BASE) live_mem_handles--;
    }
    return rm_free_status_rc;
}
static void nv_rs_modeset_vram_free(u32 gpu_id, u64 token) { (void)gpu_id; (void)token; }
""" + "\n" + funcs + r"""
int run_tests(void) {
    struct nv_rs_kms_device dev;
    struct nv_rs_kms_memory *mems[320];
    struct nv_rs_kms_mem_entry *e;
    u32 first_slots[320];
    int i, rc;

    memset(&dev, 0, sizeof(dev));
    live_ida_slots = 0;
    ida_init(&dev.fb_slot_ida);
    mutex_init(&dev.scanout_bind_lock);
    dev.gpu_id = 0xb00;
    dev.h_client = 0xc1d00001U;
    dev.rm_disp_ready = true;
    dev.hw_channels_ready = true;
    dev.win_ready[0] = true;
    dev.win_ready[1] = true;
    dev.caps.window_channel_class = 0xc67eU;
    INIT_LIST_HEAD(&dev.mem_list);
    INIT_LIST_HEAD(&dev.retained_mem_list);

    /* (a) Import 320 VRAM buffers -> 0 ContextDMA allocations, 0 channel binds */
    for (i = 0; i < 320; i++) {
        mems[i] = kms_import_memory_fd(&dev, (u32)(100 + i), 65536ULL, 1);
        if (!mems[i]) return 1;
        e = container_of(mems[i], struct nv_rs_kms_mem_entry, mem);
        if (mems[i]->rm_ctxdma_handle != 0U || mems[i]->is_vidmem != 1 ||
            e->scanout_vram_valid != 1 || e->fb_slot == 0 || e->fb_slot > 0xffffU)
            return 2;
        first_slots[i] = e->fb_slot;
    }
    if (alloc_ctx_calls != 0 || bind_calls != 0 ||
        live_ctx_handles != 0 || live_mem_handles != 320 || live_ida_slots != 320)
        return 3;

    /* (b) kms_prepare_scanout: lazy bind on 1st call, idempotent on 2nd */
    dev.scanout_bind_lock.lock_count = 0;
    rc = kms_prepare_scanout(&dev, mems[0]);
    if (rc != 0 || alloc_ctx_calls != 1 || bind_calls != 3 ||
        live_ctx_handles != 1 || mems[0]->rm_ctxdma_handle != (NV_KMS_H_FB_CTX_BASE + first_slots[0]) ||
        dev.scanout_bind_lock.lock_count != 1)
        return 4;
    rc = kms_prepare_scanout(&dev, mems[0]);
    if (rc != 0 || alloc_ctx_calls != 1 || bind_calls != 3 ||
        live_ctx_handles != 1 || dev.scanout_bind_lock.lock_count != 1)
        return 5;

    /* NULL dev/mem -> -EINVAL */
    if (kms_prepare_scanout(NULL, mems[1]) != -EINVAL) return 6;
    if (kms_prepare_scanout(&dev, NULL) != -EINVAL) return 7;

    /* alloc_ctxdma failure -> -ENOMEM, zero leaked ctx handles */
    fail_alloc_ctx = 1;
    rc = kms_prepare_scanout(&dev, mems[1]);
    fail_alloc_ctx = 0;
    if (rc != -ENOMEM || mems[1]->rm_ctxdma_handle != 0U || live_ctx_handles != 1)
        return 8;

    /* bind failure -> cleans up h_ctx and returns -ENOMEM */
    bind_calls = 0;
    fail_bind_at = 2;
    rc = kms_prepare_scanout(&dev, mems[1]);
    fail_bind_at = 0;
    if (rc != -ENOMEM || mems[1]->rm_ctxdma_handle != 0U || live_ctx_handles != 1)
        return 9;

    /* >= 0xc97e no-ops with 0 */
    dev.caps.window_channel_class = 0xc97eU;
    rc = kms_prepare_scanout(&dev, mems[2]);
    if (rc != 0 || mems[2]->rm_ctxdma_handle != 0U || live_ctx_handles != 1)
        return 10;
    dev.caps.window_channel_class = 0xc67eU;

    /* !scanout_vram_valid VRAM rejected with -EINVAL */
    query_rm_mem_rc = -1;
    {
        struct nv_rs_kms_memory *bad_vram = kms_import_memory_fd(&dev, 999, 65536ULL, 1);
        query_rm_mem_rc = 0;
        if (!bad_vram) return 11;
        e = container_of(bad_vram, struct nv_rs_kms_mem_entry, mem);
        if (e->scanout_vram_valid != 0 || bad_vram->is_vidmem != 1) return 12;
        if (kms_prepare_scanout(&dev, bad_vram) != -EINVAL) return 13;
        kms_free_memory(&dev, bad_vram);
    }

    /* PRRT_kwDOV-kH5s7E0bts + PRRT_kwDOV-kH5s7FAtmp: page-backed !is_vidmem sysmem imported via
     * -ENODEV fallback is rejected on pre-C97E without bound ContextDMA (-EINVAL), succeeds when
     * ContextDMA is pre-bound, and succeeds on C97E (direct physical addressing). */
    query_rm_mem_rc = -ENODEV;
    fail_sysmem_rc = 0;
    {
        struct nv_rs_kms_memory *sysm = kms_import_memory_fd(&dev, 998, 65536ULL, 0);
        query_rm_mem_rc = 0;
        fail_sysmem_rc = -EINVAL;
        if (!sysm) return 14;
        if (sysm->is_vidmem != 0 || sysm->pages == NULL || sysm->page_count == 0U) return 31;
        if (kms_prepare_scanout(&dev, sysm) != -EINVAL || sysm->rm_ctxdma_handle != 0U) return 15;
        sysm->rm_ctxdma_handle = 0x77001U;
        if (kms_prepare_scanout(&dev, sysm) != 0) return 29;
        sysm->rm_ctxdma_handle = 0U;
        dev.caps.window_channel_class = 0xc97eU;
        if (kms_prepare_scanout(&dev, sysm) != 0) return 30;
        dev.caps.window_channel_class = 0xc67eU;
        kms_free_memory(&dev, sysm);
        if (mock_page_puts != 16U || mock_arr_freed_count != 1U ||
            mock_pin_release_count != 1U || mock_pin_released_token != 0x5150ULL ||
            mock_page_puts_at_pin_release != 16U || mock_arr_freed_at_pin_release != 1U)
            return 32;
        for (u32 pi = 0; pi < 16U; pi++) {
            if (mock_page_put_counts[pi] != 1U || mock_page_put_counts_at_pin_release[pi] != 1U)
                return 33;
        }
    }

    /* sysmem acquire -ENOMEM leaks zero IDA slots or RM handles */
    query_rm_mem_rc = -ENODEV;
    fail_sysmem_rc = -ENOMEM;
    if (kms_import_memory_fd(&dev, 997, 65536ULL, 0) != NULL) return 27;
    query_rm_mem_rc = 0;
    fail_sysmem_rc = -EINVAL;
    if (live_ida_slots != 320 || live_mem_handles != 320) return 28;

    /* (c) Free all 320 buffers -> IDA slots & RM handles return to 0, then recycle cleanly */
    for (i = 0; i < 320; i++) {
        kms_free_memory(&dev, mems[i]);
    }
    if (live_mem_handles != 0 || live_ctx_handles != 0 || live_ida_slots != 0)
        return 16;

    /* Re-import 320 buffers: slots 1..320 are recycled cleanly */
    for (i = 0; i < 320; i++) {
        mems[i] = kms_import_memory_fd(&dev, (u32)(500 + i), 65536ULL, 1);
        if (!mems[i]) return 17;
        e = container_of(mems[i], struct nv_rs_kms_mem_entry, mem);
        if (e->fb_slot != first_slots[i]) return 18;
    }
    if (live_ida_slots != 320 || live_mem_handles != 320)
        return 19;

    /* Error cleanup on import_ctrl failure / oversized extent / IDA exhaustion leaks zero slots/handles */
    fail_import_ctrl = 1;
    if (kms_import_memory_fd(&dev, 777, 65536ULL, 1) != NULL) return 20;
    fail_import_ctrl = 0;
    if (live_ida_slots != 320 || live_mem_handles != 320) return 21;

    if (kms_import_memory_fd(&dev, 778, query_vram_size + 4096ULL, 1) != NULL) return 22;
    if (live_ida_slots != 320 || live_mem_handles != 320) return 23;

    fail_ida_alloc = 1;
    if (kms_import_memory_fd(&dev, 779, 65536ULL, 1) != NULL) return 24;
    fail_ida_alloc = 0;
    if (live_ida_slots != 320 || live_mem_handles != 320) return 25;

    for (i = 0; i < 320; i++) {
        kms_free_memory(&dev, mems[i]);
    }
    if (live_mem_handles != 0 || live_ctx_handles != 0 || live_ida_slots != 0)
        return 26;

    /* (d) Failed RM free (0xffff) MUST keep the IDA slot reserved so the next import
     * never reuses a potentially live RM handle, while 0x57 (NOT_FOUND) releases it. */
    {
        struct nv_rs_kms_memory *m1 = kms_import_memory_fd(&dev, 801, 65536ULL, 1);
        struct nv_rs_kms_memory *m2, *m3;
        u32 slot1, slot2, slot3;
        if (!m1) return 29;
        slot1 = container_of(m1, struct nv_rs_kms_mem_entry, mem)->fb_slot;
        rm_free_status_rc = 0xffffU;
        kms_free_memory(&dev, m1);
        rm_free_status_rc = 0U;
        if (live_ida_slots != 1) return 30;
        m2 = kms_import_memory_fd(&dev, 802, 65536ULL, 1);
        if (!m2) return 31;
        slot2 = container_of(m2, struct nv_rs_kms_mem_entry, mem)->fb_slot;
        if (slot2 == slot1 || live_ida_slots != 2) return 32;
        rm_free_status_rc = 0x57U;
        kms_free_memory(&dev, m2);
        rm_free_status_rc = 0U;
        if (live_ida_slots != 1) return 33;
        m3 = kms_import_memory_fd(&dev, 803, 65536ULL, 1);
        if (!m3) return 34;
        slot3 = container_of(m3, struct nv_rs_kms_mem_entry, mem)->fb_slot;
        if (slot3 != slot2) return 35;
        kms_free_memory(&dev, m3);
    }

    /* (e) Unconfirmed ctxdma cleanup after bind failure:
     * 1) While ctx cleanup remains unconfirmed, retry fails and teardown keeps slot pinned.
     * 2) Once ctx cleanup is confirmed on retry, retry succeeds and final free releases slot.
     * 3) Without retry, teardown confirms ctx cleanup and releases slot when RM recovers. */
    {
        int baseline_slots = live_ida_slots;
        struct nv_rs_kms_memory *m4 = kms_import_memory_fd(&dev, 804, 65536ULL, 1);
        struct nv_rs_kms_memory *m5 = kms_import_memory_fd(&dev, 805, 65536ULL, 1);
        struct nv_rs_kms_memory *m6 = kms_import_memory_fd(&dev, 806, 65536ULL, 1);
        struct nv_rs_kms_mem_entry *e4, *e5, *e6;
        if (!m4 || !m5 || !m6) return 36;
        e4 = container_of(m4, struct nv_rs_kms_mem_entry, mem);
        e5 = container_of(m5, struct nv_rs_kms_mem_entry, mem);
        e6 = container_of(m6, struct nv_rs_kms_mem_entry, mem);

        /* Sub-case 1: bind fails + free unconfirmed -> teardown still unconfirmed -> slot stays pinned */
        bind_calls = 0; fail_bind_at = 2; rm_free_status_rc = 0xffffU;
        if (kms_prepare_scanout(&dev, m4) != -ENOMEM) return 37;
        fail_bind_at = 0;
        if (e4->unconfirmed_ctxdma_handle != (NV_KMS_H_FB_CTX_BASE + e4->fb_slot)) return 38;
        if (kms_prepare_scanout(&dev, m4) != -ENOMEM) return 39;
        kms_free_memory(&dev, m4);
        rm_free_status_rc = 0U;
        if (live_ida_slots != baseline_slots + 3) return 40; /* m4 pinned + m5 + m6 */

        /* Sub-case 2: bind fails + free unconfirmed -> RM recovers -> retry succeeds -> final free releases slot */
        bind_calls = 0; fail_bind_at = 2; rm_free_status_rc = 0xffffU;
        if (kms_prepare_scanout(&dev, m5) != -ENOMEM) return 41;
        fail_bind_at = 0; rm_free_status_rc = 0x57U;
        if (kms_prepare_scanout(&dev, m5) != 0) return 42;
        if (e5->unconfirmed_ctxdma_handle != 0U ||
            m5->rm_ctxdma_handle != (NV_KMS_H_FB_CTX_BASE + e5->fb_slot))
            return 43;
        rm_free_status_rc = 0U;
        kms_free_memory(&dev, m5);
        if (live_ida_slots != baseline_slots + 2) return 44; /* m4 pinned + m6 only */

        /* Sub-case 3: bind fails + free unconfirmed -> no retry -> RM recovers before teardown -> slot released */
        bind_calls = 0; fail_bind_at = 2; rm_free_status_rc = 0xffffU;
        if (kms_prepare_scanout(&dev, m6) != -ENOMEM) return 45;
        if (e6->unconfirmed_ctxdma_handle != (NV_KMS_H_FB_CTX_BASE + e6->fb_slot)) return 46;
        fail_bind_at = 0; rm_free_status_rc = 0U;
        kms_free_memory(&dev, m6);
        if (live_ida_slots != baseline_slots + 1) return 47; /* only m4 pinned */
    }

    ida_destroy(&dev.fb_slot_ida);
    mutex_destroy(&dev.scanout_bind_lock);
    return 0;
}
"""
        compilers = [c for c in ("gcc", "clang") if shutil.which(c)]
        self.assertTrue(compilers, "expected gcc or clang")
        for idx, compiler in enumerate(compilers):
            with tempfile.TemporaryDirectory() as tmp:
                lib_path = Path(tmp) / f"lazy_ctxdma_{idx}.so"
                subprocess.run(
                    [compiler, "-shared", "-fPIC", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", str(lib_path)],
                    input=harness,
                    text=True,
                    check=True,
                )
                lib = ctypes.CDLL(str(lib_path))
                lib.run_tests.restype = ctypes.c_int
                self.assertEqual(lib.run_tests(), 0, f"failed with {compiler}")


if __name__ == "__main__":
    unittest.main()
