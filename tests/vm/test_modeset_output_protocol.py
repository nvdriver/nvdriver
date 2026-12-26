"""Verify the standalone modeset's link selection against mocked OR_GET_INFO replies."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
else:
    from cc_helper import cc_cmd, run_probe

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
MOCK = r'''
#include <assert.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef uint8_t u8;
enum { NV_RS_KMS_CONN_DP=1, NV_RS_KMS_CONN_HDMI=2, NV_RS_KMS_CONN_EDP=3, NV_RS_KMS_CONN_DVI=4 };
#define NV_KMS_H_DISP_COMMON 1
#define NV0073_CMD_SPECIFIC_OR_GET_INFO 0x0073028bU
struct nv_rs_kms_device { u32 h_client; };
static bool dp_ok = true;
static u32 protocol, query_rc, dp_calls, hdmi_calls, frl_calls, query_calls;
static u32 rm_dither_type = 1, rm_dither_algo = 4;
static u32 kms_rm_control(u32 client, u32 object, u32 cmd, u8 *p, u32 len) {
    u32 sor_type = 2;
    assert(client && object && cmd == NV0073_CMD_SPECIFIC_OR_GET_INFO && len == 56);
    query_calls++;
    if (query_rc)
        return query_rc;
    memcpy(p + 0x0c, &sor_type, 4);
    memcpy(p + 0x10, &protocol, 4);
    memcpy(p + 0x14, &rm_dither_type, 4);
    memcpy(p + 0x18, &rm_dither_algo, 4);
    return 0;
}
#define kms_train_dp_link_gsp(...) (dp_calls++, dp_ok)
#define kms_enable_hdmi_gsp(...) ((void)hdmi_calls++)
#define kms_train_hdmi_frl_gsp(...) (frl_calls++, true)
'''
CASES = r'''
int main(void) {
    for (u32 port = NV_RS_KMS_CONN_DP; port <= NV_RS_KMS_CONN_EDP; port += 2) {
        const u32 wire[] = {1, 2, 5, 8, 9}; /* single/dual TMDS, then DP A and B */
        for (u32 i = 0; i < 5; i++) {
            protocol = wire[i]; dp_calls = hdmi_calls = frl_calls = 0;
            assert(setup_link(port, 148500000));
            assert(dp_calls == (i >= 3) && hdmi_calls == 0 && frl_calls == 0);
        }
    }
    const struct { u64 tmds_hz; u32 frl; } hdmi[] = {
        {148500000, 0}, {600000000, 0}, {600000001, 1}, {800000000, 1},
    };
    protocol = 1;
    for (u32 i = 0; i < sizeof(hdmi) / sizeof(hdmi[0]); i++) {
        dp_calls = hdmi_calls = frl_calls = query_calls = 0;
        assert(setup_link(NV_RS_KMS_CONN_HDMI, hdmi[i].tmds_hz));
        assert(hdmi_calls == 1 && frl_calls == hdmi[i].frl && dp_calls == 0);
        /* FRL is still chosen from the clock, but the OR is queried first for its dither. */
        assert(query_calls == 1 && last_dither_type == 1 && last_dither_algo == 4);
    }
    assert(setup_link(NV_RS_KMS_CONN_DVI, 148500000) && dp_calls == 0);
    dp_ok = false;
    protocol = 8;
    assert(!setup_link(NV_RS_KMS_CONN_DP, 148500000) && dp_calls == 1);
    protocol = 1;
    assert(setup_link(NV_RS_KMS_CONN_DP, 148500000) && dp_calls == 1);
    dp_ok = true;
    dp_calls = 0;
    query_rc = 1;
    assert(setup_link(NV_RS_KMS_CONN_DP, 148500000) && dp_calls == 1);
    /* A failed query reports stock's fallback: DITHER_TYPE_OFF, DITHER_ALGO_UNKNOWN. */
    assert(last_dither_type == 3 && last_dither_algo == 0xffffffffU);
    frl_calls = 0;
    assert(setup_link(NV_RS_KMS_CONN_HDMI, 600000001) && frl_calls == 1 && last_dither_type == 3);
}
'''


class OutputProtocolTests(unittest.TestCase):
    def test_selected_transport_controls_dp_training(self):
        source = SOURCE.read_text()
        def function(prefix):
            start = source.index(prefix)
            return source[start:source.index("\n}", start) + 2]
        defines = "\n".join(line for line in source.splitlines()
                            if line.startswith(("#define NVDISP_SOR_PROTO_", "#define NV0073_OR_DITHER_")))
        defines += "\nstatic u32 last_dither_type, last_dither_algo;"
        # Mode validation also queries the SOR but does not train a link.
        commit = function("static int kms_hw_commit_head(")
        start = commit.index("sor_proto = kms_query_or_protocol_gsp(")
        end = commit.index("if (!link_ok)", start)
        dispatch = r'''
static bool setup_link(u32 port, u64 tmds_hz) {
    struct nv_rs_kms_device device = {1}, *dev = &device;
    struct { u32 connector_type, dpy_id; } params = {port, 4}, *commit = &params;
    u32 sor_proto;
    u32 dither_type, dither_algo;
    bool link_ok = true;
''' + commit[start:end] + "last_dither_type = dither_type; last_dither_algo = dither_algo; return link_ok; }"
        parts = (MOCK, defines, function("static u32 kms_sor_protocol_for_conn("),
                 function("static u32 kms_query_or_protocol_gsp("), dispatch, CASES)
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join(parts), text=True, check=True)
            run_probe(probe, "modeset_output_protocol", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
