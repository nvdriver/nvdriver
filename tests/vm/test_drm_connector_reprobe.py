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
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
typedef unsigned int u32;
typedef unsigned long long u64;
#define NSEC_PER_SEC 1000000000L
#define NV_RS_KMS_MAX_CONNECTORS 2
enum drm_connector_status { connector_status_connected, connector_status_disconnected };
struct nv_rs_kms_connector_info { u32 dpy_id, connected, sor_index, type; };
struct nv_rs_drm_caps { u32 disp_class; };
struct nv_rs_drm_device;
struct drm_connector { struct nv_rs_drm_device *dev; };
struct nv_rs_drm_connector { struct drm_connector base; struct nv_rs_kms_connector_info info; };
struct nv_rs_drm_device {
    void *kms_dev;
    struct nv_rs_drm_caps caps;
    u32 num_connectors;
    struct nv_rs_drm_connector connectors[NV_RS_KMS_MAX_CONNECTORS];
    u64 conns_read_ns;
};
#define to_nv_conn(c) ((struct nv_rs_drm_connector *)(c))
#define to_nv_drm_dev(d) (d)
#define kcalloc(n, s, flags) calloc(n, s)
#define kfree free
static u64 now = 5 * NSEC_PER_SEC;
static u64 ktime_get_ns(void) { return now; }
static bool unplugged;
static bool drm_dev_is_unplugged(struct nv_rs_drm_device *dev) { assert(dev); return unplugged; }
static struct nv_rs_kms_connector_info listed[NV_RS_KMS_MAX_CONNECTORS];
static u32 count, calls;
static int query_error;
static bool asked_cached;
static int query(void *dev, struct nv_rs_kms_connector_info *out, u32 capacity, bool cached, u32 *n) {
    assert(dev && count <= capacity);
    calls++;
    asked_cached = cached;
    memcpy(out, listed, count * sizeof(*out));
    *n = count;
    return query_error;
}
static const struct { __typeof__(&query) query_connectors; } nv_kms = { query };
struct nv_rs_kms_device;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *d, int *idx) { *idx = 0; return d ? d->kms_dev : NULL; }
static void nv_rs_kms_exit(int idx) { (void)idx; }
'''
CASES = r'''
int main(void) {
    struct nv_rs_drm_device dev = {
        .kms_dev = &dev, .num_connectors = 2,
        .connectors = {{ .base.dev = &dev, .info = {8, 1, 0, 3} }, { .base.dev = &dev, .info = {4, 0, 0, 2} }},
    };
    struct nv_rs_drm_connector *conn = &dev.connectors[0], *other = &dev.connectors[1];
    listed[0] = (struct nv_rs_kms_connector_info){4, 1, 1, 2};
    count = 1;
    assert(nv_rs_conn_detect(&conn->base, false) == connector_status_connected && calls == 0);
    query_error = -1;
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_connected);
    query_error = 0;
    count = NV_RS_KMS_MAX_CONNECTORS; /* A full snapshot can omit further displays. */
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_connected);
    count = 1;
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_disconnected);
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 5};
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_connected);
    assert(conn->info.sor_index == 3 && conn->info.type == 5);
    count = 0;
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_disconnected);

    assert(!asked_cached);

    /* EVO has no hotplug interrupt: DRM polls, one connector after the other. The first one asks for the round. */
    dev.caps.disp_class = 0x987d;
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 2, 3};
    listed[1] = (struct nv_rs_kms_connector_info){4, 1, 1, 2};
    count = 2;
    calls = 0;
    now += 10 * NSEC_PER_SEC;
    assert(nv_rs_conn_detect(&conn->base, false) == connector_status_connected && calls == 1 && asked_cached);
    assert(conn->info.sor_index == 2);
    count = 0; /* a change within the round is found by the next one */
    assert(nv_rs_conn_detect(&other->base, false) == connector_status_connected && calls == 1);
    assert(other->info.sor_index == 1);
    now += 10 * NSEC_PER_SEC;
    assert(nv_rs_conn_detect(&conn->base, false) == connector_status_disconnected && calls == 2);
    assert(nv_rs_conn_detect(&other->base, false) == connector_status_disconnected && calls == 2);

    /* A forced detect asks in any case, and for a look. */
    listed[0] = (struct nv_rs_kms_connector_info){4, 1, 1, 2};
    count = 1;
    assert(nv_rs_conn_detect(&other->base, true) == connector_status_connected && calls == 3 && !asked_cached);

    /* A failed query leaves the state, and the next detect asks again. */
    count = 0;
    query_error = -1;
    now += 10 * NSEC_PER_SEC;
    assert(nv_rs_conn_detect(&other->base, false) == connector_status_connected && calls == 4);
    query_error = 0;
    assert(nv_rs_conn_detect(&other->base, false) == connector_status_disconnected && calls == 5);
    calls = 2;

    /* An unplugged or torn-down device reports the last state without querying KMS. */
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 0, 3};
    count = 1;
    unplugged = true;
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_disconnected && calls == 2);
    unplugged = false;
    conn->base.dev = NULL;
    assert(nv_rs_conn_detect(&conn->base, true) == connector_status_disconnected && calls == 2);
    conn->base.dev = &dev;
    now += 10 * NSEC_PER_SEC;
    assert(nv_rs_conn_detect(&conn->base, false) == connector_status_connected && calls == 3);
}
'''


class ConnectorReprobeTests(unittest.TestCase):
    def test_detect_reflects_completed_snapshots(self):
        """Non-EVO probes on force only; EVO asks once for every poll round."""
        source = SOURCE.read_text()
        start = source.index("static void nv_rs_conns_store(")
        wrapper = source.index("static enum drm_connector_status nv_rs_conn_detect(", start)
        callback = source[start:source.index("\n}", wrapper) + 2]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join((MOCK, callback, CASES)), text=True, check=True)
            run_probe(probe, "drm_connector_reprobe", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
