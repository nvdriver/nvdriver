#!/usr/bin/env python3
"""Offline unit tests for tools/vm/vfio_parity_diff.py."""
from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/vm"))

import vfio_parity_diff as vdiff  # noqa: E402


SAMPLE_SMI_XML = """<?xml version="1.0" ?>
<!DOCTYPE nvidia_smi_log SYSTEM "nvsmi_device_v12.dtd">
<nvidia_smi_log>
  <timestamp>Sun Dec 6 18:00:00 2026</timestamp>
  <driver_version>{driver_version}</driver_version>
  <cuda_version>12.9</cuda_version>
  <attached_gpus>1</attached_gpus>
  <gpu id="00000000:01:00.0">
    <product_name>NVIDIA GeForce RTX 4060 Laptop GPU</product_name>
    <vbios_version>95.07.31.00.85</vbios_version>
    <fb_memory_usage>
      <total>8188 MiB</total>
      <reserved>{reserved}</reserved>
      <used>12 MiB</used>
      <free>8000 MiB</free>
    </fb_memory_usage>
    <temperature>
      <gpu_temp>{temp}</gpu_temp>
    </temperature>
    <gpu_power_readings>
      <power_draw>{power}</power_draw>
      <current_power_limit>115.00 W</current_power_limit>
    </gpu_power_readings>
  </gpu>
</nvidia_smi_log>
"""


