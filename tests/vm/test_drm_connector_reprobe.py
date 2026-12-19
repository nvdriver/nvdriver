"""Exercise the DRM detect callback against independently changing KMS snapshots."""

from pathlib import Path
import subprocess
import tempfile
import unittest


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MOCK = r'''
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
#define NV_RS_KMS_DP_MSA_FALSE   0U
#define NV_RS_KMS_DP_MSA_TRUE    1U
#define NV_RS_KMS_DP_MSA_UNKNOWN 2U
enum drm_connector_status { connector_status_connected, connector_status_disconnected };
struct nv_rs_kms_connector_info { u32 dpy_id, connected, sor_index, type; u8 dp_msa_timing_par_ignored; };
struct nv_rs_drm_device { void *kms_dev; };
struct drm_connector { struct nv_rs_drm_device *dev; int vrr_prop; };
struct nv_rs_drm_connector {
    struct drm_connector base;
    struct nv_rs_kms_connector_info info;
    bool vrr_prop_attached;
    bool vrr_capable;
    u16 vrr_min_hz;
    u16 vrr_max_hz;
    bool dp_msa_last_read_unknown;
    bool edid_identity_valid;
    u8 edid_identity[10];
};
#define to_nv_conn(c) ((struct nv_rs_drm_connector *)(c))
#define to_nv_drm_dev(d) (d)
#define kcalloc(n, s, flags) calloc(n, s)
#define kfree free
#define drm_connector_set_vrr_capable_property(c, cap) ((c)->vrr_prop = (cap) ? 1 : 0)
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
static void nv_rs_conn_update_vrr_capable(struct nv_rs_drm_connector *nv_conn,
                                          const u8 *edid_buf, u32 edid_len) {
    (void)edid_buf; (void)edid_len;
    nv_conn->vrr_capable = false;
    nv_conn->vrr_min_hz = 0;
    nv_conn->vrr_max_hz = 0;
    if (nv_conn->vrr_prop_attached)
        drm_connector_set_vrr_capable_property(&nv_conn->base, false);
}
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
    conn.vrr_prop_attached = true;
    conn.vrr_capable = true;
    conn.base.vrr_prop = 1;
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_disconnected);
    assert(!conn.vrr_capable && conn.base.vrr_prop == 0);
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 5, NV_RS_KMS_DP_MSA_TRUE};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.sor_index == 3 && conn.info.type == 5 &&
           conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE &&
           !conn.dp_msa_last_read_unknown);

    /* Transient DPCD read failure (UNKNOWN) on same connected sink preserves confirmed 1. */
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 5, NV_RS_KMS_DP_MSA_UNKNOWN};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE &&
           conn.dp_msa_last_read_unknown);

    /* Confirmed zero clears dp_msa_timing_par_ignored and clears unknown flag. */
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 5, NV_RS_KMS_DP_MSA_FALSE};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_FALSE &&
           !conn.dp_msa_last_read_unknown);

    /* Re-confirm 1, then change connector type with UNKNOWN -> must NOT inherit old 1. */
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 5, NV_RS_KMS_DP_MSA_TRUE};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_TRUE);
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 1, NV_RS_KMS_DP_MSA_UNKNOWN};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN &&
           conn.dp_msa_last_read_unknown);

    /* Disconnect clears dp_msa_timing_par_ignored and unknown flag; reconnect with UNKNOWN stays UNKNOWN. */
    count = 0;
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_disconnected);
    assert(conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_FALSE &&
           !conn.dp_msa_last_read_unknown);
    count = 1;
    listed[0] = (struct nv_rs_kms_connector_info){8, 1, 3, 1, NV_RS_KMS_DP_MSA_UNKNOWN};
    assert(nv_rs_conn_detect(&conn.base, true) == connector_status_connected);
    assert(conn.info.dp_msa_timing_par_ignored == NV_RS_KMS_DP_MSA_UNKNOWN &&
           conn.dp_msa_last_read_unknown);
}
'''


class ConnectorReprobeTests(unittest.TestCase):
    def test_detect_reflects_completed_snapshots(self):
        source = SOURCE.read_text()
        start = source.index("static enum drm_connector_status nv_rs_conn_detect(")
        callback = source[start:source.index("\n}", start) + 2]
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join((MOCK, callback, CASES)), text=True, check=True)
            subprocess.run([probe], cwd=tmp, check=True)
