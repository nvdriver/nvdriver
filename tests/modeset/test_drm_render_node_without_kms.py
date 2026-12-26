"""nv_rs_drm_register_gpu() when the KMS open fails: modeset=0 keeps its render node, modeset=1 is refused.

The node then has no KMS device (as every modeset=0 node of stock). The second half of main() uses it: open,
the ioctls, PRIME import, the KMS callbacks and the removal. Every nv_kms operation is a null pointer there.
"""
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

if str(pathlib.Path(__file__).resolve().parents[2] / "tests/vm") not in sys.path:
    sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "tests/vm"))
from cc_helper import cc_cmd  # noqa: E402

SOURCE = pathlib.Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"

HARNESS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define GFP_KERNEL 0
#define kzalloc(n, f) calloc(1, n)
#define kfree free
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define INIT_LIST_HEAD(l) ((void)(l))
#define list_for_each_entry(p, h, m) for ((p) = listed; (p); (p) = NULL)
#define list_add_tail(l, h) (listed = (void *)(l)) /* link is the first member */
#define list_del_init(l) ((void *)(l) == listed ? (void)(listed = NULL) : (void)0) /* a GEM object is not on it */
#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define ALIGN(x, a) (((x) + (a) - 1) & ~((u64)(a) - 1))
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(x) ALIGN(x, PAGE_SIZE)
#define DIV_ROUND_UP(a, b) (((a) + (b) - 1) / (b))
#define NV_RS_KMS_ALLOC_FORCE_SYSMEM 1U
#define pr_info(...) ((void)0)
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095)
#define PTR_ERR(p) ((int)(intptr_t)(p))
#define PCI_DEVFN(s, f) (((s) << 3) | (f))
struct bus { int x; };
static struct bus pci_bus_type;
struct device { struct bus *bus; };
struct pci_dev { struct device dev; int refs; unsigned vendor, class; };
#define PCI_VENDOR_ID_NVIDIA 0x10deU
#define PCI_BASE_CLASS_DISPLAY 0x03U
struct platform_device { struct device dev; };
struct list_head { int x; };
struct nv_rs_kms_device { int x; };
struct minor { int index; };
struct drm_device { void *dev_private; struct device *parent; struct minor *primary; int refs; bool unplugged; };
struct caps { void *os_device_ptr; u32 display_present, generic_page_kind, page_kind_generation, sector_layout; };
struct crtc { int base; };
struct completion { bool done; };
#define init_completion(c) ((c)->done = false)
#define init_waitqueue_head(q) ((void)(q))
struct nv_rs_drm_device {
    struct list_head link; u32 gpu_id, num_heads, num_connectors; struct nv_rs_kms_device *kms_dev;
    struct caps caps; struct pci_dev *pdev; struct platform_device *plat_dev; struct drm_device *dev;
    bool mode_config_inited, removing, is_placeholder; struct crtc crtcs[1];
    int master_lock, master_pid; uint64_t master_start_time; struct drm_file *active_master_file; void *active_master_filp;
    int gem_lock, semsurf_cancels_wq; struct list_head gem_list; struct completion kms_detached;
};
static struct nv_rs_drm_device *listed;
static int nv_rs_drm_reg_lock, nv_rs_drm_list_lock, nv_rs_drm_devices;
static bool nv_rs_drm_exiting, modeset, fbdev;
static struct { const char *name; } nv_rs_drm_driver;
static struct pci_dev gpu = { .dev = { .bus = &pci_bus_type }, .vendor = 0x10de, .class = 0x030200 };
static struct pci_dev audio = { .vendor = 0x10de, .class = 0x040300 };
static unsigned gpu_fn;
static struct nv_rs_kms_device kms;
static struct minor primary;
static struct drm_device drms[2], *newest = drms; /* a placeholder and its successor exist together */
#define drm (*newest)
static int open_rc, alloc_rc, kms_opens, registered;
static bool gpu_present = true, gpu_bound = true;

