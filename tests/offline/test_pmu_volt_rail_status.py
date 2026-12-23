"""Exercise verbatim GV100 VOLT_RAIL status and load callers with scripted IO."""

from pathlib import Path
import unittest

if __package__:
    from ._pmu_bringup_harness import run_pmu_bringup_test
else:
    from _pmu_bringup_harness import run_pmu_bringup_test

FUNCTIONS = [
    "pmu_log_halt_icd",
    "pmu_handle_halted_cpuctl",
    "pmu_handle_if_halted",
    "pmu_stage_volt_group",
    "pmu_encode_rpc_status",
    "pmu_exec_boardobjgrp_rpc",
    "pmu_exec_unit_grp_rpc",
    "pmu_exec_volt_grp_rpc",
    "runtime_pmu_therm_load",
    "runtime_pmu_volt_rail_status",
    "runtime_pmu_volt_get_live_uv",
    "runtime_pmu_volt_step_live",
    "runtime_pmu_volt_ask",
    "runtime_pmu_volt_load",
    "runtime_pmu_volt_init_and_scale",
    "runtime_pmu_volt_restore_to",
]


class VoltRailStatusCallerTests(unittest.TestCase):
    def test_volt_rail_status_callers(self):
        run_pmu_bringup_test(
            Path(__file__).with_suffix(".rs"),
            FUNCTIONS,
            stem="volt_rail_status",
        )


if __name__ == "__main__":
    unittest.main()
