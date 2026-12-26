"""Host check of the lines for a GPC clock that a GV100 can't have or gets without its own curve: their text and the order of
the values."""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
MAIN = """
#include <stdio.h>
typedef unsigned int u32;
#define pr_info printf
%s
int main(void)
{
    nv_rs_p0_gpc_lowered_log(0x8100, 0, 1600000, 1600000, 1290000, 1530000, 1043750, 1492500);
    nv_rs_p0_gpc_lowered_log(0x8100, 0, 750000, 1530000, 1237500, 1290000, 900000, 1237500);
    nv_rs_p0_gpc_lowered_log(0x8100, 1, 1425000, 1425000, 1290000, 1425000, 1050000, 1530000);
    nv_rs_p0_gpc_lowered_log(0x8100, 2, 1425000, 1530000, 1290000, 1530000, 1050000, 1492500);
    nv_rs_p0_gpc_no_curve_log(0x8100, 0);
    nv_rs_p0_gpc_no_curve_log(0x8100, 1);
    nv_rs_p0_gpc_no_curve_log(0x8100, 2);
}
"""


class Gv100ClockLoweredLine(unittest.TestCase):
    def test_text(self):
        owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
        functions = "\n".join(re.search(rf"(?m)^void nv_rs_p0_gpc_{name}_log\([^{{]*\{{[\s\S]*?\n\}}", owner).group()
                              for name in ("lowered", "no_curve"))
        with tempfile.TemporaryDirectory() as tmp:
            build = ["cc", "-Wall", "-Wextra", "-Werror", "-x", "c", "-", "-o", f"{tmp}/line"]
            subprocess.run(build, input=MAIN % functions, text=True, check=True)
            out = subprocess.run([f"{tmp}/line"], check=True, timeout=5, capture_output=True, text=True).stdout
        line = "nvidia_rs: GV100 GPC clock lowered gpu=0x00008100: "
        every = ("nvidia_rs: GV100 GPC voltage gpu=0x00008100: the V/F curve of this card is not used, the voltage and the highest "
                 "clock are those of every card, "
                 "because ")
        nothing = "; without a requested clock this changes nothing"
        self.assertEqual(out.splitlines(), [
            line + "1600.0 MHz asked for, 1290.0 MHz used; this card needs more than the limit of 1043.75 mV for "
                   "1530.0 MHz, the highest clock within the limit is 1492.5 MHz",
            line + "750.0-1530.0 MHz asked for, 1237.5 MHz used; this card needs more than the limit of 900.00 mV for "
                   "1290.0 MHz, the highest clock within the limit is 1237.5 MHz",
            line + "1425.0 MHz asked for, 1290.0 MHz used; the driver can't raise the voltage, because the voltage "
                   "control of the PMU is not in use or has failed",
            line + "1425.0-1530.0 MHz asked for, 1290.0 MHz used; the PMU has not confirmed a higher voltage",
            every + "the driver got no speed fuse of this card from the PMU (not asked, no answer, blank or zero)" + nothing,
            every + "the speed fuse of this card is outside the range of its VBIOS" + nothing,
            every + "the driver found no voltage curve that it can use in the VBIOS of this card" + nothing])