static int open_dev(u32 id, struct nv_rs_kms_device **out)
{
    (void)id;
    if (open_rc)
        return open_rc;
    kms_opens++;
    *out = &kms;
    return 0;
}
static void close_dev(struct nv_rs_kms_device *d) { if (d) kms_opens--; }
static int get_caps(struct nv_rs_kms_device *d, struct caps *c)
{
    assert(d);
    c->os_device_ptr = gpu_bound ? &gpu.dev : NULL;
    return 0;
}
static struct {
    int (*open_device)(u32, struct nv_rs_kms_device **);
    int (*open_unbound_device)(u32, struct nv_rs_kms_device **);
    int (*get_gpu_caps)(struct nv_rs_kms_device *, struct caps *);
    void (*close_device)(struct nv_rs_kms_device *);
    void (*release_issuer_permissions)(u64);
    void (*set_drm_master)(u32, u32, u64);
    void *(*free_memory)(), *(*semsurf_destroy)(), *(*export_memory)();
} nv_kms = { open_dev, open_dev, get_caps, close_dev, NULL, NULL, NULL, NULL, NULL };
static struct pci_dev *to_pci_dev(struct device *d) { (void)d; return &gpu; }
static struct pci_dev *pci_dev_get(struct pci_dev *p) { p->refs++; return p; }
static void pci_dev_put(struct pci_dev *p) { if (p) p->refs--; }
static struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned bus, unsigned devfn)
{
    assert(domain == 1 && bus == 0x41U && devfn >> 3 == 2U);
    if (!gpu_present || (devfn & 7U) > gpu_fn)
        return NULL;
    return pci_dev_get((devfn & 7U) == gpu_fn ? &gpu : &audio);
}
static struct platform_device *platform_device_register_simple(const char *n, int i, void *r, int c)
{
    (void)n; (void)i; (void)r; (void)c;
    abort();
}
static void platform_device_unregister(struct platform_device *p) { (void)p; abort(); }
static struct drm_device *drm_dev_alloc(const void *drv, struct device *parent)
{
    (void)drv;
    newest = &drms[newest == drms];
    drm = (struct drm_device){ .parent = parent, .primary = &primary, .refs = 1 };
    return alloc_rc ? (struct drm_device *)(intptr_t)alloc_rc : &drm;
}
static int nv_rs_setup_kms_objects(struct nv_rs_drm_device *d) { assert(d->kms_dev); return 0; }
static void nv_rs_drm_remove_conflicting_fb(struct pci_dev *p) { (void)p; }
static int drm_dev_register(struct drm_device *d, int f) { (void)d; (void)f; registered++; return 0; }
static void nv_rs_drm_release(struct drm_device *d);
static void drm_dev_get(struct drm_device *d) { d->refs++; }
static void drm_dev_put(struct drm_device *d) { if (--d->refs == 0) nv_rs_drm_release(d); }
static void drm_dev_unplug(struct drm_device *d) { d->unplugged = true; }
static bool drm_dev_enter(struct drm_device *d, int *idx) { *idx = 0; return !d->unplugged; }
static void drm_dev_exit(int idx) { (void)idx; }
/* Mode setting is off: none of these may run. */
#define NEVER(name) static void name(void *p) { (void)p; abort(); }
NEVER(drm_atomic_helper_shutdown) NEVER(drm_kms_helper_poll_fini) NEVER(drm_mode_config_cleanup)
NEVER(drm_kms_helper_poll_disable) NEVER(drm_kms_helper_poll_enable) NEVER(drm_kms_helper_hotplug_event)
NEVER(drm_crtc_handle_vblank)
struct drm_file { void *driver_priv; void *filp; };
#define mutex_init(l) ((void)(l))
#define atomic_set(a, v) (*(a) = (v))
#define atomic64_set(a, v) (*(a) = (v))
#define atomic_xchg(a, v) ({ __auto_type old_ = *(a); *(a) = (v); old_; })
#define atomic64_xchg atomic_xchg
#define READ_ONCE(x) (x)
struct nv_rs_drm_file_priv { u64 unique_id; };
typedef int atomic64_t;
static atomic64_t nv_rs_drm_file_id_gen;
#define atomic64_inc_return(a) (++*(a))
#define to_nv_drm_dev(d) ((struct nv_rs_drm_device *)(d)->dev_private)
struct drm_nvidia_get_dev_info_params {
    u32 gpu_id, mig_device, primary_index, supports_alloc, generic_page_kind, page_kind_generation, sector_layout,
        supports_sync_fd, supports_semsurf;
};
struct drm_nvidia_gem_import_nvkms_memory_params { u64 mem_size; };
struct drm_nvidia_gem_export_nvkms_memory_params { u32 handle; };
struct drm_nvidia_gem_export_dmabuf_memory_params { u32 handle, __pad; u64 nvkms_params_ptr, nvkms_params_size; };
struct drm_connector_list_iter { int x; };
struct drm_mode_create_dumb { u32 width, height, bpp, handle, pitch; u64 size; };
struct nv_rs_kms_memory { int x; };
struct sg_table { void *sgl; };
struct dma_buf { u64 size; };
struct dma_buf_attachment { struct dma_buf *dmabuf; };
struct drm_gem_object { struct drm_device *dev; const int *funcs; u64 size; };
enum { NV_RS_GEM_NVKMS, NV_RS_GEM_DMABUF, NV_RS_GEM_USERMEMORY, NV_RS_GEM_FENCE_CTX, NV_RS_GEM_PRIME_FENCE_CTX };
enum { NV_GEM_OBJECT_NVKMS, NV_GEM_OBJECT_DMABUF, NV_GEM_OBJECT_USERMEMORY, NV_GEM_OBJECT_UNKNOWN };
struct nv_rs_gem_object {
    struct drm_gem_object base; struct nv_rs_drm_device *nv_dev; int kind; struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
    bool tracked, kms_disowned; struct list_head dev_link; struct sg_table *fbdev_sgt;
};
#define to_nv_gem(o) ((struct nv_rs_gem_object *)(o))
static const int nv_rs_gem_object_funcs;
static struct drm_gem_object *handle_obj;
static int sgt_frees;
static int drm_gem_object_init(struct drm_device *d, struct drm_gem_object *o, u64 size)
{
    o->dev = d;
    o->size = size;
    return 0;
}
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *f, u32 h) { (void)f; (void)h; return handle_obj; }
static void drm_gem_object_put(struct drm_gem_object *o) { (void)o; }
static int drm_gem_handle_create(struct drm_file *f, struct drm_gem_object *o, u32 *h) { (void)f; (void)o; (void)h; abort(); }
static void drm_prime_gem_destroy(struct drm_gem_object *o, struct sg_table *s) { (void)o; (void)s; sgt_frees++; }
static void drm_gem_object_release(struct drm_gem_object *o) { (void)o; }
/* Lets the call through, so that the check of the KMS device itself is what refuses. */
static int nv_rs_drm_validate_gem_export_dmabuf(u8 m, u32 p, u32 t, u64 a, u64 s)
{
    (void)m; (void)p; (void)t; (void)a; (void)s;
    return 0;
}
static void nv_rs_drm_setup_fbdev(struct drm_device *d) { (void)d; }
static void nv_rs_drm_destroy_device(struct nv_rs_drm_device *d);
static void nv_rs_drm_clear_master(struct nv_rs_drm_device *nv_dev);
/* The SRCU section of nv_rs_kms_enter()/nv_rs_kms_exit(): single-threaded here. */
static int nv_rs_kms_srcu;
#define srcu_read_lock(s) ((void)(s), 0)
#define srcu_read_unlock(s, i) ((void)(s), (void)(i))
/* list_add_tail is the DRM device list here, so the object is only marked, as the driver marks it. */
static void nv_rs_gem_track(struct nv_rs_gem_object *g) { g->tracked = true; }
#define wait_for_completion(c) assert((c)->done) /* the driver would wait for ever */
#define complete_all(c) ((c)->done = true)
/* PRIME imports have no KMS memory, and no fbdev buffer exists */
static void nv_rs_free_fbdev_sgt(struct nv_rs_drm_device *d, void *t) { (void)d; (void)t; abort(); }
static void nv_rs_gem_release_kms(struct nv_rs_gem_object *g, struct nv_rs_kms_device *k) { (void)k; assert(!g->kms_mem); }
#define DMA_TO_DEVICE 1
#define dma_unmap_sgtable(d, s, dir, a) abort()
#define sg_free_table(s) abort()
/* The removal's KMS detach (nv_rs_drm_detach_kms) without GEM objects: the device goes at the unplug. */
static void nv_rs_drm_detach_kms(struct nv_rs_drm_device *nv_dev)
{
    struct nv_rs_kms_device *k = nv_dev->kms_dev;

    if (!k)
        return;
    nv_dev->kms_dev = NULL;
    nv_dev->kms_detached.done = true;
    nv_kms.close_device(k);
}
@FUNCTION@
static void drop(struct nv_rs_drm_device *d) { listed = NULL; free(d); }

