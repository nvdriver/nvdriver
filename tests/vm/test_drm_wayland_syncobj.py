"""Offline C-harness & ABI tests for R620 DRM explicit sync (0x1d/0x1e),
color management (GAMMA_LUT/DEGAMMA_LUT/CTM), and VRR (vrr_capable/VRR_ENABLED).
"""

from __future__ import annotations

from pathlib import Path
import os
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
DRM_SOURCE = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
KMS_ABI_H = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h"
ABI_CHECKER = ROOT / "tools/check_drm_ioctl_abi.py"


def extract_function(source: str, signature_prefix: str) -> str:
    pos = 0
    while True:
        start = source.index(signature_prefix, pos)
        close_paren = source.index(")", start)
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
struct dma_fence { int refs; u64 wait_val; bool signaled; };
struct dma_fence_chain {
    int tag;
    struct dma_fence *fence;
    u64 seqno;
    u64 prev_seqno;
    struct dma_fence_chain *prev;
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
static int installed_fd = -1;
static struct file fake_file = { .tag = 7 };
static struct sync_file fake_sync_file = { .file = &fake_file, .fence = NULL };

static struct nv_rs_gem_object gem_semsurf = { .base.refs = 1, .kind = NV_RS_GEM_FENCE_CTX, .semsurf = (void *)1 };
static struct nv_rs_gem_object gem_semsurf_null = { .base.refs = 1, .kind = NV_RS_GEM_FENCE_CTX, .semsurf = NULL };
static struct nv_rs_gem_object gem_prime = { .base.refs = 1, .kind = NV_RS_GEM_PRIME_FENCE_CTX, .semsurf = NULL };
static struct nv_rs_gem_object gem_nvkms = { .base.refs = 1, .kind = NV_RS_GEM_NVKMS, .semsurf = NULL };
static struct drm_syncobj test_syncobj = { .refs = 1 };
static struct dma_fence test_fences[8];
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
static bool is_valid_test_fence(const struct dma_fence *f) {
    return f == &signaled_stub_fence || (f >= &test_fences[0] && f < &test_fences[8]);
}
static void dma_fence_put(struct dma_fence *f) {
    assert(is_valid_test_fence(f) && !IS_ERR(f) && f->refs > 0);
    f->refs--;
}
static struct dma_fence *nv_rs_create_semsurf_fence(struct nv_rs_gem_object *ctx, u64 wv, u32 to) {
    struct dma_fence *f;
    assert(ctx == &gem_semsurf && to == NV_RS_SEMSURF_FENCE_MAX_TIMEOUT_MS);
    if (fence_create_err) return ERR_PTR(fence_create_err);
    assert(next_fence_idx < 8);
    f = &test_fences[next_fence_idx++];
    memset(f, 0, sizeof(*f));
    f->refs = 1;
    f->wait_val = wv;
    last_created_fence = f;
    return f;
}
static __attribute__((unused)) struct dma_fence_chain *dma_fence_chain_alloc(void) {
    if (chain_alloc_fail) return NULL;
    struct dma_fence_chain *c = calloc(1, sizeof(*c));
    assert(c);
    chain_live++;
    return c;
}
static __attribute__((unused)) void dma_fence_chain_free(struct dma_fence_chain *c) {
    assert(c && chain_live > 0);
    chain_live--;
    free(c);
}
#define kzalloc(sz, fl) (chain_alloc_fail ? NULL : (chain_live++, calloc(1, (sz))))
#define kfree(p) do { assert((p) && chain_live > 0); chain_live--; free(p); } while (0)
/* Mirrors Linux dma_fence_chain_init() sequence/unordered-head rules:
 * - If point > prev->seqno (monotonic): new head has seqno=point, prev_seqno=prev->seqno.
 * - If point <= prev->seqno (unordered, e.g. point 0 after 7): new head inherits
 *   seqno=prev->seqno with prev_seqno=0 so lookup for prev->seqno stops at the new head. */
static void drm_syncobj_add_point(struct drm_syncobj *s, struct dma_fence_chain *c,
                                  struct dma_fence *f, u64 point) {
    assert(s == &test_syncobj && c && is_valid_test_fence(f));
    add_point_calls++;
    f->refs++; /* syncobj/chain takes its own ref */
    c->fence = f;
    c->prev = s->chain;
    if (s->chain) {
        if (point > s->chain->seqno) {
            c->seqno = point;
            c->prev_seqno = s->chain->seqno;
        } else {
            c->seqno = s->chain->seqno;
            c->prev_seqno = 0;
        }
    } else {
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
    for (; c; c = c->prev) {
        if (!c->fence->signaled) return false;
    }
    return true;
}
/* Mirrors Linux drm_syncobj_find_fence() + dma_fence_chain_find_seqno() +
 * dma_fence_chain_walk() (skipping signaled nodes and returning a signaled stub). */
static int drm_syncobj_find_fence(struct drm_file *fp, u32 handle, u64 point,
                                  u64 flags, struct dma_fence **out) {
    struct dma_fence_chain *cur;
    (void)fp;
    assert(handle == 20 && flags == 0);
    if (find_fence_err) return find_fence_err;
    if (find_fence_null) { *out = NULL; return 0; }
    if (test_syncobj.chain) {
        if (point == 0) {
            cur = test_syncobj.chain;
            while (cur && cur->fence->signaled)
                cur = cur->prev;
            last_found_chain = cur;
            if (!cur) {
                signaled_stub_fence.refs++;
                *out = &signaled_stub_fence;
                return 0;
            }
            cur->fence->refs++;
            *out = cur->fence;
            return 0;
        }
        if (test_syncobj.chain->seqno < point)
            return -EINVAL;
        cur = test_syncobj.chain;
        while (cur->prev && cur->prev_seqno >= point)
            cur = cur->prev;
        /* dma_fence_chain_walk(): skip signaled predecessors; if none remain, return signaled stub. */
        while (cur && cur->fence->signaled)
            cur = cur->prev;
        last_found_chain = cur;
        if (!cur) {
            signaled_stub_fence.refs++;
            *out = &signaled_stub_fence;
            return 0;
        }
        cur->fence->refs++;
        *out = cur->fence;
        return 0;
    }
    last_found_chain = NULL;
    test_fences[0].refs++;
    test_fences[0].wait_val = point;
    *out = &test_fences[0];
    return 0;
}
static int get_unused_fd_flags(unsigned flags) {
    assert(flags == O_CLOEXEC);
    if (unused_fd_err) return unused_fd_err;
    return next_fd++;
}
static void put_unused_fd(unsigned fd) {
    (void)fd;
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

    /* Check point 5 identity while still pending, then signal point 5 and verify
     * 0x1e returns a ready sync-file (signaled stub per Linux dma_fence_chain_walk()). */
    memset(&get, 0, sizeof(get));
    get.syncobj_handle = 20;
    get.syncobj_point = 5;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0 && get.fd >= 42);
    assert(fake_sync_file.fence == f5 && !fake_sync_file.fence->signaled);
    dma_fence_put(fake_sync_file.fence);

    f5->signaled = true;
    get.syncobj_point = 5;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0 && get.fd >= 43);
    assert(fake_sync_file.fence->signaled && chain_node_is_signaled(last_found_chain));
    dma_fence_put(fake_sync_file.fence);

    get.syncobj_point = 10;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0 && get.fd >= 44);
    assert(fake_sync_file.fence == f10 && !chain_node_is_signaled(last_found_chain));
    dma_fence_put(fake_sync_file.fence);

    /* Out-of-order point 0 export after point 10 follows stock drm_syncobj_add_point() ->
     * Linux dma_fence_chain_init() creates an unordered head inheriting seqno=10 (never replace_fence). */
    f10->signaled = true;
    exp.syncobj_point = 0;
    exp.wait_value = 200;
    assert(nv_rs_ioctl_semsurf_export_to_syncobj_point(&dev, &exp, &fp) == 0);
    struct dma_fence *f0 = last_created_fence;
    assert(f0 != f10 && add_point_calls == 3 && replace_fence_calls == 0 && chain_live == 3);
    assert(test_syncobj.chain->seqno == 10 && test_syncobj.chain->prev_seqno == 0);
    get.syncobj_point = 10;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
    assert(fake_sync_file.fence == f0 && !chain_node_is_signaled(last_found_chain));
    dma_fence_put(fake_sync_file.fence);
    f0->signaled = true;
    assert(chain_node_is_signaled(last_found_chain));

    /* Cleanup chain ownership */
    while (test_syncobj.chain) {
        struct dma_fence_chain *prev = test_syncobj.chain->prev;
        dma_fence_put(test_syncobj.chain->fence);
        dma_fence_chain_free(test_syncobj.chain);
        test_syncobj.chain = prev;
    }
    assert(chain_live == 0 && f5->refs == 0 && f10->refs == 0 && f0->refs == 0);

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

    /* 0x1e: find_fence failure & NULL fence -> propagates error cleanly */
    get.syncobj_handle = 20;
    get.syncobj_point = 7;
    find_fence_err = -EINVAL;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EINVAL);
    assert(test_syncobj.refs == 1 && test_fences[0].refs == 0);
    find_fence_err = 0;
    find_fence_null = 1;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EINVAL);
    find_fence_null = 0;

    /* 0x1e: get_unused_fd failure & sync_file_create failure */
    unused_fd_err = -EMFILE;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -EMFILE);
    assert(test_fences[0].refs == 0 && test_syncobj.refs == 1);
    unused_fd_err = 0;

    sync_file_fail = 1;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == -ENOMEM);
    assert(put_unused_fd_calls == 1 && test_fences[0].refs == 0 && test_syncobj.refs == 1);
    sync_file_fail = 0;

    /* 0x1e: happy path */
    get.fd = -1;
    assert(nv_rs_ioctl_syncobj_get_syncfd(&dev, &get, &fp) == 0);
    assert(get.fd == installed_fd && get.fd >= 42);
    assert(test_fences[0].refs == 1 && test_syncobj.refs == 1 && enter_balance == 0);
    dma_fence_put(fake_sync_file.fence);
    assert(test_fences[0].refs == 0);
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
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))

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
    u8 enable, tearing, vrr_enabled, out_applied, out_scanout_applied, pad2;
    u16 vrr_min_hz;
    struct nv_rs_kms_mode_timings mode;
    void *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format;
    u64 fb_modifier;
    u32 fb_offset;
    void *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
};
struct nv_rs_kms_connector_info { u32 dpy_id, type, sor_index; };
struct drm_display_mode {
    u32 clock, hdisplay, hsync_start, hsync_end, htotal;
    u32 vdisplay, vsync_start, vsync_end, vtotal, flags;
};
struct drm_format_info { u32 format; };
struct drm_framebuffer {
    u32 width, height;
    u32 pitches[4];
    u32 offsets[4];
    u64 modifier;
    const struct drm_format_info *format;
};
struct sg_table { unsigned int nents; void *sgl; };
struct drm_device { void *dev_private; int event_lock; };
struct drm_plane_state { struct drm_framebuffer *fb; bool visible; s32 crtc_x, crtc_y; u32 crtc_w, crtc_h; };
struct drm_plane { struct drm_plane_state *state; };
struct drm_crtc { struct drm_device *dev; struct drm_plane *primary, *cursor; };
struct drm_connector_state { struct drm_crtc *crtc; };
struct drm_connector { struct drm_connector_state *state; };
struct drm_crtc_state {
    bool enable, active, active_changed, async_flip, vrr_enabled, color_mgmt_changed;
    struct drm_display_mode adjusted_mode;
    struct drm_property_blob *degamma_lut;
    struct drm_property_blob *ctm;
    struct drm_property_blob *gamma_lut;
    void *event;
};
typedef struct { struct drm_crtc_state crtc_state; bool needs_modeset; } nv_rs_drm_atomic_state_t;

