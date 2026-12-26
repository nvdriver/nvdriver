"""Exercise the DRM detect callback against independently changing KMS snapshots."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
else:
    from cc_helper import cc_cmd, run_probe


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
typedef unsigned int u32;
enum drm_connector_status { connector_status_connected, connector_status_disconnected };
struct nv_rs_kms_connector_info { u32 dpy_id, connected, sor_index, type; unsigned char is_virtual; };
struct nv_rs_drm_device { void *kms_dev; };
struct drm_connector { struct nv_rs_drm_device *dev; };
struct nv_rs_drm_connector { struct drm_connector base; struct nv_rs_kms_connector_info info; };
#define to_nv_conn(c) ((struct nv_rs_drm_connector *)(c))
#define to_nv_drm_dev(d) (d)
#define kcalloc(n, s, flags) calloc(n, s)
#define kfree free
#define NV_RS_KMS_MAX_CONNECTORS 2
static struct nv_rs_kms_connector_info listed[NV_RS_KMS_MAX_CONNECTORS];
static u32 count, calls;
static int query_error;
static int query(void *dev, struct nv_rs_kms_connector_info *out, u32 capacity, u32 *n) {
    assert(dev && count <= capacity);
    calls++;
    memcpy(out, listed, count * sizeof(*out));
    *n = count;
    return query_error;
}
static const struct { __typeof__(&query) query_connectors; } nv_kms = { query };
struct nv_rs_kms_device;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *d, int *idx) { *idx = 0; return d->kms_dev; }
static void nv_rs_kms_exit(int idx) { (void)idx; }
'''
CASES = r'''
int main(void) {
    struct nv_rs_drm_device dev = { .kms_dev = &dev };
    struct nv_rs_drm_connector conn = { .base.dev = &dev, .info = {8, 1, 0, 3} };
    listed[0] = (struct nv_rs_kms_connector_info){4, 1, 1, 2};
    count = 1;
    assert(nv_rs_conn_detect(&conn.base, false) == connector_status_connected && calls == 0);
    query_error = -1;
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    query_error = 0;
    count = NV_RS_KMS_MAX_CONNECTORS; /* A full snapshot can omit further displays. */
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    count = 1;
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_disconnected);
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 5};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.sor_index == 3 && conn.info.type == 5);
    count = 0;
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_disconnected);
    /* A virtual fallback record retired by a physical display on another dpy loses its mark,
     * so it no longer makes the device virtual-only, also when the snapshot is full. A snapshot
     * of fallbacks keeps it. */
    struct nv_rs_drm_connector virt = { .base.dev = &dev, .info = {1, 1, 0, 2, 1} };
    count = NV_RS_KMS_MAX_CONNECTORS;
    listed[0] = (struct nv_rs_kms_connector_info){2, 1, 1, 2, 1};
    listed[1] = (struct nv_rs_kms_connector_info){1, 1, 0, 2, 1};
    assert(nv_rs_conn_detect(&virt.base, true) == connector_status_connected && virt.info.is_virtual == 1);
    listed[0] = (struct nv_rs_kms_connector_info){4, 1, 1, 3, 0};
    listed[1] = (struct nv_rs_kms_connector_info){8, 1, 2, 3, 0};
    assert(nv_rs_conn_detect(&virt.base, true) == connector_status_disconnected && virt.info.is_virtual == 0);
    virt.info.is_virtual = virt.info.connected = 1;
    count = 1;
    assert(nv_rs_conn_detect(&virt.base, true) == connector_status_disconnected && virt.info.is_virtual == 0);
    /* A failed query keeps the last state; a removed GPU (-ENODEV) has nothing connected. */
    struct nv_rs_drm_connector gone = { .base.dev = &dev, .info = {4, 1, 1, 3, 0} };
    query_error = -5;
    assert(nv_rs_conn_detect(&gone.base, true) == connector_status_connected);
    query_error = -ENODEV;
    assert(nv_rs_conn_detect(&gone.base, true) == connector_status_disconnected);
}
'''


class ConnectorReprobeTests(unittest.TestCase):
    def test_detect_reflects_completed_snapshots(self):
        source = SOURCE.read_text()
        start = source.index("static enum drm_connector_status nv_rs_conn_detect_kms(")
        wrapper = source.index("static enum drm_connector_status nv_rs_conn_detect(", start)
        callback = source[start:source.index("\n}", wrapper) + 2]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join((MOCK, callback, CASES)), text=True, check=True)
            run_probe(probe, "drm_connector_reprobe", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