/* The render node whose KMS device did not open, from the first open to the last reference. */
static void use_without_kms(u32 gpu_id)
{
    struct nv_rs_drm_device *d = drm.dev_private;
    struct drm_file file = { 0 };
    u64 params[16] = { 4096 };
    struct drm_nvidia_get_dev_info_params info;
    struct drm_mode_create_dumb dumb = { .width = 64, .height = 64, .bpp = 32 };
    struct dma_buf buf = { 4096 };
    struct dma_buf_attachment attach = { &buf };
    struct sg_table sgt = { &buf };
    struct nv_rs_gem_object *gem;

    drm_dev_get(&drm); /* the DRM core holds it for an open file */
    nv_rs_drm_master_set(&drm, &file, true); /* the first open of the primary node, as DRM core does it */
    assert(nv_rs_drm_open(&drm, &file) == 0 && file.driver_priv && d->active_master_file == &file);
    assert(nv_rs_ioctl_get_dev_info(&drm, &info, &file) == 0);
    assert(info.gpu_id == gpu_id && !info.supports_alloc && !info.supports_sync_fd && !info.supports_semsurf);
    for (int m = 0; m < 2; m++) {
        modeset = m; /* with 1 only the missing KMS device can refuse */
        assert(nv_rs_ioctl_dmabuf_supported(&drm, params, &file) == -EINVAL);
        assert(nv_rs_ioctl_fence_supported(&drm, params, &file) == -EINVAL);
        assert(nv_rs_ioctl_gem_alloc_nvkms_memory(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_ioctl_gem_import_nvkms_memory(&drm, params, &file) == -EINVAL);
        assert(nv_rs_ioctl_prime_fence_ctx_create(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_ioctl_semsurf_fence_ctx_create(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_ioctl_get_crtc_crc32(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_ioctl_get_crtc_crc32_v2(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_ioctl_grant_permissions(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_ioctl_revoke_permissions(&drm, params, &file) == -EOPNOTSUPP);
        assert(nv_rs_dumb_create(&file, &drm, &dumb) == -ENODEV);
    }
    modeset = false;
    assert(nv_rs_ioctl_get_dpy_for_conn(&drm, params, &file) == -EOPNOTSUPP);
    assert(nv_rs_ioctl_get_conn_for_dpy(&drm, params, &file) == -EOPNOTSUPP);

    /* A PRIME import needs no KMS device; handing it to NVKMS does. */
    gem = (void *)nv_rs_gem_prime_import_sg_table(&drm, &attach, &sgt);
    assert(!IS_ERR(gem) && gem->kind == NV_RS_GEM_DMABUF && drm.refs == 3);
    handle_obj = &gem->base;
    assert(nv_rs_ioctl_gem_export_nvkms_memory(&drm, params, &file) == -EINVAL);
    assert(nv_rs_ioctl_gem_export_dmabuf_memory(&drm, params, &file) == -EINVAL);

    /* The last release of an import does not wait for a KMS detach that never comes. */
    {
        struct nv_rs_gem_object *closed = (void *)nv_rs_gem_prime_import_sg_table(&drm, &attach, &sgt);

        assert(!IS_ERR(closed) && closed->tracked && drm.refs == 4);
        nv_rs_gem_free_object(&closed->base);
        assert(sgt_frees == 1 && drm.refs == 3);
        sgt_frees = 0;
    }

    nv_rs_drm_cb_gpu_suspend(gpu_id);
    nv_rs_drm_cb_gpu_resume(gpu_id);
    nv_rs_drm_cb_hotplug(gpu_id, ~0U);
    nv_rs_drm_cb_vblank(gpu_id, 0);

    /* GPU removal while the file and the import are still there: the last one frees the device. */
    nv_rs_drm_cb_gpu_remove(gpu_id);
    assert(!listed && drm.unplugged && drm.refs == 2 && drm.dev_private == d && gpu.refs == 1);
    assert(!d->active_master_file);
    nv_rs_drm_master_set(&drm, &file, false); /* a removed GPU */
    nv_rs_drm_master_drop(&drm, &file);
    assert(!d->active_master_file);
    assert(nv_rs_ioctl_get_dev_info(&drm, &info, &file) == -ENODEV);
    assert(nv_rs_ioctl_gem_alloc_nvkms_memory(&drm, params, &file) == -ENODEV);
    nv_rs_gem_free_object(&gem->base);
    assert(sgt_frees == 1 && drm.refs == 1);
    nv_rs_drm_postclose(&drm, &file);
    drm_dev_put(&drm);
    assert(!drm.dev_private && gpu.refs == 0 && kms_opens == 0);
}
#define GPU_ID 0x00014102U
int main(void)
{
    static const int errors[] = { -ETIMEDOUT, -ENOENT, -EOPNOTSUPP, -ENOMEM, -ENOSPC, -EBUSY };
    struct nv_rs_drm_device *d;

    /* A failed session or Core (-EIO): no render node only where the display is wanted. */
    open_rc = -EIO;
    modeset = true;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == -EIO && registered == 0 && gpu.refs == 0);
    modeset = false;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == 0 && registered == 1 && gpu.refs == 1);
    d = drm.dev_private;
    assert(d->kms_dev == NULL && d->pdev == &gpu && drm.parent == &gpu.dev && kms_opens == 0);
    use_without_kms(GPU_ID);
    registered = 0;
    /* A failure after that gives the PCI reference back. */
    alloc_rc = -ENOMEM;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == -ENOMEM && gpu.refs == 0 && registered == 0);
    alloc_rc = 0;
    /* No such PCI device, or a removed GPU: refused. */
    gpu_present = false;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == -EIO && registered == 0);
    gpu_present = true;
    /* The GPU is not function 0 of its slot. */
    gpu_fn = 1;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == 0 && registered == 1 && gpu.refs == 1 && audio.refs == 0);
    sgt_frees = 0;
    use_without_kms(GPU_ID);
    registered = 0;
    gpu_fn = 0;
    open_rc = -ENODEV;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == -ENODEV && registered == 0 && gpu.refs == 0);
    /* Every other error (boot timeout, no firmware file, old device still open) is like -EIO. */
    for (unsigned i = 0; i < sizeof(errors) / sizeof(errors[0]); i++) {
        open_rc = errors[i];
        modeset = true;
        assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == open_rc && registered == 0 && gpu.refs == 0);
        modeset = false;
        assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == 0 && registered == 1 && gpu.refs == 1);
        sgt_frees = 0;
        use_without_kms(GPU_ID);
        registered = 0;
    }
    /* An open that works is used in both modes. */
    open_rc = 0;
    for (int m = 0; m < 2; m++) {
        modeset = m;
        assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == 0 && registered == m + 1 && kms_opens == m + 1);
        d = drm.dev_private;
        assert(d->kms_dev == &kms && d->pdev == &gpu && gpu.refs == m + 1);
        drop(d);
    }
    /* A placeholder whose GPU binds later, but does not open: it makes way for the node without KMS. */
    modeset = false;
    gpu_bound = false;
    gpu.refs = kms_opens = registered = sgt_frees = 0;
    assert(nv_rs_drm_register_gpu(GPU_ID, &gpu) == 0 && registered == 1 && kms_opens == 1);
    d = drm.dev_private;
    assert(d->is_placeholder && d->kms_dev == &kms && gpu.refs == 1);
    gpu_bound = true;
    open_rc = -EIO;
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == 0 && registered == 2 && kms_opens == 0 && gpu.refs == 1);
    d = drm.dev_private;
    assert(listed == d && !d->is_placeholder && !d->kms_dev);
    assert(nv_rs_drm_register_gpu(GPU_ID, NULL) == 0 && registered == 2); /* a second probe changes nothing */
    use_without_kms(GPU_ID);
    return 0;
}
"""


def function(source: str, name: str) -> str:
    """The definition of `name`."""
    start = re.search(rf"^static [^;={{}}]*\b{name}\([^;{{}}]*\)\n{{", source, re.M)
    assert start, name
    return source[start.start():source.index("\n}\n", start.start()) + 3]


def up_to_guard(source: str, name: str, guard: str, label: str = "out_exit") -> str:
    """`name` up to its check `guard` and from `label` on. What is cut runs only when the check passes."""
    body = function(source, name)
    end = body.index("\n\t}\n", body.index(guard)) + 4
    out = body.index(f"\n{label}:\n")
    assert "nv_kms." not in body[:end] and end < out, name
    return body[:end] + "\n\tabort();" + body[out:]


NO_KMS = "if (!modeset || !nv_dev->kms_dev"


class RenderNodeWithoutKms(unittest.TestCase):
    def test_register_and_use(self):
        source = SOURCE.read_text()
        free_object = function(source, "nv_rs_gem_free_object")
        dmabuf = free_object.index("} else if (nv_gem->kind == NV_RS_GEM_DMABUF)")
        create = function(source, "nv_rs_gem_create_nvkms_ext")
        functions = [
            function(source, "nv_rs_kms_enter"),
            function(source, "nv_rs_kms_exit"),
            function(source, "nv_rs_drm_unplug_locked"),
            function(source, "nv_rs_drm_gpu_pci_dev"),
            function(source, "nv_rs_drm_register_gpu"),
            function(source, "nv_rs_drm_issuer_id"),
            *(function(source, f"nv_rs_drm_{n}") for n in (
                "clear_master_locked", "clear_master", "master_set", "master_drop")),
            function(source, "nv_rs_drm_open"),
            function(source, "nv_rs_drm_postclose"),
            function(source, "nv_rs_drm_release"),
            function(source, "nv_rs_drm_destroy_device"),
            function(source, "nv_rs_drm_get_modeset_dev"),
            function(source, "nv_rs_drm_send_hotplug"),
            *(function(source, f"nv_rs_drm_cb_{n}")
              for n in ("gpu_remove", "gpu_suspend", "gpu_resume", "hotplug", "vblank")),
            *(function(source, f"nv_rs_ioctl_{n}") for n in ("get_dev_info", "dmabuf_supported", "fence_supported")),
            # the rest of it needs a KMS device
            create[:create.index("\tmem = nv_kms.")] + "\t(void)size; (void)block_linear; (void)compressible;"
            " (void)flags; (void)is_fbdev_client; (void)mem; (void)fbdev_sgt; (void)ret;\n\tabort();\n"
            + create[create.index("out:\n"):],
            function(source, "nv_rs_dumb_create"),
            function(source, "nv_rs_gem_prime_import_sg_table"),
            # only the arm of an imported buffer
            free_object[:free_object.index("\tif (nv_gem->kind")] + "\tif (0) {\n\t"
            + free_object[dmabuf:free_object.index("} else if (nv_gem->kind == NV_RS_GEM_FENCE_CTX)")] + "}\n"
            + free_object[free_object.index("\n\tdrm_gem_object_release"):],
            *(up_to_guard(source, f"nv_rs_ioctl_{n}", NO_KMS) for n in (
                "gem_alloc_nvkms_memory", "gem_import_nvkms_memory", "prime_fence_ctx_create",
                "semsurf_fence_ctx_create", "get_crtc_crc32", "get_crtc_crc32_v2", "grant_permissions",
                "revoke_permissions")),
            *(up_to_guard(source, f"nv_rs_ioctl_{n}", "if (!modeset)") for n in ("get_dpy_for_conn", "get_conn_for_dpy")),
            up_to_guard(source, "nv_rs_ioctl_gem_export_nvkms_memory", "if (nv_gem->kind != NV_RS_GEM_NVKMS", "out"),
            up_to_guard(source, "nv_rs_ioctl_gem_export_dmabuf_memory", "!nv_dev->kms_dev ||", "out"),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = pathlib.Path(tmp, "t.c"), pathlib.Path(tmp, "t")
            src.write_text(HARNESS.replace("@FUNCTION@", "\n".join(functions)))
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-variable",
                            "-Wno-unused-but-set-variable", "-Wno-unused-parameter", "-Wno-unused-function",
                            "-fsanitize=address,undefined", "-o", exe, src], check=True)
            subprocess.run([exe], check=True)


if __name__ == "__main__":
    unittest.main()