struct nv_rs_drm_crtc {
    struct drm_crtc base;
    u32 head;
    bool vrr_enabled;
    bool color_mgmt_supported;
    bool color_dirty;
    bool degamma_lut_enabled;
    bool gamma_lut_enabled;
    bool ctm_enabled;
    u32 degamma_lut_len;
    u32 gamma_lut_len;
    s32 ctm_csc[3][4];
    u64 color_seq;
};
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct nv_rs_kms_connector_info info;
    bool vrr_capable;
    u16 vrr_min_hz, vrr_max_hz;
};
struct nv_rs_drm_device {
    void *kms_dev;
    u32 num_connectors;
    struct nv_rs_drm_connector connectors[NV_RS_KMS_MAX_CONNECTORS];
};
struct nv_rs_gem_object { int kind; void *kms_mem; struct sg_table *import_sgt; };
struct nv_rs_drm_fb { struct drm_framebuffer base; struct nv_rs_gem_object *nv_gem; bool has_modifier; };
#define NV_RS_GEM_DMABUF 1
#define sg_dma_address(x) 0ULL
#define to_nv_drm_dev(d) ((struct nv_rs_drm_device *)(d)->dev_private)
#define to_nv_crtc(c) ((struct nv_rs_drm_crtc *)(c))
#define to_nv_fb(f) ((struct nv_rs_drm_fb *)(f))
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc_state)
#define drm_atomic_get_new_plane_state(s, p) ((void)(s), (p) ? (p)->state : NULL)
#define drm_atomic_get_old_plane_state(s, p) ((void)(s), (p) ? (p)->state : NULL)
#define drm_atomic_get_new_connector_state(s, c) ((void)(s), (c) ? (c)->state : NULL)
#define drm_atomic_crtc_needs_modeset(cs) (g_needs_modeset)
static bool nv_rs_drm_pclk_exceeds_31bit_limit(const struct nv_rs_drm_device *d, int clk) {
    (void)d; (void)clk; return false;
}
static void nv_rs_drm_mode_to_kms_timings(const struct drm_display_mode *m,
                                          struct nv_rs_kms_mode_timings *t) {
    (void)m; memset(t, 0, sizeof(*t));
}
#define drm_crtc_vblank_off(c) (vblank_off_calls++)
#define drm_crtc_vblank_get(c) 1
#define drm_crtc_arm_vblank_event(c, e) ((void)0)
#define drm_crtc_send_vblank_event(c, e) ((void)0)

static bool g_needs_modeset = false;
static int vblank_off_calls = 0;
static struct nv_rs_kms_head_commit last_commit;
static int commit_calls = 0;
static int mock_commit_rc = 0;
static u8 mock_commit_applied = 0;
static u8 mock_commit_scanout_applied = 1;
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
    last_commit = *c;
    commit_calls++;
    return mock_commit_rc;
}
static int mock_set_lut(void *dev, const struct nv_rs_kms_color_state *c) {
    (void)dev;
    last_color = *c;
    set_lut_calls++;
    return mock_set_lut_rc;
}
static struct {
    int (*commit_head)(void *, struct nv_rs_kms_head_commit *);
    int (*validate_mode)(void *, u32, u32, u32, const struct nv_rs_kms_mode_timings *, u32);
    int (*set_lut)(void *, const struct nv_rs_kms_color_state *);
} nv_kms = { mock_commit_head, NULL, mock_set_lut };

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
    struct nv_rs_drm_crtc nv_crtc;
    struct drm_connector_state conn_state = { .crtc = &nv_crtc.base };
    nv_rs_drm_atomic_state_t st;
    struct drm_color_lut lut256[256];
    struct drm_color_ctm ctm;
    struct drm_property_blob gam_blob = { .length = sizeof(lut256), .data = lut256 };
    struct drm_property_blob bad_lut_blob = { .length = 1025 * sizeof(struct drm_color_lut), .data = lut256 };
    struct drm_property_blob ctm_blob = { .length = sizeof(ctm), .data = &ctm };
    struct drm_property_blob bad_ctm_blob = { .length = 64, .data = &ctm };

    memset(&nv_dev, 0, sizeof(nv_dev));
    memset(&nv_crtc, 0, sizeof(nv_crtc));
    memset(&st, 0, sizeof(st));
    memset(lut256, 0, sizeof(lut256));
    memset(&ctm, 0, sizeof(ctm));
    ctm.matrix[0] = 1ULL << 32;            /* R = 1.0 */
    ctm.matrix[4] = 3ULL << 30;            /* G = 0.75 */
    ctm.matrix[8] = 1ULL << 31;            /* B = 0.5 */

    nv_dev.kms_dev = (void *)1;
    nv_dev.num_connectors = 1;
    nv_dev.connectors[0].base.state = &conn_state;
    nv_dev.connectors[0].info.dpy_id = 0x100;
    nv_dev.connectors[0].info.type = 1; /* DP */
    nv_dev.connectors[0].info.sor_index = 2;
    nv_dev.connectors[0].vrr_capable = true;
    nv_dev.connectors[0].vrr_min_hz = 48;
    nv_crtc.base.dev = &dev;
    nv_crtc.head = 1;
    nv_crtc.color_mgmt_supported = true;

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