class CardRailWiring(unittest.TestCase):
    """The rules are in `CardRequest`, which has tests that run. test_pmu_volt_rail_status.py runs the governor tick with
    some of them. This checks that each step of the kernel code asks them."""

    RUST = " ".join((ROOT / "src/nvidia/kernel/pmu_bringup.rs").read_text(encoding="utf-8").split())

    def test_each_step_asks_the_card(self):
        for step, code in {
            "start, after the voltage of every card and before the clock": "let volt_bounds = "
                "runtime_vbios_volt_bounds(io.parts); let req_gpc = if runtime_result.is_ok() { "
                "runtime_startup_card_rail( io, volt_bounds, (gpc_parameter, base_gpc), (req_gpc, "
                "startup_volt_uv), &mut p0_state, (&mut volt_raised, &mut live_volt_uv), ) } else { req_gpc }; "
                "let volt_pending = p0_state.pending_pmu_volt.is_some(); "
                "runtime_startup_fan_result(io, true, (&mut p0_state.touched, volt_pending), runtime_result); "
                "runtime_startup_drop_vbios(io); // Gate the initial boost above `boot_volt_cap`",
            "start, clock and need": "let (ndiv, card_uv) = field!(io, card_rail).startup(parameter, base, today, bounds);",
            "start, rail that was reached": "rail_supports_ndiv(volt_raised, live_volt_uv, start_gpc, "
                                            "card_volt_uv(io.parts, start_gpc));",
            "tick": "let CardTick { lock: gpc_lock, ndiv: raw_new_req_gpc, raise } = card_rail_tick( regs.pci_token(), "
                    "parts_ptr, gpc_range, vbios_vf, (tick_aux.applied_gpc_ndiv, tick_aux.live_volt_uv), "
                    "volt_ceiling_uv(override_uv, runtime_vbios_volt_bounds(parts_ptr).1), );",
            "tick, one read": "card.update(parameter, base, range, max_uv, applied)",
            "same clock": "if raise && (is_1hz_tick || lock_changed) && volt_raised && p0_state.pmu_volt_loaded { // "
                          "The retune of this tick raises the rail, also for the same clock. In a tick // without one the "
                          "power limit would only write the running clock again. p0_state.boost_dirty = true; }",
            "same clock, pace of the PMU requests": "tick.raise &= pacing.due(crate::clock::LinuxClock.monotonic_ns());",
            "retune": "card.retune_sets_rail( ndiv, (tick_aux.applied_gpc_ndiv, tick_aux.live_volt_uv), ) }) "
                      "{ let ok = runtime_pmu_volt_ensure_for_ndiv(",
            "idle rail drop that is tried again": "ndiv <= permitted_ndiv && card_volt_uv(parts_ptr, ndiv) <= idle_v",
            "power limit, up without an answer": "if !volt_up_ok && !p0_state.boost_dirty && "
                                                 "!transport_has_failed(parts_ptr) { // The clock that runs stays",
            "retune, PMU that takes no voltage": "if p0_state.pmu_volt_loaded { 0 } else { card_volt_uv(parts_ptr, "
                                                 "immediate_req_gpc) },",
            "rail of a clock": "let rail_uv = runtime_rail_uv_for_ndiv(bounds, override_uv, pending_pmu_volt, ndiv)?; "
                               "with_card_rail(parts_ptr, |card| card.raise_to_need(ndiv, rail_uv, bounds.1))",
            "raise": "let Some(dst_v) = card_rail_uv_for_ndiv( parts_ptr, (vbios_vmin, vbios_vmax), override_uv, "
                     "pending_pmu_volt.as_ref(), target_ndiv, ) else { return false;",
            "retune, down": "let rail_uv = card_rail_uv_for_ndiv( parts_ptr, (vbios_vmin, vbios_vmax), override_uv, "
                            "p0_state.pending_pmu_volt.as_ref(), gpc_step.applied, );",
            "wake": "wake_ndiv, card_volt_uv(parts_ptr, wake_ndiv), )",
            "idle above 555 MHz": "let card_uv = card_volt_uv(parts_ptr, capped_ndiv);",
            "idle above 555 MHz, floor": ".max(card_uv) .min(vbios_vmax);",
            "thermal guard": "volt_raised, tick_aux.live_volt_uv, card_volt_uv(parts_ptr, eff_max),",
            "power limit, up": "eff_pl_gpc, card_volt_uv(parts_ptr, eff_pl_gpc), )",
            "power limit, down": "card_rail_uv_for_ndiv( parts_ptr, (vbios_vmin, vbios_vmax), override_uv, "
                                 "p0_state.pending_pmu_volt.as_ref(), eff_pl_gpc, )",
            "power limit, time that the rail holds the clock": "rail_holds = !volt_up_ok; if rail_holds && "
                "card_volt_uv(parts_ptr, eff_pl_gpc) != 0 { tick_aux.power_cap_gov.rail_holds_the_clock(); }",
            "late drop": "card.may_drop_to(drop_v, live_gpc, base_volt_floor) }); if !may_drop ||",
            "curve of the card, with the fuse of the PMU": "let request = field!(io, card_rail); let known = field!(io, "
                "pmu_vbios).as_ref().and_then(|cap| { let vb = cap.tables()?; let answered = ask && *field!(io, "
                "replies_clean) && pmu_ask_vfe_vars(io, gpu_id, &vb); request.read_card(&vb, |index| {",
            "fixed voltage, no automatic one, or no known tables": "let no_curve = (auto_volt_enabled && override_uv == "
                "0).then_some(NoCurve::Tables); if no_curve.is_none() || vbios_vf.is_none() { field!(io, "
                "card_rail).forget_card(no_curve); }",
            "report, no curve": "if let Some(reason) = with_card_rail(parts_ptr, CardRequest::take_no_curve) {",
            "limit of a fixed voltage within that of the board, else that": "fn volt_ceiling_uv(override_uv: u32, "
                "vbios_vmax: u32) -> u32 { if override_uv != 0 { "
                "pmu_volt::clamp_safe_volt_uv(override_uv).min(vbios_vmax) } else { vbios_vmax } }",
            "report, only of a clock that runs, after every step": "if clock_active && raw_new_req_gpc != 0 && "
                "!p0_state.boost_dirty && let Some(st) = &p0_state.restore { let vmax = "
                "volt_ceiling_uv(override_uv, runtime_vbios_volt_bounds(parts_ptr).1); let control = (p0_state.pmu_volt_loaded, volt_raised); "
                "// Also a cap that waits at idle, which is no clock reason (SD-186). let limits = "
                "tick_aux.power_cap_gov.clock_limits(new_gpc, power_cap, thermal_cap); "
                "let limited = limits != 0 && !rail_holds; let ndiv = st.cur_gpc_ndiv; "
                "log_card_lowered(regs.pci_token(), parts_ptr, ndiv, control, limited, vmax); }",
            "report, state of the voltage control": "volt_pacing.has_failed() }; let rail = "
                "RailControl::new(control.0, control.1, failed);",
            "report, line of the start": "if gpc_step.report_clamp { field!(io, card_rail).boot_cap_was_reported(); "
                                         "log_p0_gpc_clamp(",
            "report, line of the boot-voltage cap": "if !(volt_raised && p0_state.pmu_volt_loaded) { "
                "with_card_rail(parts_ptr, CardRequest::boot_cap_was_reported); } log_p0_gpc_clamp(",
            "report, order of the values": "nv_rs_p0_gpc_lowered_log(gpu_id, lowered.reason as u32, asked_min, "
                                           "asked_max, used, needed, limit_uv, highest)",
            "report, declaration": "fn nv_rs_p0_gpc_lowered_log( gpu_id: u32, reason: u32, asked_min_khz: u32, "
                                   "asked_max_khz: u32, used_khz: u32, needed_khz: u32, limit_uv: u32, "
                                   "highest_khz: u32, );",
        }.items():
            with self.subTest(step):
                self.assertEqual(self.RUST.count(code), 1)

    def test_the_report_comes_after_the_last_step_of_the_tick(self):
        last_step = self.RUST.index("} else if let Some(drop_v) = tick_aux.pending_volt_drop_uv {")
        report = self.RUST.index("log_card_lowered(regs.pci_token(),")
        self.assertLess(last_step, report)
        self.assertLess(report, self.RUST.index("crate::rmapi_node::update_live_telemetry( regs.pci_token(),"))
        self.assertNotIn("boost_gv100_p0_capped(", self.RUST[report:])

    def test_the_parameter_is_read_once_at_the_start_and_once_in_a_tick(self):
        self.assertEqual(self.RUST.count("= requested_v100_p0_gpc_ndiv("), 2)
        self.assertEqual(self.RUST.count("requested_v100_p0_gpc_ndiv("), 3)


if __name__ == "__main__":
    unittest.main()