class VfioParityDiffTests(unittest.TestCase):
    def test_compare_artifacts_ignores_volatile_fields_and_passes(self) -> None:
        stock_log = "\n".join([
            "PASS nvml_identity RTX 4060",
            "PASS cuda_vec_add ok",
            vdiff.SMI_XML_START,
            SAMPLE_SMI_XML.format(driver_version="580.178.04", reserved="260 MiB", temp="41 C", power="12.50 W"),
            vdiff.SMI_XML_END,
            vdiff.HWMON_START,
            "nvidia:temp1_input=41000",
            "nvidia:power1_average=12500000",
            vdiff.HWMON_END,
        ])
        rust_log = "\n".join([
            "ga10x: GSP-RM up: ms after booter-load, result 2a 0 0 0",
            "PASS nvml_identity RTX 4060",
            "PASS cuda_vec_add ok",
            vdiff.SMI_XML_START,
            SAMPLE_SMI_XML.format(driver_version="580.178.04-rust", reserved="240 MiB", temp="44 C", power="11.20 W"),
            vdiff.SMI_XML_END,
            vdiff.HWMON_START,
            "nvdriver:temp1_input=44000",
            "nvdriver:power1_average=11200000",
            "nvdriver:gpc_clock_mhz=210",
            vdiff.HWMON_END,
        ])
        res = vdiff.compare_artifacts(
            {"passed": True, "elapsed_ms": 4200.0, "clean_unload": True},
            stock_log,
            {"passed": True, "elapsed_ms": 4050.0, "clean_unload": True},
            rust_log,
        )
        self.assertTrue(res["passed"])
        self.assertEqual(res["strict_diffs"], [])
        self.assertEqual(res["check_regressions"], [])
        self.assertEqual(res["rust"]["metrics"]["gsp_init_ms"], 42)
        self.assertEqual(res["perf_delta"]["elapsed_ms_diff"], -150.0)
        self.assertEqual(res["perf_delta"]["reserved_vram_mib_diff"], -20.0)
        self.assertEqual(res["hwmon_diff"]["extra_in_rust"], ["gpc_clock_mhz"])

    def test_compare_artifacts_fails_on_strict_smi_mismatch_or_check_regression(self) -> None:
        stock_log = "\n".join([
            "PASS cuda_graph ok",
            vdiff.SMI_XML_START,
            SAMPLE_SMI_XML.format(driver_version="580.178.04", reserved="260 MiB", temp="41 C", power="12.50 W"),
            vdiff.SMI_XML_END,
        ])
        rust_log = "\n".join([
            "FAIL cuda_graph error 700",
            vdiff.SMI_XML_START,
            SAMPLE_SMI_XML.format(driver_version="580.178.04", reserved="260 MiB", temp="41 C", power="12.50 W").replace(
                "115.00 W", "300.00 W"
            ),
            vdiff.SMI_XML_END,
        ])
        res = vdiff.compare_artifacts(
            {"passed": True, "elapsed_ms": 1000.0, "clean_unload": True},
            stock_log,
            {"passed": True, "elapsed_ms": 1000.0, "clean_unload": True},
            rust_log,
        )
        self.assertFalse(res["passed"])
        self.assertEqual(len(res["check_regressions"]), 1)
        self.assertEqual(res["check_regressions"][0]["check"], "cuda_graph")
        self.assertTrue(any("current_power_limit" in d["field"] for d in res["strict_diffs"]))

    def test_compare_only_cli_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            s_log = p / "s.log"
            r_log = p / "r.log"
            s_rep = p / "s.json"
            r_rep = p / "r.json"
            out = p / "diff.json"
            s_log.write_text(
                "PASS smoke ok\n"
                + _smi_block("1530 MHz")
                + f"{vdiff.HWMON_START}\nnvidia:power1_average=12500000\nnvidia:temp1_input=41000\n{vdiff.HWMON_END}\n"
            )
            r_log.write_text(
                "PASS smoke ok\n"
                + _smi_block("1380 MHz")
                + f"{vdiff.HWMON_START}\nnvdriver:power1_average=11200000\nnvdriver:temp1_input=41000\n{vdiff.HWMON_END}\n"
            )
            s_rep.write_text(json.dumps({"passed": True, "elapsed_ms": 100.0, "bdfs": ["0000:65:00.0"], "log": str(s_log)}))
            r_rep.write_text(json.dumps({"passed": True, "elapsed_ms": 90.0, "bdfs": ["0000:65:00.0"], "log": str(r_log)}))
            rc = vdiff.main([
                "--compare-only",
                "--stock-report", str(s_rep),
                "--rust-report", str(r_rep),
                "-o", str(out),
            ])
            self.assertEqual(rc, 0)
            rep = json.loads(out.read_text())
            self.assertTrue(rep["passed"])
            self.assertEqual(rep["bdfs"], ["0000:65:00.0"])
            self.assertEqual(
                rep["hwmon_diff"]["value_diffs"],
                [{"channel": "power1_average", "stock": "12500000", "rust": "11200000"}],
            )

    def test_multi_gpu_hwmon_preserves_identity(self) -> None:
        s_log = (
            "PASS smoke ok\n" + _smi_block("1530 MHz")
            + f"{vdiff.HWMON_START}\n"
            + "nvidia@0000:00:04.0:power1_average=12500000\n"
            + "nvidia@0000:00:05.0:power1_average=14000000\n"
            + f"{vdiff.HWMON_END}\n"
        )
        r_log = (
            "PASS smoke ok\n" + _smi_block("1530 MHz")
            + f"{vdiff.HWMON_START}\n"
            + "nvdriver@0000:00:04.0:power1_average=11200000\n"
            + "nvdriver@0000:00:05.0:power1_average=14000000\n"
            + f"{vdiff.HWMON_END}\n"
        )
        ok = {"passed": True, "elapsed_ms": 100.0}
        res = vdiff.compare_artifacts(ok, s_log, ok, r_log)
        self.assertTrue(res["passed"])
        self.assertEqual(
            res["hwmon_diff"]["value_diffs"],
            [{"channel": "0000:00:04.0/power1_average", "stock": "12500000", "rust": "11200000"}],
        )

    def test_partial_multi_gpu_hwmon_keeps_consistent_keys(self) -> None:
        s_log = (
            "PASS smoke ok\n" + _smi_block("1530 MHz")
            + f"{vdiff.HWMON_START}\n"
            + "nvidia@0000:00:04.0:power1_average=12500000\n"
            + "nvidia@0000:00:05.0:power1_average=14000000\n"
            + f"{vdiff.HWMON_END}\n"
        )
        r_log = (
            "PASS smoke ok\n" + _smi_block("1530 MHz")
            + f"{vdiff.HWMON_START}\n"
            + "nvdriver@0000:00:04.0:power1_average=11200000\n"
            + f"{vdiff.HWMON_END}\n"
        )
        ok = {"passed": True, "elapsed_ms": 100.0}
        res = vdiff.compare_artifacts(ok, s_log, ok, r_log)
        self.assertEqual(
            res["hwmon_diff"]["value_diffs"],
            [{"channel": "0000:00:04.0/power1_average", "stock": "12500000", "rust": "11200000"}],
        )
        self.assertEqual(res["hwmon_diff"]["missing_in_rust"], ["0000:00:05.0/power1_average"])
        self.assertEqual(res["hwmon_diff"]["extra_in_rust"], [])

        # When Rust emits no hwmon block at all, stock multi-GPU keys remain distinct.
        r_empty = "PASS smoke ok\n" + _smi_block("1530 MHz")
        res_empty = vdiff.compare_artifacts(ok, s_log, ok, r_empty)
        self.assertEqual(
            res_empty["hwmon_diff"]["missing_in_rust"],
            ["0000:00:04.0/power1_average", "0000:00:05.0/power1_average"],
        )

    def test_missing_smi_output_fails(self) -> None:
        ok = {"passed": True, "elapsed_ms": 100.0}
        for log in ("PASS smoke ok\n", "<nvidia_smi_log><attached_gpus>0</attached_gpus></nvidia_smi_log>",
                    "<nvidia_smi_log><broken></nvidia_smi_log>"):
            with self.subTest(log=log):
                res = vdiff.compare_artifacts(ok, log, ok, log)
                self.assertFalse(res["passed"])
                self.assertEqual(res["strict_diffs"], [{"field": "smi", "stock": False, "rust": False}])

    def test_compare_only_missing_log_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td)
            rep = p / "r.json"
            rep.write_text(json.dumps({"passed": True, "log": str(p / "gone.log")}))
            with self.assertRaises(SystemExit):
                vdiff.main(["--compare-only", "--stock-report", str(rep), "--rust-report", str(rep), "-o", str(p / "o.json")])

    def test_run_vfio_arm_ignores_stale_report(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            rep = Path(td) / "r.json"
            log = Path(td) / "r.log"
            rep.write_text(json.dumps({"passed": True}))
            log.write_text("old")
            with mock.patch.object(vdiff.subprocess, "run", return_value=mock.Mock(returncode=1, stdout="", stderr="")):
                with self.assertRaises(RuntimeError):
                    vdiff.run_vfio_arm(
                        "stock", ["0000:b3:00.0"], "true", timeout=1, rombar_off=False, romfile=None,
                        stock_kmods_dir=None, acpi_pr3=False, with_companions=False, modparams="",
                        report_out=rep, log_out=log,
                    )
            self.assertFalse(rep.exists())
            self.assertFalse(log.exists())


def _smi_block(sm_clock: str) -> str:
    xml = SAMPLE_SMI_XML.format(driver_version="580.178.04", reserved="260 MiB", temp="41 C", power="12.50 W")
    xml = xml.replace("</gpu>", f"  <clocks><sm_clock>{sm_clock}</sm_clock></clocks>\n  </gpu>")
    return f"{vdiff.SMI_XML_START}\n{xml}\n{vdiff.SMI_XML_END}\n"


if __name__ == "__main__":
    unittest.main()