class DrmWaylandSyncobjTests(unittest.TestCase):
    def test_r620_0x1d_0x1e_uapi_abi_and_registration(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        # Extract the full UAPI block from nvidia_rs_drm.c and compile against <drm/drm.h>.
        lines = source.splitlines()
        start = next(i for i, l in enumerate(lines) if re.match(r"^\s*#\s*define\s+DRM_NVIDIA_", l))
        end = max(i for i, l in enumerate(lines) if re.match(r"^\s*#\s*define\s+DRM_IOCTL_NVIDIA_", l))
        while end < len(lines) and lines[end].rstrip().endswith("\\"):
            end += 1
        uapi_block = "\n".join(lines[start : end + 1])

        probe_c = (
            "#include <assert.h>\n"
            "#include <stddef.h>\n"
            "#include <stdint.h>\n"
            "#include <drm/drm.h>\n"
            "typedef uint8_t u8; typedef uint16_t u16; typedef uint32_t u32;\n"
            "typedef uint64_t u64; typedef int32_t s32;\n"
            + uapi_block
            + """
int main(void) {
    assert(DRM_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT == 0x1d);
    assert(DRM_NVIDIA_SYNCOBJ_GET_SYNCFD == 0x1e);
    assert(sizeof(struct drm_nvidia_semsurf_export_to_syncobj_point_params) == 24);
    assert(_Alignof(struct drm_nvidia_semsurf_export_to_syncobj_point_params) == 8);
    assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, fence_context_handle) == 0);
    assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, syncobj_handle) == 4);
    assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, wait_value) == 8);
    assert(offsetof(struct drm_nvidia_semsurf_export_to_syncobj_point_params, syncobj_point) == 16);
    assert((unsigned long)DRM_IOCTL_NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT == 0x4018645dUL);

    assert(sizeof(struct drm_nvidia_syncobj_get_syncfd_params) == 16);
    assert(_Alignof(struct drm_nvidia_syncobj_get_syncfd_params) == 8);
    assert(offsetof(struct drm_nvidia_syncobj_get_syncfd_params, syncobj_handle) == 0);
    assert(offsetof(struct drm_nvidia_syncobj_get_syncfd_params, fd) == 4);
    assert(offsetof(struct drm_nvidia_syncobj_get_syncfd_params, syncobj_point) == 8);
    assert((unsigned long)DRM_IOCTL_NVIDIA_SYNCOBJ_GET_SYNCFD == 0xc010645eUL);
    return 0;
}
"""
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "abi_probe"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=probe_c,
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

        self.assertRegex(
            source,
            r"DRM_IOCTL_DEF_DRV\(\s*NVIDIA_SEMSURF_EXPORT_TO_SYNCOBJ_POINT\s*,\s*"
            r"nv_rs_ioctl_semsurf_export_to_syncobj_point\s*,\s*DRM_RENDER_ALLOW\s*\)",
        )
        self.assertRegex(
            source,
            r"DRM_IOCTL_DEF_DRV\(\s*NVIDIA_SYNCOBJ_GET_SYNCFD\s*,\s*"
            r"nv_rs_ioctl_syncobj_get_syncfd\s*,\s*DRM_RENDER_ALLOW\s*\)",
        )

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
                        ["cc", "-std=gnu11", "-Wall", "-Werror", *flags, "-x", "c", "-", "-o", str(exe)],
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

        funcs = "\n".join(
            [
                extract_function(source, "static int nv_rs_crtc_atomic_check("),
                extract_function(source, "static noinline int nv_rs_crtc_apply_color_mgmt("),
                extract_function(source, "static void nv_rs_crtc_atomic_disable("),
                extract_function(source, "static void nv_rs_crtc_atomic_flush("),
            ]
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "color_vrr"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([COLOR_VRR_MOCK, funcs, COLOR_VRR_CASES]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_kms_abi_lut_entry_matches_uapi_drm_color_lut(self) -> None:
        abi_text = KMS_ABI_H.read_text(encoding="utf-8")
        lut_struct = extract_struct(abi_text, "struct nv_rs_kms_lut_entry {")
        probe_c = (
            "#include <assert.h>\n"
            "#include <stddef.h>\n"
            "#include <stdint.h>\n"
            "#include <drm/drm_mode.h>\n"
            "typedef uint16_t u16;\n"
            + lut_struct
            + """
int main(void) {
    assert(sizeof(struct nv_rs_kms_lut_entry) == sizeof(struct drm_color_lut));
    assert(offsetof(struct nv_rs_kms_lut_entry, red) == offsetof(struct drm_color_lut, red));
    assert(offsetof(struct nv_rs_kms_lut_entry, green) == offsetof(struct drm_color_lut, green));
    assert(offsetof(struct nv_rs_kms_lut_entry, blue) == offsetof(struct drm_color_lut, blue));
    assert(offsetof(struct nv_rs_kms_lut_entry, reserved) == offsetof(struct drm_color_lut, reserved));
    return 0;
}
"""
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "lut_abi"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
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

    def test_modeset_rm_backed_semsurf_observes_gpu_memory_and_fires_waiters(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static void kms_semsurf_rm_unregister_waiter("),
                extract_function(source, "static void kms_semsurf_rm_waiter_cb("),
                extract_function(source, "static noinline void kms_semsurf_rm_poll_work("),
                extract_function(source, "static struct nv_rs_kms_semsurf *kms_semsurf_create("),
                extract_function(source, "static struct nv_rs_kms_semsurf *kms_semsurf_import("),
                extract_function(source, "static void kms_semsurf_destroy("),
                extract_function(source, "static u64 kms_semsurf_read("),
                extract_function(source, "static int kms_semsurf_signal("),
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
typedef void (*nv_rs_kms_semsurf_cb_t)(void *ctx);

#define noinline
#define GFP_KERNEL 0
#define PAGE_SIZE 4096U
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_SUBDEVICE 0x80002U
#define kzalloc(sz, fl) calloc(1, (sz))
#define kfree free
#define kvcalloc(n, sz, fl) calloc((n), (sz))
#define kvfree free
#define spin_lock_init(l) (*(l) = 0)
#define DEFINE_SPINLOCK(name) spinlock_t name = 0
#define spin_lock_irqsave(l, f) ((void)(l), (f) = 0)
#define spin_unlock_irqrestore(l, f) ((void)(l), (void)(f))
#define ATOMIC_LONG_INIT(v) (v)
#define atomic_long_inc_return(p) (++(*(p)))
#define atomic64_inc_return(p) (++(*(p)))
#define msecs_to_jiffies(ms) (ms)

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
static inline void list_splice_tail(const struct list_head *list, struct list_head *head) {
    if (!list_empty(list)) {
        struct list_head *first = list->next, *last = list->prev;
        struct list_head *at = head->prev;
        first->prev = at; at->next = first;
        last->next = head; head->prev = last;
    }
}
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_first_entry(ptr, type, member) list_entry((ptr)->next, type, member)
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

struct work_struct { void (*fn)(struct work_struct *); };
struct delayed_work { struct work_struct work; bool scheduled; };
#define INIT_DELAYED_WORK(dw, f) do { (dw)->work.fn = (f); (dw)->scheduled = false; } while (0)
static unsigned long poll_last_delay = 999;
static inline bool schedule_delayed_work(struct delayed_work *dw, unsigned long d) {
    dw->scheduled = true;
    poll_last_delay = d;
    return true;
}
static inline bool cancel_delayed_work_sync(struct delayed_work *dw) {
    bool was = dw->scheduled;
    dw->scheduled = false;
    return was;
}

struct nv_rs_kms_device { u32 gpu_id; u32 h_client; };
struct nv_rs_kms_rm_kcb_ex {
    void (*func)(void *arg, void *ev_data, u32 h_event, u32 data, u32 status);
    void *arg;
};
struct nv_rs_kms_semsurf;
struct nv_rs_kms_semsurf_waiter {
    struct list_head link;
    struct list_head rm_link;
    struct nv_rs_kms_semsurf *ss;
    unsigned long id;
    u64 reg_seq;
    u64 index;
    u64 wait_value;
    nv_rs_kms_semsurf_cb_t cb;
    void *ctx;
    struct nv_rs_kms_rm_kcb_ex rm_kcb;
    bool rm_registered;
    bool armed;
};
struct nv_rs_kms_semsurf {
    spinlock_t lock;
    u64 *values;
    u64 count;
    u64 op_seq;
    u32 rm_client;
    u32 rm_semsurf_handle;
    u32 rm_sem_mem_handle;
    u32 rm_max_mem_handle;
    bool rm_backed;
    bool destroying;
    struct delayed_work rm_poll_work;
    struct list_head waiters;
};

static atomic64_t nv_rs_kms_handle_gen = 0;
static atomic_long_t nv_rs_kms_waiter_id_gen = 0;
static DEFINE_SPINLOCK(nv_rs_kms_semsurf_lock);
static LIST_HEAD(nv_rs_kms_rm_waiters);

/* Simulated GPU-shared 0x00da backing memory and RM waiter table. */
static u64 gpu_sem_slots[16];
static int mock_dup_rc = 0;
static u32 mock_dup_last_h = 0;
static u32 mock_free_calls = 0;
static u32 mock_free_last_parent = 0;
static u32 mock_free_last_obj = 0;
static u32 mock_ref_rc = 0;
static u32 mock_waiter_rc = 0;
static u32 mock_setval_rc = 0;
static int mock_unreg_calls = 0;
static int mock_setval_calls = 0;
static struct nv_rs_kms_rm_kcb_ex saved_rm_kcb;
static bool saved_rm_kcb_armed = false;
static struct nv_rs_kms_semsurf *g_race_ss = NULL;
static int g_race_mode = 0; /* 1: signal before 0x00da0003 check -> 0x7b; 2: signal after -> st=0; 3: immediate rm_cb; 4: lower slot & register newer waiter after SET_VALUE */
static struct nv_rs_kms_semsurf_waiter *g_late_waiter = NULL;
static nv_rs_kms_semsurf_cb_t g_late_cb = NULL;
static int kms_semsurf_signal(struct nv_rs_kms_semsurf *ss, u64 index, u64 value);
static int kms_semsurf_register_waiter(struct nv_rs_kms_semsurf *ss, u64 index, u64 wait_value,
                                       nv_rs_kms_semsurf_cb_t cb, void *ctx,
                                       struct nv_rs_kms_semsurf_waiter **out_waiter);
static void kms_semsurf_rm_waiter_cb(void *arg, void *ev_data, u32 h_event, u32 data, u32 status);

static int nv_rs_modeset_semsurf_import_dup(u32 gpu_id, u32 dst_c, u32 dst_p, u32 dst_h,
                                            u32 src_c, u32 src_h) {
    (void)gpu_id; (void)dst_c; (void)dst_p; (void)src_c; (void)src_h;
    if (mock_dup_rc == 0)
        mock_dup_last_h = dst_h;
    return mock_dup_rc;
}
static void kms_rm_free(u32 hr, u32 hp, u32 ho) {
    (void)hr;
    mock_free_calls++;
    mock_free_last_parent = hp;
    mock_free_last_obj = ho;
}
static int nv_rs_modeset_semsurf_read(u32 hc, u32 hs, u64 idx, u64 *out) {
    (void)hc; (void)hs;
    if (idx >= 16) return -ERANGE;
    *out = gpu_sem_slots[idx];
    return 0;
}
static u32 kms_rm_control(u32 hc, u32 ho, u32 cmd, void *params, u32 sz) {
    (void)hc; (void)ho;
    if (cmd == 0x00da0001U) {
        u32 *r = (u32 *)params;
        assert(sz == 8);
        if (mock_ref_rc) return mock_ref_rc;
        r[0] = 0x5001U;
        r[1] = 0x5002U;
        return 0;
    }
    if (cmd == 0x00da0003U) {
        u64 *p = (u64 *)params;
        struct nv_rs_kms_rm_kcb_ex kcb_copy;
        assert(sz == 32);
        if (mock_waiter_rc) return mock_waiter_rc;
        if (p[0] >= 16) return 0x2cU;
        if (g_race_mode == 1 && g_race_ss) {
            /* Concurrent kms_semsurf_signal runs BEFORE RM checks value:
             * must skip !w->rm_registered so &w->rm_kcb stays live (no UAF)
             * and 0x00da0003 returns 0x7b without double-firing cb! */
            g_race_mode = 0;
            assert(kms_semsurf_signal(g_race_ss, p[0], p[1]) == 0);
        }
        /* Read &w->rm_kcb AFTER concurrent signal: verifies zero UAF! */
        kcb_copy = *(struct nv_rs_kms_rm_kcb_ex *)(uintptr_t)p[3];
        assert(kcb_copy.func == kms_semsurf_rm_waiter_cb);
        if (gpu_sem_slots[p[0]] >= p[1]) return 0x7bU; /* NV_ERR_ALREADY_SIGNALLED */
        saved_rm_kcb = kcb_copy;
        saved_rm_kcb_armed = true;
        if (g_race_mode == 2 && g_race_ss) {
            /* Concurrent kms_semsurf_signal runs AFTER RM inserts waiter,
             * before register_waiter sets rm_registered=true. */
            g_race_mode = 0;
            assert(kms_semsurf_signal(g_race_ss, p[0], p[1]) == 0);
        } else if (g_race_mode == 3) {
            /* RM callback fires immediately before 0x00da0003 returns 0. */
            g_race_mode = 0;
            gpu_sem_slots[p[0]] = p[1];
            saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ho, 0, 0);
        }
        return 0;
    }
    if (cmd == 0x00da0004U) {
        u64 *p = (u64 *)params;
        assert(sz == 16);
        if (mock_setval_rc) return mock_setval_rc;
        if (p[0] >= 16) return 0x2cU;
        gpu_sem_slots[p[0]] = p[1];
        mock_setval_calls++;
        if (g_race_mode == 4 && g_race_ss && g_late_cb) {
            /* Simulate owner lowering the RM slot AFTER SET_VALUE(p[1]) and a new waiter
             * registering for a threshold below p[1] BEFORE kms_semsurf_signal scans waiters! */
            g_race_mode = 0;
            gpu_sem_slots[p[0]] = 2;
            assert(kms_semsurf_register_waiter(g_race_ss, p[0], 5, g_late_cb,
                                               (void *)0xbad1, &g_late_waiter) == 0);
        }
        return 0;
    }
    if (cmd == 0x00da0005U) {
        assert(sz == 24);
        mock_unreg_calls++;
        saved_rm_kcb_armed = false;
        return 0;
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
     * REF_MEMORY failure frees the acquired duplicate handle under NV_KMS_H_SUBDEVICE. */
    mock_free_calls = 0;
    mock_dup_last_h = 0;
    mock_dup_rc = -EPERM;
    ss = kms_semsurf_import(&dev, 0x1001U, 0x2001U, 4096);
    assert(IS_ERR(ss) && PTR_ERR(ss) == -EPERM && mock_free_calls == 0);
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
    assert(!IS_ERR(ss) && ss != NULL && ss->rm_backed);
    assert(kms_semsurf_read(ss, 0) == 0);
    gpu_sem_slots[0] = 1; /* GPU advances semaphore 0 -> 1 directly in memory! */
    assert(kms_semsurf_read(ss, 0) == 1);

    /* 3. Registering waiter for already-reached value 1 returns 1 immediately via 0x00da0003. */
    assert(kms_semsurf_register_waiter(ss, 0, 1, on_waiter_fired, (void *)0x11, &w1) == 1);
    assert(w1 == NULL && cb_fired == 0);

    /* 4. Registering waiter for future value 2: RM kernel callback fires waiter once! */
    assert(kms_semsurf_register_waiter(ss, 0, 2, on_waiter_fired, (void *)0x22, &w1) == 0);
    assert(w1 != NULL && saved_rm_kcb_armed);
    gpu_sem_slots[0] = 2;
    saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ss->rm_semsurf_handle, 0, 0);
    assert(cb_fired == 1 && cb_last_ctx == (void *)0x22);
    /* Duplicate / stale RM callback or cancel after fire is a safe no-op (zero UAF/double-fire!). */
    saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ss->rm_semsurf_handle, 0, 0);
    assert(cb_fired == 1);
    assert(!kms_semsurf_cancel_waiter(ss, w1));

    /* 5. Poll fallback fires waiter when GPU advances memory 2 -> 3 without RM callback. */
    assert(kms_semsurf_register_waiter(ss, 0, 3, on_waiter_fired, (void *)0x33, &w2) == 0);
    assert(ss->rm_poll_work.scheduled);
    gpu_sem_slots[0] = 3;
    kms_semsurf_rm_poll_work(&ss->rm_poll_work.work);
    assert(cb_fired == 2 && cb_last_ctx == (void *)0x33 && mock_unreg_calls == 1);

    /* 6. Cancel waiter unregisters via 0x00da0005, and late RM callback is safely ignored! */
    assert(kms_semsurf_register_waiter(ss, 0, 10, on_waiter_fired, (void *)0x44, &w3) == 0);
    assert(kms_semsurf_cancel_waiter(ss, w3));
    assert(mock_unreg_calls == 2);
    saved_rm_kcb.func(saved_rm_kcb.arg, NULL, ss->rm_semsurf_handle, 0, 0);
    assert(cb_fired == 2);

    /* 7. kms_semsurf_signal updates GPU memory via 0x00da0004 and signals waiters. */
    assert(kms_semsurf_register_waiter(ss, 0, 20, on_waiter_fired, (void *)0x55, &w3) == 0);
    assert(kms_semsurf_signal(ss, 0, 20) == 0);
    assert(mock_setval_calls == 1 && gpu_sem_slots[0] == 20 && cb_fired == 3 && cb_last_ctx == (void *)0x55);

    /* 8. Concurrent kms_semsurf_signal racing in-flight 0x00da0003 -> 0x7b (no UAF, no double-fire!). */
    g_race_ss = ss;
    g_race_mode = 1;
    w3 = (struct nv_rs_kms_semsurf_waiter *)0xdeadbeef;
    assert(kms_semsurf_register_waiter(ss, 0, 30, on_waiter_fired, (void *)0x66, &w3) == 1);
    assert(w3 == NULL && cb_fired == 3 && gpu_sem_slots[0] == 30);

    /* 9. Concurrent kms_semsurf_signal after RM insert, before rm_registered=true -> immediate 0-delay poll! */
    g_race_mode = 2;
    ss->rm_poll_work.scheduled = false;
    poll_last_delay = 999;
    assert(kms_semsurf_register_waiter(ss, 0, 40, on_waiter_fired, (void *)0x77, &w3) == 0);
    assert(w3 != NULL && ss->rm_poll_work.scheduled && poll_last_delay == 0 && cb_fired == 3);
    kms_semsurf_rm_poll_work(&ss->rm_poll_work.work);
    assert(cb_fired == 4 && cb_last_ctx == (void *)0x77);

    /* 10. Synchronous RM callback firing during 0x00da0003 leaves *out_waiter == NULL and fires once! */
    g_race_mode = 3;
    w3 = (struct nv_rs_kms_semsurf_waiter *)0xdeadbeef;
    assert(kms_semsurf_register_waiter(ss, 0, 50, on_waiter_fired, (void *)0x88, &w3) == 0);
    assert(w3 == NULL && cb_fired == 5 && cb_last_ctx == (void *)0x88);

    /* 11. BUSY_RETRY (0x03) on BOTH 0x00da0004 (signal) AND 0x00da0003 (register waiter) maps to -EAGAIN. */
    mock_setval_rc = 0x03U;
    assert(kms_semsurf_signal(ss, 0, 51) == -EAGAIN);
    mock_setval_rc = 0;
    mock_waiter_rc = 0x03U;
    w3 = (struct nv_rs_kms_semsurf_waiter *)0xdeadbeef;
    assert(kms_semsurf_register_waiter(ss, 0, 55, on_waiter_fired, (void *)0x89, &w3) == -EAGAIN);
    assert(w3 == NULL && list_empty(&ss->waiters));
    mock_waiter_rc = 0;

    /* 12. Poll rotation: 8 unsatisfied waiters + 9th satisfied waiter -> Pass 1 MUST reschedule itself,
     * and Pass 2 reaches waiter #9! */
    struct nv_rs_kms_semsurf_waiter *pending8[8];
    struct nv_rs_kms_semsurf_waiter *ninth = NULL;
    for (int i = 0; i < 8; i++) {
        assert(kms_semsurf_register_waiter(ss, 0, 500 + (u64)i, on_waiter_fired, (void *)(uintptr_t)(0x100 + i), &pending8[i]) == 0);
    }
    assert(kms_semsurf_register_waiter(ss, 0, 60, on_waiter_fired, (void *)0x999, &ninth) == 0);
    gpu_sem_slots[0] = 60; /* Satisfies ONLY the 9th waiter! */
    int before_cb = cb_fired;
    ss->rm_poll_work.scheduled = false;
    kms_semsurf_rm_poll_work(&ss->rm_poll_work.work); /* Pass 1 scans 1..8 and rotates 9 to front */
    assert(cb_fired == before_cb);
    assert(ss->rm_poll_work.scheduled); /* Pass 1 MUST schedule Pass 2! */
    ss->rm_poll_work.scheduled = false;
    kms_semsurf_rm_poll_work(&ss->rm_poll_work.work); /* Pass 2 reaches and fires waiter #9! */
    assert(cb_fired == before_cb + 1 && cb_last_ctx == (void *)0x999);
    assert(ss->rm_poll_work.scheduled); /* 8 unsatisfied waiters still remain! */

    /* 13. Stale SET_VALUE(70) MUST NOT falsely complete a newer waiter registered AFTER the
     * owner lowered the slot (70 -> 2), while still completing an older waiter registered BEFORE
     * SET_VALUE(70) AND preserving 0x7b immediate completion when slot >= wait_value! */
    struct nv_rs_kms_semsurf_waiter *older_w = NULL;
    gpu_sem_slots[1] = 0;
    assert(kms_semsurf_register_waiter(ss, 1, 5, on_waiter_fired, (void *)0x01d0, &older_w) == 0);
    g_race_ss = ss;
    g_late_cb = on_waiter_fired;
    g_late_waiter = NULL;
    g_race_mode = 4;
    before_cb = cb_fired;
    assert(kms_semsurf_signal(ss, 1, 70) == 0);
    assert(cb_fired == before_cb + 1 && cb_last_ctx == (void *)0x01d0); /* Older waiter completed */
    assert(g_late_waiter != NULL); /* Newer waiter registered after lower-to-2 stayed pending! */
    assert(kms_semsurf_cancel_waiter(ss, g_late_waiter)); /* Proves it was NOT completed! */
    /* Immediate 0x7b completion remains intact when slot is already >= wait_value. */
    assert(kms_semsurf_register_waiter(ss, 1, 2, on_waiter_fired, (void *)0x01d1, &w3) == 1);
    assert(w3 == NULL && cb_fired == before_cb + 1);

    kms_semsurf_destroy(&dev, ss);
    assert(list_empty(&nv_rs_kms_rm_waiters));
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "semsurf_rm_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_drm_semsurf_wait_cb_defers_signal_to_process_context(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        drm_macros = "\n".join(
            line
            for line in source.splitlines()
            if line.startswith("#define NV_RS_SEMSURF_INLINE_DRAIN_")
        )
        funcs = "\n".join(
            [
                drm_macros,
                extract_function(source, "static void nv_rs_semsurf_schedule_drain_locked("),
                extract_function(source, "static int nv_rs_semsurf_drain_queued_locked("),
                extract_function(source, "static void nv_rs_semsurf_post_wait_work_fn("),
                extract_function(source, "static void nv_rs_semsurf_wait_cb_fn("),
                extract_function(source, "static int nv_rs_ioctl_semsurf_fence_wait("),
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

typedef uint32_t u32;
typedef uint64_t u64;
typedef int atomic_t;
typedef int mutex_t;
typedef int spinlock_t;
#define THIS_MODULE ((void *)0x1)
#define GFP_KERNEL 0
#define U64_MAX (~0ULL)
#define NV_RS_SEMSURF_POST_WAIT_MAX_RETRIES 100U
#define NV_RS_GEM_FENCE_CTX 3U
#define msecs_to_jiffies(ms) ((unsigned long)(ms))
#define pr_warn_ratelimited(...) ((void)0)
static u32 usleep_calls = 0;
static void usleep_range(unsigned long lo, unsigned long hi) {
    (void)lo; (void)hi; usleep_calls++;
}
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define to_nv_gem(obj) container_of((obj), struct nv_rs_gem_object, base)
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define spin_lock_irqsave(l, f) do { (void)(l); (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(l); (void)(f); } while (0)
#define atomic_set(p, v) (*(p) = (v))
#define atomic_read(p) (*(p))
#define atomic_cmpxchg(p, old, newv) ({ \
    int _cur = *(p); \
    if (_cur == (old)) *(p) = (newv); \
    _cur; \
})

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev; INIT_LIST_HEAD(e);
}
#define list_first_entry(h, type, member) container_of((h)->next, type, member)

struct drm_device { int dummy; };
struct drm_file { int dummy; };
struct dma_fence { int dummy; };
struct dma_fence_cb { int dummy; };
struct work_struct { int dummy; };
struct delayed_work { struct work_struct work; };
struct workqueue_struct { int dummy; };
struct drm_gem_object { int refs; };
struct nv_rs_kms_semsurf { int id; };
struct drm_nvidia_semsurf_fence_wait_params {
    u32 fence_context_handle;
    u32 fd;
    u64 post_wait_value;
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    u32 kind;
    struct nv_rs_kms_semsurf *semsurf;
    u64 fence_sem_index;
    mutex_t post_wait_lock;
    spinlock_t post_wait_q_lock;
    struct list_head post_wait_queue;
    struct delayed_work post_wait_work;
    bool post_wait_work_queued;
    u64 post_wait_seq;
    atomic_t last_post_wait_err;
};
struct nv_rs_semsurf_wait_cb {
    struct dma_fence_cb cb;
    struct list_head link;
    struct nv_rs_kms_semsurf *semsurf;
    struct nv_rs_gem_object *ctx_gem;
    u64 index;
    u64 post_wait_value;
    u64 signal_seq;
    u32 retries;
};

static struct workqueue_struct dummy_wq;
static struct workqueue_struct *nv_rs_fence_wq = &dummy_wq;
static bool nv_rs_drm_exiting = false;
static bool in_atomic_ctx = false;
static struct delayed_work *queued_wq_work = NULL;
static struct delayed_work *scheduled_sys_work = NULL;
static unsigned long queued_delay = 999;
static int mod_refs = 10;
static u64 signaled_log[64];
static int signaled_log_n = 0;
static int mock_signal_rc = 0;
static int mock_signal_calls = 0;
static int mock_signal_eagain_budget = 0; /* >0: return -EAGAIN this many times, then 0; -1: custom */
static u64 mock_signal_fail_val = 0; /* If non-zero, always return -EAGAIN for this value */
static struct nv_rs_gem_object *mock_lookup_gem = NULL;
static struct dma_fence mock_in_fence = { 0 };
static int mock_add_cb_rc = -ENOENT;

static bool try_module_get(void *m) { (void)m; mod_refs++; return true; }
static void module_put(void *m) { (void)m; assert(mod_refs > 0); mod_refs--; }
static void drm_gem_object_get(struct drm_gem_object *obj) { obj->refs++; }
static void drm_gem_object_put(struct drm_gem_object *obj) { assert(obj->refs > 0); obj->refs--; }
static void *kzalloc(size_t sz, int fl) { (void)fl; return calloc(1, sz); }
static void kfree(void *p) { free(p); }
static bool drm_dev_enter(struct drm_device *d, int *idx) { (void)d; *idx = 1; return true; }
static void drm_dev_exit(int idx) { (void)idx; }
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *f, u32 h) {
    (void)f; (void)h;
    if (!mock_lookup_gem) return NULL;
    drm_gem_object_get(&mock_lookup_gem->base);
    return &mock_lookup_gem->base;
}
static struct dma_fence *sync_file_get_fence(int fd) { (void)fd; return &mock_in_fence; }
static void dma_fence_put(struct dma_fence *f) { (void)f; }
static int dma_fence_add_callback(struct dma_fence *f, struct dma_fence_cb *cb,
                                  void (*fn)(struct dma_fence *, struct dma_fence_cb *)) {
    (void)f; (void)cb; (void)fn;
    return mock_add_cb_rc;
}

static bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long d) {
    assert(wq == &dummy_wq);
    queued_wq_work = dw;
    queued_delay = d;
    return true;
}
static bool schedule_delayed_work(struct delayed_work *dw, unsigned long d) {
    scheduled_sys_work = dw;
    queued_delay = d;
    return true;
}
static int mock_semsurf_signal(struct nv_rs_kms_semsurf *ss, u64 idx, u64 val) {
    (void)ss; (void)idx;
    assert(!in_atomic_ctx); /* MUST NEVER run in dma_fence_cb atomic context! */
    mock_signal_calls++;
    if (mock_signal_fail_val != 0 && val == mock_signal_fail_val)
        return -EAGAIN;
    if (mock_signal_eagain_budget > 0) {
        mock_signal_eagain_budget--;
        return -EAGAIN;
    }
    if (mock_signal_rc != 0)
        return mock_signal_rc;
    if (signaled_log_n < 64)
        signaled_log[signaled_log_n++] = val;
    return 0;
}
static struct {
    int (*semsurf_signal)(struct nv_rs_kms_semsurf *, u64, u64);
} nv_kms = { .semsurf_signal = mock_semsurf_signal };
"""
        cases = r"""
int main(void) {
    struct drm_device ddev = { 0 };
    struct drm_file dfile = { 0 };
    struct nv_rs_kms_semsurf ss = { .id = 7 };
    struct nv_rs_gem_object gem;
    struct dma_fence fence = { 0 };
    struct nv_rs_semsurf_wait_cb *wcb;
    struct drm_nvidia_semsurf_fence_wait_params wp;
    int start_mod_refs = mod_refs;

    memset(&gem, 0, sizeof(gem));
    gem.base.refs = 1;
    gem.kind = NV_RS_GEM_FENCE_CTX;
    gem.semsurf = &ss;
    gem.fence_sem_index = 3;
    INIT_LIST_HEAD(&gem.post_wait_queue);
    mock_lookup_gem = &gem;

    /* 1. Atomic dma_fence_cb enqueues & schedules post_wait_work(0), never signals in atomic ctx. */
    wcb = calloc(1, sizeof(*wcb));
    INIT_LIST_HEAD(&wcb->link);
    wcb->semsurf = &ss;
    wcb->ctx_gem = &gem;
    wcb->index = 3;
    wcb->post_wait_value = 99;
    gem.base.refs++; mod_refs++;

    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(queued_wq_work == &gem.post_wait_work && queued_delay == 0 && gem.post_wait_work_queued);
    assert(mock_signal_calls == 0 && gem.base.refs == 3 && mod_refs == start_mod_refs + 2);

    /* 2. Transient BUSY_RETRY (-EAGAIN) requeues without dropping wcb/gem/module; retry succeeds! */
    mock_signal_rc = -EAGAIN;
    queued_wq_work = NULL;
    nv_rs_semsurf_post_wait_work_fn(&gem.post_wait_work.work);
    assert(queued_wq_work == &gem.post_wait_work && queued_delay == 2 && wcb->retries == 1);
    assert(gem.base.refs == 3 && mod_refs == start_mod_refs + 2);

    mock_signal_rc = 0;
    nv_rs_semsurf_post_wait_work_fn(&gem.post_wait_work.work);
    assert(signaled_log_n == 1 && signaled_log[0] == 99);
    assert(!gem.post_wait_work_queued && list_empty(&gem.post_wait_queue));
    assert(gem.base.refs == 1 && mod_refs == start_mod_refs);

    /* 3. Strict FIFO ordering exercised directly via nv_rs_ioctl_semsurf_fence_wait() with an
     * already-signaled fence (-ENOENT): queued seq (val=5) MUST NOT be overtaken by val=1! */
    signaled_log_n = 0;
    wcb = calloc(1, sizeof(*wcb));
    INIT_LIST_HEAD(&wcb->link);
    wcb->semsurf = &ss;
    wcb->ctx_gem = &gem;
    wcb->index = 3;
    wcb->post_wait_value = 5;
    gem.base.refs++; mod_refs++;
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;

    /* 3a. While queued val=5 stays -EAGAIN, ioctl returns -EAGAIN, sleeps <= MAX_SLEEPS,
     * leaves val=5 queued, and NEVER writes val=1 out of order! */
    mock_signal_rc = -EAGAIN;
    mock_add_cb_rc = -ENOENT;
    usleep_calls = 0;
    memset(&wp, 0, sizeof(wp));
    wp.fence_context_handle = 1;
    wp.fd = 42;
    wp.post_wait_value = 1;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == -EAGAIN);
    assert(usleep_calls <= NV_RS_SEMSURF_INLINE_DRAIN_MAX_SLEEPS);
    assert(!list_empty(&gem.post_wait_queue) && signaled_log_n == 0);

    /* 3b. Once RM accepts writes, retrying the ioctl commits [5, 1] in strict FIFO order! */
    mock_signal_rc = 0;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == 0);
    assert(signaled_log_n == 2 && signaled_log[0] == 5 && signaled_log[1] == 1);
    /* Worker runs later on now-empty queue and cleanly releases its worker ref. */
    nv_rs_semsurf_post_wait_work_fn(&gem.post_wait_work.work);
    assert(!gem.post_wait_work_queued && gem.base.refs == 1 && mod_refs == start_mod_refs);

    /* 3c. Bounded total inline drain budget: queueing 20 entries (> INLINE_DRAIN_BUDGET=16)
     * drains only 16 entries inline, schedules post_wait_work, and returns -EAGAIN without
     * writing val=999 out of order; worker finishes remaining 4, then retry writes 999! */
    signaled_log_n = 0;
    mock_signal_calls = 0;
    usleep_calls = 0;
    for (u64 k = 1; k <= 20; k++) {
        wcb = calloc(1, sizeof(*wcb));
        INIT_LIST_HEAD(&wcb->link);
        wcb->semsurf = &ss;
        wcb->ctx_gem = &gem;
        wcb->index = 3;
        wcb->post_wait_value = 100 + k;
        gem.base.refs++; mod_refs++;
        in_atomic_ctx = true;
        nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
        in_atomic_ctx = false;
    }
    wp.post_wait_value = 999;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == -EAGAIN);
    assert(mock_signal_calls == (int)NV_RS_SEMSURF_INLINE_DRAIN_BUDGET);
    assert(signaled_log_n == (int)NV_RS_SEMSURF_INLINE_DRAIN_BUDGET);
    assert(usleep_calls == 0);
    assert(!list_empty(&gem.post_wait_queue));
    nv_rs_semsurf_post_wait_work_fn(&gem.post_wait_work.work);
    assert(list_empty(&gem.post_wait_queue) && !gem.post_wait_work_queued);
    assert(signaled_log_n == 20 && signaled_log[19] == 120);
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == 0);
    assert(signaled_log_n == 21 && signaled_log[20] == 999);
    assert(gem.base.refs == 1 && mod_refs == start_mod_refs);

    /* 3d. Shared sleep budget across multiple entries (independent of attempt budget):
     * entry 1 consumes all 4 sleeps before succeeding on attempt 5; entry 2 returns -EAGAIN
     * on attempt 1 -> MUST NOT sleep a 5th time, leaves entry 2 queued, returns -EAGAIN! */
    signaled_log_n = 0;
    mock_signal_calls = 0;
    usleep_calls = 0;
    for (u64 k = 1; k <= 2; k++) {
        wcb = calloc(1, sizeof(*wcb));
        INIT_LIST_HEAD(&wcb->link);
        wcb->semsurf = &ss;
        wcb->ctx_gem = &gem;
        wcb->index = 3;
        wcb->post_wait_value = 200 + k;
        gem.base.refs++; mod_refs++;
        in_atomic_ctx = true;
        nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
        in_atomic_ctx = false;
    }
    mock_signal_eagain_budget = 4; /* entry 1 sleeps 4x then succeeds on attempt 5 */
    mock_signal_fail_val = 202;    /* entry 2 returns -EAGAIN on attempt 1 */
    wp.post_wait_value = 777;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == -EAGAIN);
    assert(usleep_calls == NV_RS_SEMSURF_INLINE_DRAIN_MAX_SLEEPS);
    assert(mock_signal_calls == 6); /* 5 on entry 1 + 1 on entry 2 (well under 16 attempt budget) */
    assert(signaled_log_n == 1 && signaled_log[0] == 201);
    assert(!list_empty(&gem.post_wait_queue)); /* entry 2 still queued; 777 NOT written! */
    mock_signal_fail_val = 0;
    mock_signal_eagain_budget = 0;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == 0);
    assert(signaled_log_n == 3 && signaled_log[1] == 202 && signaled_log[2] == 777);
    nv_rs_semsurf_post_wait_work_fn(&gem.post_wait_work.work);
    assert(!gem.post_wait_work_queued && gem.base.refs == 1 && mod_refs == start_mod_refs);

    /* 3e. Inline -ENOENT -EAGAIN (busy RM slot or deferred drain) MUST return -EAGAIN
     * to the ioctl caller WITHOUT poisoning gem.last_post_wait_err! */
    atomic_set(&gem.last_post_wait_err, 0);
    mock_signal_eagain_budget = 10; /* exceeds 5 inline tries -> returns -EAGAIN */
    wp.post_wait_value = 888;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == -EAGAIN);
    assert(atomic_read(&gem.last_post_wait_err) == 0);
    mock_signal_eagain_budget = 0;

    /* 4. Permanent write failure records last_post_wait_err visibly (fallback uses schedule_delayed_work). */
    nv_rs_fence_wq = NULL;
    scheduled_sys_work = NULL;
    wcb = calloc(1, sizeof(*wcb));
    INIT_LIST_HEAD(&wcb->link);
    wcb->semsurf = &ss;
    wcb->ctx_gem = &gem;
    wcb->index = 4;
    wcb->post_wait_value = 123;
    gem.base.refs++; mod_refs++;
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(scheduled_sys_work == &gem.post_wait_work);
    mock_signal_rc = -ERANGE;
    nv_rs_semsurf_post_wait_work_fn(&scheduled_sys_work->work);
    assert(atomic_read(&gem.last_post_wait_err) == -ERANGE);
    assert(!gem.post_wait_work_queued && gem.base.refs == 1 && mod_refs == start_mod_refs);

    /* 4b. Subsequent successful inline AND worker writes MUST NOT clear an unconsumed
     * async error in last_post_wait_err until a fence constructor consumes it! */
    nv_rs_fence_wq = &dummy_wq;
    mock_signal_rc = 0;
    wp.post_wait_value = 456;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == 0);
    assert(atomic_read(&gem.last_post_wait_err) == -ERANGE);

    wcb = calloc(1, sizeof(*wcb));
    INIT_LIST_HEAD(&wcb->link);
    wcb->semsurf = &ss;
    wcb->ctx_gem = &gem;
    wcb->index = 4;
    wcb->post_wait_value = 457;
    gem.base.refs++; mod_refs++;
    queued_wq_work = NULL;
    in_atomic_ctx = true;
    nv_rs_semsurf_wait_cb_fn(&fence, &wcb->cb);
    in_atomic_ctx = false;
    assert(queued_wq_work == &gem.post_wait_work);
    nv_rs_semsurf_post_wait_work_fn(&queued_wq_work->work);
    assert(atomic_read(&gem.last_post_wait_err) == -ERANGE);
    assert(!gem.post_wait_work_queued && gem.base.refs == 1 && mod_refs == start_mod_refs);

    /* 4c. Synchronous inline SET_VALUE failure returns directly WITHOUT latching last_post_wait_err! */
    atomic_set(&gem.last_post_wait_err, 0);
    mock_signal_rc = -EINVAL;
    wp.post_wait_value = 458;
    assert(nv_rs_ioctl_semsurf_fence_wait(&ddev, &wp, &dfile) == -EINVAL);
    assert(atomic_read(&gem.last_post_wait_err) == 0);
    mock_signal_rc = 0;
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "drm_wait_cb_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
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
        self.assertIn("crtc->gamma_store", setup_fn, "legacy 1024-entry gamma store must be initialized to full 16-bit identity ramp")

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
        self.assertIn("unwind_rm_clean", alloc_fn)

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
struct nv_rs_kms_memory {
    u64 size; u8 is_vidmem; u64 vram_offset; u64 vram_token; u64 bar1_phys; u64 bar1_cookie;
    void *kmap_addr; u32 rm_mem_handle; u32 rm_ctxdma_handle;
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; };
/* #1272 dynamic BAR1 hooks referenced by the extracted code. */
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
struct nv_rs_kms_retained_luts {
    struct list_head link; u32 gpu_id; u32 h_client;
    struct nv_rs_modeset_dma_buf bufs[NV_RS_KMS_MAX_HEADS];
    u64 vram_tokens[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_vram_list;
};
struct nv_rs_kms_gpu_caps { u32 core_channel_class; u32 window_channel_class; u64 bar1_phys; };
struct nv_rs_kms_head_state {
    struct nv_rs_modeset_dma_buf lut_buf;
    struct nv_rs_kms_memory *lut_mem;
    void *lut_bar1_va;
    u64 lut_vram_token;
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
static int mock_dma_alloc_calls = 0;
static int mock_vram_free_calls = 0;
static int mock_bar1_reads = 0;

static void memcpy_toio(void *dst, const void *src, size_t n) { memcpy(dst, src, n); }
static u32 readl(const void *p) { (void)p; mock_bar1_reads++; return 0; }
static void *ioremap_wc(u64 phys, size_t sz) { (void)phys; (void)sz; return mock_ioremap_ok ? mock_vram_bar1 : NULL; }
static void iounmap(void *p) { (void)p; }
static struct nv_rs_kms_memory *kms_alloc_memory_internal(struct nv_rs_kms_device *d, u64 sz, u8 bl, u8 cmp, u32 fl, bool static_bar1_only, u64 *out_retained) {
    (void)bl; (void)cmp; (void)fl;
    /* LUT ioremaps have no BAR1 revoker: never accept a dynamic BAR1 window. */
    assert(static_bar1_only);
    if (out_retained) *out_retained = 0ULL;
    if (!mock_vidmem_ok) {
        if (out_retained) *out_retained = mock_failed_alloc_retained_tok;
        return NULL;
    }
    struct nv_rs_kms_mem_entry *e = calloc(1, sizeof(*e));
    INIT_LIST_HEAD(&e->link);
    e->mem.size = sz; e->mem.is_vidmem = 1; e->mem.vram_offset = 0x400000ULL; e->mem.bar1_phys = 0xf0000000ULL;
    e->mem.vram_token = mock_vram_token_val;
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
    assert(dev.lut_retention != NULL);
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
    mock_failed_alloc_retained_tok = 0ULL;

