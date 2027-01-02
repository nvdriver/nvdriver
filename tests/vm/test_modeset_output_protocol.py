"""Verify the standalone modeset's link selection against mocked OR_GET_INFO replies."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import KMS_FAIL_NOOP_STUB, cc_cmd, run_probe
else:
    from cc_helper import KMS_FAIL_NOOP_STUB, cc_cmd, run_probe

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef uint8_t u8;
enum { NV_RS_KMS_CONN_DP=1, NV_RS_KMS_CONN_HDMI=2, NV_RS_KMS_CONN_EDP=3, NV_RS_KMS_CONN_DVI=4 };
#define NV_KMS_H_DISP_COMMON 1
#define NV0073_CMD_SPECIFIC_OR_GET_INFO 0x0073028bU
struct nv_rs_kms_device { u32 h_client, hdmi_changed; };
static u32 changed, on_enable;
#define atomic_read(v) (*(v))
static bool dp_ok = true;
static bool hdmi_ok = true;
static bool frl_ok = true;
static u32 trained_rate;
static u32 protocol, query_rc, dp_calls, hdmi_calls, frl_calls;
static u32 kms_rm_control(u32 client, u32 object, u32 cmd, u8 *p, u32 len) {
    u32 sor_type = 2;
    assert(client && object && cmd == NV0073_CMD_SPECIFIC_OR_GET_INFO && len == 56);
    memcpy(p + 0x0c, &sor_type, 4);
    memcpy(p + 0x10, &protocol, 4);
    return query_rc;
}
#define kms_train_dp_link_gsp(...) (dp_calls++, dp_ok)
#define kms_enable_hdmi_gsp(d, ...) ((d)->hdmi_changed |= on_enable, hdmi_calls++, hdmi_ok ? 0 : -EIO)
#define kms_train_hdmi_frl_gsp(d, id, rate) (trained_rate = (rate), frl_calls++, frl_ok)
'''
CASES = r'''
int main(void) {
    for (u32 port = NV_RS_KMS_CONN_DP; port <= NV_RS_KMS_CONN_EDP; port += 2) {
        const u32 wire[] = {1, 2, 5, 8, 9}; /* single/dual TMDS, then DP A and B */
        for (u32 i = 0; i < 5; i++) {
            protocol = wire[i]; dp_calls = hdmi_calls = frl_calls = 0;
            assert(setup_link(port, 0) == 0);
            assert(dp_calls == (i >= 3) && hdmi_calls == 0 && frl_calls == 0);
        }
    }
    /* The validator has already compared the clock to the actual sink.
     * Even with a TMDS route from OR_GET_INFO a selected FRL rate must train. */
    protocol = 1;
    const u32 rates[] = {0, 1, 2, 3, 4, 5, 6};
    for (u32 i = 0; i < sizeof(rates) / sizeof(rates[0]); i++) {
        dp_calls = hdmi_calls = frl_calls = 0;
        assert(setup_link(NV_RS_KMS_CONN_HDMI, rates[i]) == 0);
        assert(hdmi_calls == 1 && frl_calls == (rates[i] != 0) && dp_calls == 0);
        assert(!frl_calls || trained_rate == rates[i]);
    }
    hdmi_ok = false;
    dp_calls = hdmi_calls = frl_calls = 0;
    assert(setup_link(NV_RS_KMS_CONN_HDMI, 3) == -EIO);
    assert(hdmi_calls == 1 && frl_calls == 0 && dp_calls == 0);
    hdmi_ok = true;
    frl_ok = false;
    hdmi_calls = 0;
    assert(setup_link(NV_RS_KMS_CONN_HDMI, 3) == -EIO);
    assert(hdmi_calls == 1 && frl_calls == 1 && dp_calls == 0);
    frl_ok = true;

    /* A notification for this ID before enable or between enable and
     * training invalidates the sampled route. Other IDs do not. */
    hdmi_calls = frl_calls = 0;
    changed = 4;
    assert(setup_link(NV_RS_KMS_CONN_HDMI, 3) == -EBUSY);
    assert(!hdmi_calls && !frl_calls);
    changed = 0;
    on_enable = 4;
    assert(setup_link(NV_RS_KMS_CONN_HDMI, 3) == -EBUSY);
    assert(hdmi_calls == 1 && !frl_calls);
    on_enable = 2;
    assert(setup_link(NV_RS_KMS_CONN_HDMI, 3) == 0);
    assert(hdmi_calls == 2 && frl_calls == 1);
    on_enable = 0;
    assert(setup_link(NV_RS_KMS_CONN_DVI, 0) == 0 && dp_calls == 0);
    dp_ok = false;
    protocol = 8;
    assert(setup_link(NV_RS_KMS_CONN_DP, 0) == -EIO && dp_calls == 1);
    protocol = 1;
    assert(setup_link(NV_RS_KMS_CONN_DP, 0) == 0 && dp_calls == 1);
    dp_ok = true;
    dp_calls = 0;
    query_rc = 1;
    assert(setup_link(NV_RS_KMS_CONN_DP, 0) == 0 && dp_calls == 1);
}
'''


class OutputProtocolTests(unittest.TestCase):
    def test_selected_transport_controls_dp_training(self):
        source = SOURCE.read_text()
        def function(prefix):
            start = source.index(prefix)
            return source[start:source.index("\n}", start) + 2]
        defines = "\n".join(line for line in source.splitlines() if line.startswith("#define NVDISP_SOR_PROTO_"))
        # Mode validation also queries the SOR but does not train a link.
        commit = function("static int kms_hw_commit_head(")
        proto_stmt_start = commit.index("sor_proto = kms_query_or_protocol_gsp(")
        proto_stmt_end = commit.index(";\n", proto_stmt_start) + 2
        # The first HPD guard precedes quiesce. Keep it separate from the
        # protocol query and dispatch, which straddle stale DSC cleanup.
        guard_start = commit.rindex("if (commit->connector_type == NV_RS_KMS_CONN_HDMI &&", 0, proto_stmt_start)
        guard_end = commit.index(";\n", guard_start) + 2
        branch_start = commit.index("if (commit->connector_type == NV_RS_KMS_CONN_HDMI)", proto_stmt_end)
        branch_end = commit.index("if (link_rc == 0 && !adopted", branch_start)
        dispatch = r'''
static int setup_link(u32 port, u32 rate) {
    struct { u32 frl_rate; } hdmi = { rate };
    struct nv_rs_kms_device device = {1, changed}, *dev = &device;
    struct { u32 connector_type, dpy_id; } params = {port, 4}, *commit = &params;
    u32 sor_proto;
    int link_rc = 0;
    bool hdmi_aux_held = false;
    bool hdmi_enabled_by_commit = false;
    (void)hdmi_aux_held; (void)hdmi_enabled_by_commit;
'''
        dispatch += commit[guard_start:guard_end] + commit[proto_stmt_start:proto_stmt_end]
        dispatch += commit[branch_start:branch_end] + "return link_rc; }"
        parts = (MOCK, defines, KMS_FAIL_NOOP_STUB, function("static u32 kms_sor_protocol_for_conn("),
                 function("static u32 kms_query_or_protocol_gsp("),
                 function("static bool kms_hdmi_hpd_pending("), dispatch, CASES)
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", probe],
                           input="\n".join(parts), text=True, check=True)
            run_probe(probe, "modeset_output_protocol", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