    /* 3. Blackwell (C97D/C97E) fallback when VRAM alloc fails uses sysmem + preallocated lut_retention! */
    dev.caps.core_channel_class = 0xc97dU; dev.caps.window_channel_class = 0xc97eU;
    kms_init_head_luts(&dev);
    assert(dev.heads[0].lut_ready && dev.lut_retention != NULL && mock_dma_alloc_calls == 1);
    assert(mock_sysmem_dma[NV_RS_KMS_ILUT_OFF + 32] == 0x55U && mock_sysmem_dma[NV_RS_KMS_OLUT_OFF + 32] == 0xaaU);
    free(dev.lut_retention);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_init_head_luts_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_hw_color_mgmt_and_vrr_pushbuffer_emission(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static bool nvdisp_pb_has_room("),
                extract_function(source, "static inline void nvdisp_pb_apply_wrap("),
                extract_function(source, "static bool nvdisp_pb_make_room("),
                extract_function(source, "static noinline bool kms_dp_auxch_xfer_1byte("),
                extract_function(source, "static noinline bool kms_vrr_set_dp_ignore_msa_gsp("),
                extract_function(source, "static noinline bool kms_vrr_tell_rm_display_info_gsp("),
                extract_function(source, "static noinline void kms_vrr_clear_elv_block_gsp("),
                extract_function(source, "static noinline void kms_vrr_arm_lwsv_gsp("),
                extract_function(source, "static noinline bool kms_vrr_config_pstate_switch_gsp("),
                extract_function(source, "static noinline void kms_hw_push_vrr_core("),
                extract_function(source, "static bool kms_head_lut_backed("),
                extract_function(source, "static void kms_head_lut_c9_addr("),
                extract_function(source, "static noinline void kms_hw_push_olut_core("),
                extract_function(source, "static noinline void kms_hw_push_win_color("),
                extract_function(source, "static noinline bool kms_vrr_teardown_rm_and_dp("),
                extract_function(source, "static bool kms_vrr_slot_in_use("),
                extract_function(source, "static bool kms_vrr_dpy_active_on_any_head("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_find_pending_cleanup("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_alloc_cleanup_slot("),
                extract_function(source, "static bool kms_vrr_has_free_cleanup_slot("),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup("),
                extract_function(source, "static bool kms_vrr_record_pending_power_off("),
                extract_function(source, "static void kms_vrr_cancel_pending_power_off("),
                extract_function(source, "static bool kms_vrr_drain_slot("),
                extract_function(source, "static int kms_vrr_drain_dpy_vrr_only("),
                extract_function(source, "static bool kms_vrr_drain_head_power_off_cleanups("),
                extract_function(source, "static void kms_vrr_retry_head_power_off_only("),
                extract_function(source, "static noinline int kms_vrr_setup_rm_and_dp("),
                extract_function(source, "static noinline int kms_hw_apply_vrr_transition("),
                extract_function(source, "static int kms_hw_commit_head("),
                extract_function(source, "static int kms_commit_head("),
                extract_function(source, "static u32 kms_get_head_features_locked("),
                extract_function(source, "static noinline int kms_set_lut("),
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
#define wmb() ((void)0)
#define dma_wmb() ((void)0)
#define memcpy_toio(dst, src, n) memcpy((dst), (src), (n))
#define kvzalloc(sz, fl) calloc(1, (sz))
#define kvfree free
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define div_u64(a, b) ((a) / (b))
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))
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

#define NV_RS_KMS_MAX_HEADS 4
#define NV_RS_KMS_MAX_CONNECTORS 16
#define NV_RS_KMS_LUT_MAX_ENTRIES 1024U
#define NV_RS_KMS_HEAD_FEAT_COLOR_MGMT (1U << 0)
#define NV_RS_KMS_HEAD_FEAT_VRR        (1U << 1)
#define NV_RS_KMS_CONN_DP   1
#define NV_RS_KMS_CONN_HDMI 2
#define NV_RS_KMS_CONN_EDP  3

#define NV0073_CMD_SYSTEM_VRR_DISPLAY_INFO  0x0073012cU
#define NV0073_CMD_SYSTEM_CLEAR_ELV_BLOCK   0x0073012eU
#define NV0073_CMD_SYSTEM_ARM_LWSV          0x0073012fU
#define NV0073_CMD_SYSTEM_CONFIG_VRR_PSTATE 0x00730134U
#define NV0073_CMD_DP_AUXCH_CTRL            0x00731341U
#define NV_KMS_H_DISP_COMMON 0x80003U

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
#define NVDISP_WIN_SET_CROPPED_SIZE_IN 0x0298U
#define NVDISP_WIN_SET_SIZE_OUT        0x02a4U
#define NVDISP_WIN_SET_CONTROL         0x0308U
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
struct nv_rs_kms_head_commit {
    u32 head, dpy_id, connector_type, sor_index;
    u8 enable, tearing, vrr_enabled, out_applied, out_scanout_applied, pad2;
    u16 vrr_min_hz;
    struct nv_rs_kms_mode_timings mode;
    struct nv_rs_kms_memory *primary_mem;
    u64 primary_dma_addr;
    u32 fb_width, fb_height, fb_pitch, fb_format;
    u64 fb_modifier;
    u32 fb_offset;
    struct nv_rs_kms_memory *cursor_mem;
    s32 cursor_x, cursor_y;
    u32 cursor_w, cursor_h;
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
    bool color_degamma_en, color_gamma_en, color_ctm_en;
    s32 color_ctm_csc[3][4];
};
struct nv_rs_kms_vrr_cleanup {
    bool vrr_pending;
    bool power_off_pending;
    u32 head;
    u32 dpy_id;
    u32 sor_proto;
    struct nv_rs_kms_mode_timings mode;
};
struct nv_rs_kms_device {
    u32 h_client;
    bool rm_disp_ready, hw_channels_ready, has_physical_connectors, connector_probe_ok;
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
    u32 dsc_disconnected_mask, dsc_pending_power_off_mask;
    u64 dsc_teardown_gen;
    struct nv_rs_kms_vrr_cleanup vrr_pending_cleanups[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};

/* Pushbuffer & RM control event recorders. */
struct pb_rec { u32 off; u32 val; };
static struct pb_rec core_log[256];
static u32 core_log_n = 0;
static struct pb_rec win_log[256];
static u32 win_log_n = 0;
static bool pb_room_fail = false;
static bool pb_win_room_fail = false;
static u32 mock_core_get = 0U, mock_win_get = 0U;
static bool pb_wait_idle_ok = true;
static int pb_wait_idle_fail_on_call = 0;
static int pb_wait_idle_calls = 0;
static u32 rm_vrr_info_add = 0, rm_vrr_info_rem = 0, rm_clear_elv = 0;
static u32 rm_last_clear_elv_dpy = 0, rm_last_vrr_rem_dpy = 0, rm_last_pstate_off_dpy = 0;
static u32 rm_lwsv_arm = 0, rm_lwsv_disarm = 0, rm_pstate_on = 0, rm_pstate_off = 0;
static u32 rm_last_pstate_max_ext = 0;
static int rm_pstate_fail_mode = 0; /* 1: fail first pstate-on only (restore succeeds); 2: fail all pstate-on */
static int rm_pstate_fail_count = 0;
static u8 dpcd_107_dpy1 = 0x10U, dpcd_107_dpy2 = 0x10U;
static u32 aux_write_calls = 0, aux_dpy1_calls = 0;
static int aux_inject_mode = 0; /* 1: NACK, 2: short read, 3: DEFER->ACK, 4: BUSY_RETRY->ACK, 5: write NACK, 6: write NACK on dpy1 only */
static int aux_inject_count = 0;
static u32 cur_update_val = 0xffffffffU;
static u32 dp_train_calls = 0;
static u32 core_kickoff_calls = 0, core_last_kickoff_put = 0, win_kickoff_calls = 0;
static u32 monitor_power_off_calls = 0, monitor_power_off_last_dpy = 0;
static int mock_monitor_power_off_rc = 0;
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
    memcpy(&dpy_id, b + 0x04, 4);
    if (cmd == NV0073_CMD_SYSTEM_VRR_DISPLAY_INFO) {
        assert(sz == 12);
        if (b[8]) rm_vrr_info_add++; else { rm_vrr_info_rem++; rm_last_vrr_rem_dpy = dpy_id; }
    } else if (cmd == NV0073_CMD_SYSTEM_CLEAR_ELV_BLOCK) {
        assert(sz == 8);
        rm_clear_elv++;
        rm_last_clear_elv_dpy = dpy_id;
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
            if (rm_pstate_fail_mode == 2)
                return 0x56U;
            memcpy(&rm_last_pstate_max_ext, b + 0x0c, 4);
            rm_pstate_on++;
        } else {
            rm_pstate_off++;
            rm_last_pstate_off_dpy = dpy_id;
        }
    } else if (cmd == NV0073_CMD_DP_AUXCH_CTRL) {
        u32 aux_cmd, ret_sz = 1U, reply = 0U, retry_ms = 0U;
        assert(sz == 48);
        if (dpy_id == 0x100U)
            aux_dpy1_calls++;
        memcpy(&aux_cmd, b + 0x0c, 4);
        if ((aux_cmd & 3U) == 1U) {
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
            b[0x14] = *dpcd_slot_for(dpy_id);
        } else {
            if (aux_inject_mode == 5 || (aux_inject_mode == 6 && dpy_id == 0x100U)) {
                reply = 1U; ret_sz = 0U; /* Write NACK */
                memcpy(b + 0x24, &ret_sz, 4); memcpy(b + 0x28, &reply, 4);
                return 0;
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
    (void)c; (void)put;
    pb_wait_idle_calls++;
    if (pb_wait_idle_fail_on_call > 0 && pb_wait_idle_calls == pb_wait_idle_fail_on_call)
        return false;
    return pb_wait_idle_ok;
}
static const u8 *g_bar0_base = NULL;
static void nvdisp_pb_kickoff(void *c, u32 put) {
    if ((const u8 *)c == g_bar0_base) {
        core_kickoff_calls++;
        core_last_kickoff_put = put;
        if (lut_ev_n < 16) lut_ev[lut_ev_n++] = 2;
    } else {
        win_kickoff_calls++;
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
static bool kms_train_dp_link_gsp(struct nv_rs_kms_device *d, u32 id, u32 s, u32 h,
                                  u32 proto, const struct nv_rs_kms_mode_timings *m,
                                  u64 hz, bool b, bool prev_dsc,
                                  struct nv_rs_dp_dsc_plan *plan) {
    (void)d; (void)id; (void)s; (void)h; (void)proto; (void)m; (void)hz; (void)b; (void)prev_dsc;
    if (plan) memset(plan, 0, sizeof(*plan));
    dp_train_calls++;
    return true;
}
static int kms_validate_mode_locked(struct nv_rs_kms_device *d, u32 id, u32 ct, u32 sor,
                                    const struct nv_rs_kms_mode_timings *m, u32 fmt) {
    (void)d; (void)id; (void)ct; (void)sor; (void)m; (void)fmt; return 0;
}
static bool kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *d, u32 h, u32 id) {
    (void)d; (void)h; (void)id; return true;
}
static bool nvdisp_pb_make_room(void __iomem *ctrl, struct nv_rs_modeset_dma_buf *pb, u32 *put, u32 bytes);
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) {
    u32 hbase = NVDISP_CORE_HEAD_BASE + h * ((d->caps.core_channel_class >= 0xc97dU) ? 0x800U : 0x400U);
    if (!nvdisp_pb_make_room(d->disp_bar0, &d->core_pb, &d->core_put, 48U))
        return false;
    nvdisp_pb_push1(&d->core_pb, &d->core_put, NVDISP_CORE_WIN_SET_CTRL_BASE + h * 0x80U, 0x0fU);
    nvdisp_pb_push1(&d->core_pb, &d->core_put, hbase + NVDISP_HEAD_SET_DISPLAY_ID0, 0U);
    nvdisp_pb_push1(&d->core_pb, &d->core_put, NVDISP_CORE_UPDATE, 0U);
    nvdisp_pb_kickoff(d->disp_bar0, d->core_put);
    return nvdisp_pb_wait_idle(d->disp_bar0, d->core_put);
}
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) { (void)d; return 0U; }
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) {
    (void)d; (void)a; (void)b; (void)c;
}
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 id) { (void)d; (void)id; return true; }
static bool kms_dp_drain_head_pending_mask(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 skip) {
    (void)d; (void)hs; (void)skip; return true;
}
static void kms_dp_record_rollback_cleanup(struct nv_rs_kms_device *d, struct nv_rs_kms_head_state *hs, u32 id) {
    (void)d; (void)hs; (void)id;
}
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) { (void)d; }
static void kms_vrr_adopt_retained_cleanups_locked(struct nv_rs_kms_device *d) { (void)d; }
static void kms_hw_push_dsc_core(struct nv_rs_kms_device *d, u32 hb, const struct nv_rs_dp_dsc_plan *p) {
    (void)d; (void)hb; (void)p;
}
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 id, bool on) {
    (void)d;
    if (!on) {
        if (mock_monitor_power_off_rc != 0)
            return mock_monitor_power_off_rc;
        monitor_power_off_calls++;
        monitor_power_off_last_dpy = id;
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

static bool log_has(const struct pb_rec *log, u32 n, u32 off, u32 val) {
    for (u32 i = 0; i < n; i++)
        if (log[i].off == off && log[i].val == val) return true;
    return false;
}
"""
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
    assert(log_has(win_log, win_log_n, NVDISP_WIN_UPDATE, 0U));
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
    assert(log_has(win_log, win_log_n, NVDISP_WIN_UPDATE, 0U));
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
    aux_inject_mode = 0;

    /* 8. Modeset while VRR stays ON (same dpy): clears ELV block before Core modeset! */
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled && dpcd_107_dpy1 == 0x90U);
    u32 elv_before = rm_clear_elv;
    c.mode.pixel_clock_khz = 590000; /* Force modeset on same dpy 0x100 with VRR still ON */
    assert(kms_commit_head(&dev, &c) == 0 && dev.heads[0].hw_vrr_enabled);
    assert(rm_clear_elv == elv_before + 1 && rm_last_clear_elv_dpy == 0x100U);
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
    rm_pstate_fail_mode = 2; /* both update and restore fail -> marks hw_vrr_dirty */
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(dev.heads[0].hw_vrr_enabled && dev.heads[0].hw_vrr_dirty && dpcd_107_dpy1 == 0x90U);
    rm_pstate_fail_mode = 0;
    c.vrr_min_hz = 48; /* Requesting cached rate MUST reconcile because hw_vrr_dirty is set! */
    kickoffs_before = core_kickoff_calls;
    assert(kms_commit_head(&dev, &c) == 0 && !dev.heads[0].hw_vrr_dirty);
    assert(core_kickoff_calls == kickoffs_before + 1);

    /* 8c. Minor 6: Active-VRR mode-change setup failure restores prev_mode (not failing new mode)! */
    rm_pstate_fail_mode = 1; /* fail new mode 295000 kHz, succeed on rollback to prev_mode 590000 kHz */
    rm_pstate_fail_count = 0;
    rm_last_pstate_max_ext = 0;
    c.mode.pixel_clock_khz = 295000;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(rm_last_pstate_max_ext == (590000U / 100U + 48U));
    assert(dev.heads[0].hw_vrr_enabled && !dev.heads[0].hw_vrr_dirty);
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
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(rm_vrr_info_rem == vrr_rem_before_pwr + 1 && dpcd_107_dpy2 == 0x10U);
    assert(monitor_power_off_calls == pwroff_before);
    struct nv_rs_kms_vrr_cleanup *pwr_slot = kms_vrr_find_pending_cleanup(&dev, 0x200U);
    assert(pwr_slot != NULL && !pwr_slot->vrr_pending && pwr_slot->power_off_pending);

    mock_monitor_power_off_rc = 0;
    assert(kms_commit_head(&dev, &c) == 0);
    assert(rm_vrr_info_rem == vrr_rem_before_pwr + 1); /* Did NOT repeat VRR teardown! */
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
     * applies MUST still finish submitting the Window flip and set out_applied=1 (while preserving
     * -EIO + pending cleanup), whereas a pre-submit VRR enable failure MUST leave out_applied=0
     * and NOT submit Window flip! */
    c.enable = 1; c.head = 0; c.dpy_id = 0x100U; c.vrr_enabled = 1; c.vrr_min_hz = 48;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 1U && dev.heads[0].hw_vrr_enabled);
    u32 win_k_before = win_kickoff_calls;
    win_log_n = 0;
    aux_inject_mode = 6; /* Fail DP AUX write on dpy1 (0x100) during same-display VRR disable */
    c.vrr_enabled = 0; c.vrr_min_hz = 0;
    assert(kms_commit_head(&dev, &c) == -EIO);
    assert(c.out_applied == 1U); /* Core + Window BOTH submitted before returning -EIO! */
    assert(win_kickoff_calls == win_k_before + 1);
    assert(log_has(win_log, win_log_n, NVDISP_WIN_UPDATE, 0U));
    assert(!dev.heads[0].hw_vrr_enabled && kms_vrr_find_pending_cleanup(&dev, 0x100U) != NULL);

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
     * out_scanout_applied=1); physical head missing Window channel (win_ready=false) sets
     * out_applied=1 (Core) but out_scanout_applied=0! */
    u8 *saved_bar0 = dev.disp_bar0;
    dev.disp_bar0 = NULL;
    u32 seq_before = dev.heads[0].flip_seq;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 0U && c.out_scanout_applied == 0U);
    assert(dev.heads[0].flip_seq == seq_before + 1);
    dev.has_physical_connectors = false;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 0U && c.out_scanout_applied == 1U);
    dev.has_physical_connectors = true;
    dev.disp_bar0 = saved_bar0;

    dev.win_ready[0] = false;
    c.mode.pixel_clock_khz = 591000; /* Force Core modeset while primary FB flip is requested */
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 1U && c.out_scanout_applied == 0U);
    dev.win_ready[0] = true;
    c.mode.pixel_clock_khz = 590000;
    assert(kms_commit_head(&dev, &c) == 0 && c.out_applied == 1U && c.out_scanout_applied == 1U);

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

    free(dev.heads[0].lut_shadow);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_color_vrr_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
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
                extract_function(source, "static bool kms_vrr_slot_in_use("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_find_pending_cleanup("),
                extract_function(source, "static struct nv_rs_kms_vrr_cleanup *\nkms_vrr_alloc_cleanup_slot("),
                extract_function(source, "static bool kms_vrr_record_pending_cleanup("),
                extract_function(source, "static bool kms_vrr_record_pending_power_off("),
                extract_function(source, "static bool kms_vrr_retain_slot_locked("),
                extract_function(source, "static void kms_vrr_retain_pending_cleanups("),
                extract_function(source, "static bool kms_vrr_adopt_slot_locked("),
                extract_function(source, "static void kms_vrr_adopt_retained_cleanups_locked("),
                extract_function(source, "static void kms_release_lut_vidmem_entry("),
                extract_function(source, "static void kms_retire_retained_luts("),
                extract_function(source, "static int kms_open_device("),
                extract_function(source, "static void kms_close_device("),
            ]
        )
        harness = r"""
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
typedef int atomic_t;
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
#define kfree free
#define kvfree free
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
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
struct nv_rs_kms_memory {
    u8 is_vidmem; u64 vram_token; void *kmap_addr;
    u64 bar1_phys; u64 bar1_cookie;
    u32 rm_mem_handle; u32 rm_ctxdma_handle;
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; };
/* #1272 dynamic BAR1 hooks referenced by the extracted code. */
static void kms_zap_mem_bar1_revokers(struct nv_rs_kms_memory *m) { (void)m; }
static void nv_rs_modeset_bar1_unmap(u32 g, u64 c) { (void)g; (void)c; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
struct nv_rs_kms_gpu_caps {
    u32 gpu_id; u32 disp_class; u8 display_present, max_heads, max_sors, max_windows;
    u8 generic_page_kind, page_kind_generation, sector_layout;
    u64 bar0_phys, bar0_size;
};
struct nv_rs_kms_mode_timings { u32 pixel_clock_khz; };
struct nv_rs_kms_vrr_cleanup {
    bool vrr_pending;
    bool power_off_pending;
    u32 head, dpy_id, sor_proto;
    struct nv_rs_kms_mode_timings mode;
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
    bool lut_rm_retained;
    u8 *lut_shadow;
    u32 lut_ctxdma;
    bool lut_ready;
    bool hw_active;
    bool hw_detach_pending;
    bool hw_dsc_enabled;
    bool hw_vrr_enabled;
    bool hw_vrr_dirty;
    u32 hw_dpy_id;
    u32 hw_sor_proto;
    struct nv_rs_kms_mode_timings hw_mode;
};
struct nv_rs_kms_retained_session {
    struct list_head link;
    struct list_head retiring_link;
    bool retiring;
    u64 seq;
    u32 gpu_id;
    u32 h_client;
    u32 unquiesced_sink_mask;
    u32 unquiesced_fec_mask;
    u32 unquiesced_fec_ready_mask;
    u32 unquiesced_power_off_mask;
    u32 unquiesced_vrr_count;
    struct nv_rs_kms_vrr_cleanup unquiesced_vrr[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_modeset_dma_buf crc_notifier_buf[NV_RS_KMS_MAX_HEADS];
};
struct nv_rs_kms_retained_luts {
    struct list_head link;
    u32 gpu_id;
    u32 h_client;
    struct nv_rs_modeset_dma_buf bufs[NV_RS_KMS_MAX_HEADS];
    u64 vram_tokens[NV_RS_KMS_MAX_HEADS];
    struct list_head retained_vram_list;
};
struct nv_rs_kms_device {
    struct list_head link;
    struct list_head closing_link;
    u32 refcount, gpu_id, h_client, num_heads, core_put;
    int hotplug_irq_slot;
    void *disp_bar0;
    bool rm_open, rm_disp_ready, hw_channels_ready;
    struct nv_rs_kms_gpu_caps caps;
    pthread_mutex_t conn_probe_lock;
    struct nv_rs_kms_retained_session *session_retention;
    struct nv_rs_kms_retained_luts *lut_retention;
    u32 dsc_teardown_sink_mask, dsc_teardown_fec_mask, dsc_teardown_fec_ready_mask;
    u32 dsc_pending_power_off_mask;
    struct nv_rs_kms_vrr_cleanup vrr_pending_cleanups[NV_RS_KMS_MAX_CONNECTORS];
    struct nv_rs_modeset_dma_buf core_pb;
    struct nv_rs_modeset_dma_buf win_pb[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    struct list_head mem_list;
    struct list_head retained_vram_list;
};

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
static LIST_HEAD(nv_rs_retained_session_list);
static LIST_HEAD(nv_rs_retained_lut_list);
static atomic64_t nv_rs_retire_seq_gen = 0;
static inline u64 atomic64_inc_return(atomic64_t *v) { return (u64)atomic_fetch_add(v, 1) + 1ULL; }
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
static void kms_retire_retained_sessions(u32 g, bool f) { (void)g; (void)f; }
static bool kms_has_retiring_session(u32 g) { (void)g; return false; }
static bool kms_has_retiring_session_locked(u32 g) { (void)g; return false; }
static bool kms_has_unquiesced_retained_session_locked(u32 g) { (void)g; return false; }
static u32 kms_dp_pending_dsc_mask(const struct nv_rs_kms_device *d) { (void)d; return 0U; }
static void kms_dp_mark_dsc_cleanup(struct nv_rs_kms_device *d, u32 a, u32 b, u32 c) { (void)d; (void)a; (void)b; (void)c; }
static bool kms_dp_teardown_dsc_gsp(struct nv_rs_kms_device *d, u32 id) { (void)d; (void)id; return true; }
static int kms_set_monitor_power_gsp(struct nv_rs_kms_device *d, u32 id, bool on) { (void)d; (void)id; (void)on; return 0; }
static bool kms_head_needs_quiesce(const struct nv_rs_kms_head_state *hs) { return hs->hw_dsc_enabled; }
static bool kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h) { (void)d; (void)h; return true; }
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
static u32 rm_free_handles[32];
static int close_event_order[8]; /* 1 = iounmap(lut_bar1), 2 = free_mem_entry */
static int close_event_n = 0;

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
static void *ioremap(u64 p, unsigned long sz) { (void)p; (void)sz; return NULL; }
static u32 kms_rm_free_status(u32 hc, u32 hp, u32 ho) {
    (void)hc; (void)hp;
    if (rm_free_n < 32)
        rm_free_handles[rm_free_n++] = ho;
    if (ho == NV_KMS_H_NVDISPLAY)
        return mock_nvdisp_free_status;
    return mock_root_free_status;
}
static void nv_rs_modeset_dma_free(struct nv_rs_modeset_dma_buf *b) {
    assert(b && b->os_handle);
    dma_freed_handles[dma_free_calls++] = b->os_handle;
    memset(b, 0, sizeof(*b));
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
    if (close_event_n < 8) close_event_order[close_event_n++] = 2;
    free(e);
}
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
        cases = r"""
struct open_arg { u32 gpu_id; struct nv_rs_kms_device *out; int rc; atomic_bool done; };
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
    mock_root_free_status = 0x56U;
    kms_close_device(dev);
    assert(close_event_n == 2 && close_event_order[0] == 1 && close_event_order[1] == 2);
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

    /* 2. Real concurrent pthread handoff test: pause kms_close_device(0x100U) mid-drain BEFORE
     * kms_vrr_retain_pending_cleanups publishes the record, start kms_open_device(0x100U) on
     * Thread 2, and open unrelated GPU 0x200U on the main thread. Unrelated 0x200U MUST open
     * immediately without waiting, while same-GPU 0x100U MUST wait until close finishes and
     * then adopt the retained VRR cleanup with valid head owner! */
    allow_kzalloc = true;
    mock_root_free_status = 0U;
    struct nv_rs_kms_device *dev_old = NULL;
    assert(kms_open_device(0x100U, &dev_old) == 0 && dev_old != NULL);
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

    /* Different GPU 0x200U opens IMMEDIATELY without waiting on GPU 0x100U's close! */
    struct nv_rs_kms_device *dev_other = NULL;
    assert(kms_open_device(0x200U, &dev_other) == 0 && dev_other != NULL);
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
    mock_close_wait_idle_ok = true;
    kms_close_device(dev_other);
    assert(list_empty(&nv_rs_kms_devices) && list_empty(&nv_rs_kms_closing_devices));
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_close_lut_retain_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-pthread", "-x", "c", "-", "-o", str(exe)],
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
                extract_function(source, "static noinline bool kms_dp_auxch_xfer_1byte("),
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

#define NV_RS_KMS_CONN_UNKNOWN 0
#define NV_RS_KMS_CONN_DP      1
#define NV_RS_KMS_CONN_HDMI    2
#define NV_RS_KMS_CONN_EDP     3
#define NV_RS_KMS_CONN_DVI     4
#define NV_RS_KMS_CONN_VGA     5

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
    u32 dsc_disconnected_mask, dsc_teardown_sink_mask, dsc_teardown_fec_ready_mask, dsc_pending_power_off_mask;
    struct nv_rs_kms_gpu_caps caps;
};

static u8 mock_dpcd7_dpy0 = 0x41U; /* bit 6 set: MSA_TIMING_PAR_IGNORED = 1 */
static u8 mock_dpcd7_dpy1 = 0x01U; /* bit 6 clear: MSA_TIMING_PAR_IGNORED = 0 */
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
        u32 dpy_id = 0, addr = 0, ret_sz = 1U, reply = 0U;
        assert(cmd == 0x00731341U && sz == 48U);
        memcpy(&dpy_id, b + 0x04, 4);
        memcpy(&addr, b + 0x10, 4);
        assert(addr == 0x00007U);
        b[0x14] = (dpy_id == 1U) ? mock_dpcd7_dpy0 : mock_dpcd7_dpy1;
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
    assert(conns[0].dpy_id == 1U && conns[0].type == NV_RS_KMS_CONN_DP && conns[0].dp_msa_timing_par_ignored == 1U);
    assert(conns[1].dpy_id == 2U && conns[1].type == NV_RS_KMS_CONN_DP && conns[1].dp_msa_timing_par_ignored == 0U);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_dp_msa_probe_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)

    def test_modeset_alloc_memory_retains_vram_token_on_rm_unwind_failure(self) -> None:
        source = MODESET_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(source, "static struct nv_rs_kms_memory *\nkms_alloc_memory_internal("),
                extract_function(source, "static struct nv_rs_kms_memory *kms_alloc_memory("),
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
typedef int64_t atomic64_t;
#define GFP_KERNEL 0
#define __GFP_ZERO 0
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
#define kzalloc(sz, fl) calloc(1, (sz))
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
struct page { int dummy; };
struct nv_rs_modeset_vram_alloc { u64 vram_offset, size, token, bar1_phys; u32 pte_kind; };
struct nv_rs_kms_memory {
    u64 handle_id, size, vram_offset, vram_token, bar1_phys, bar1_cookie;
    u32 page_count, rm_mem_handle, rm_ctxdma_handle, refcount;
    u8 block_linear, compressible, is_vidmem, no_scanout;
    bool bar1_revoked, bar1_zap_done;
    struct page **pages;
};
struct nv_rs_kms_mem_entry { struct list_head link; struct nv_rs_kms_memory mem; };
struct nv_rs_kms_gpu_caps { u64 bar1_phys; u32 generic_page_kind, window_channel_class; };
struct nv_rs_kms_device {
    u32 gpu_id, h_client;
    bool rm_open, rm_disp_ready, hw_channels_ready;
    bool win_ready[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_gpu_caps caps;
    struct list_head mem_list;
    u64 bar1_revoke_epoch;
    struct list_head retained_vram_list;
};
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
static void kms_rm_free(u32 hc, u32 hp, u32 ho) { (void)hc;(void)hp;(void)ho; }
static u32 kms_rm_free_status(u32 hc, u32 hp, u32 ho) { (void)hc;(void)hp;(void)ho; return mock_rm_free_status; }
static int nv_rs_modeset_vram_alloc(u32 g, u64 sz, u64 al, u32 fl, struct nv_rs_modeset_vram_alloc *va) {
    (void)g;(void)al;(void)fl;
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
static struct page *alloc_page(int fl) { (void)fl; return NULL; }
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
    free(rec);
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "modeset_alloc_retain_vram_test"
            subprocess.run(
                ["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join([harness, funcs, cases]),
                text=True,
                check=True,
            )
            subprocess.run([str(exe)], check=True)


if __name__ == "__main__":
    unittest.main()
