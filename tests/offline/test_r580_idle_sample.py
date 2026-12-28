# SPDX-License-Identifier: MIT
"""Only fake devices and a deterministic monotonic clock."""
from contextlib import redirect_stderr, redirect_stdout
import io
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import MagicMock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import r580_idle_sample as probe


class IdleSample(unittest.TestCase):
    def setUp(self):
        def replace(obj, name, **kwargs):
            p = patch.object(obj, name, **kwargs)
            self.addCleanup(p.stop)
            return p.start()

        replace(probe.C, "CDLL", side_effect=AssertionError("unexpected library load"))
        self.health = replace(probe.driver_bench, "check_health", return_value=None)
        replace(probe.driver_bench, "loaded_module", return_value="nvidia_rs")
        self.nv = replace(probe, "Nvml").return_value
        self.nv.call.side_effect = self.nv_call
        self.nv.string.return_value = probe.RELEASE
        self.nv.uint.return_value = 87
        self.nv.raw.side_effect = self.read
        self.cu_factory = replace(probe.cuda, "Cuda")
        self.cu = self.cu_factory.return_value
        self.cu.side_effect = self.cuda_call
        self.cu.context.return_value = MagicMock()
        self.cu.get.return_value = 1
        self.ptr = 1 << 40
        self.cu.alloc.return_value = self.ptr
        self.cu.own.side_effect = lambda stack, release, value: value
        self.cu.fill.side_effect = lambda *args: self.advance(0.125)
        self.verify = replace(probe, "verify_device_bytes")
        self.bus = "0000:01:00.0"
        self.gpu = "tu102"
        self.count = 1
        self.pci_bus = 1
        self.now = 0
        self.stop_field = None
        self.temp = 40
        self.reasons = 0
        replace(probe.time, "sleep", side_effect=self.advance)
        replace(probe.time, "monotonic", side_effect=lambda: self.now)

    def advance(self, seconds):
        self.now += seconds

    def nv_call(self, name, *args):
        if name == "nvmlDeviceGetCount_v2":
            args[0]._obj.value = self.count
        elif name == "nvmlDeviceGetPciInfo_v3":
            pci = args[1]._obj
            pci.busId = b"00000000:01:00.0"
            pci.bus = self.pci_bus
            pci.pciDeviceId = probe.PRODUCTS[self.gpu]
        elif name == "nvmlSystemGetDriverVersion":
            args[0].value = probe.RELEASE.encode()
        else:
            self.fail(name)

    def cuda_call(self, name, buf, *args):
        self.assertEqual(name, "cuDeviceGetPCIBusId")
        buf.value = self.bus.encode()

    def read(self, name, handle, *args):
        self.assertTrue(name.startswith("nvmlDeviceGet"))
        if name == self.stop_field and self.cu.fill.called:
            return 3
        args[-1]._obj.value = {
            "nvmlDeviceGetTemperature": self.temp,
            "nvmlDeviceGetCurrentClocksThrottleReasons": self.reasons,
            "nvmlDeviceGetPerformanceState": 8,
        }.get(name, 300)
        return 0

    def run_capture(self):
        return probe.capture(self.gpu, "0000:01:00.0")

    def test_bounded_verified_intervals(self):
        self.reasons = 1 << 34
        result = self.run_capture()
        self.assertTrue(result["ok"], result)
        rows = result["samples"]
        self.assertEqual([r["phase"] for r in rows], ["before"] * 4 + ["traffic"] * 6 + ["after"] * 8)
        self.assertEqual([r["fills"] for r in rows[4:10]], [2] * 6)
        self.assertTrue(all(r["verified"] for r in rows[4:10]))
        self.assertEqual(rows[0]["fields"]["clock_reasons"], [0, 1 << 34])
        self.assertTrue(all(len(row["fields"]) == 8 for row in rows))
        self.assertEqual([c.args[2] for c in self.cu.fill.call_args_list], [0x5a, 0xa5] * 6)
        self.assertEqual(self.verify.call_args_list,
                         [call(self.cu.raw, self.ptr, 32 * 1024 * 1024, 0xa5, "fill")] * 6)
        self.cu.alloc.assert_called_once_with(32 * 1024 * 1024)
        self.assertEqual(result["context_released_ms"], 3100)
        self.assertEqual(rows[-1]["ms"], 7100)
        self.nv.shutdown.assert_called_once()

    def test_fast_ad102_stops_at_fill_limit(self):
        self.gpu = "ad102"
        self.cu.fill.side_effect = None
        with patch.object(probe, "MAX_FILLS", 3):
            result = self.run_capture()
        self.assertTrue(result["ok"], result)
        self.assertEqual(self.cu.fill.call_count, 18)
        self.assertEqual([c.args[3] for c in self.verify.call_args_list], [0x5a, 0xa5] * 3)

    def energy_readings(self, values):
        readings = iter(values)

        def read(name, handle, *args):
            if name != "nvmlDeviceGetTotalEnergyConsumption":
                return self.read(name, handle, *args)
            result = next(readings)
            if result is None:
                return 3  # NVML_ERROR_NOT_SUPPORTED
            args[-1]._obj.value = result
            return 0

        self.nv.raw.side_effect = read

    def test_idle_energy_preserves_full_counter_and_flat_intervals_without_cuda(self):
        start = (1 << 32) - 1
        self.energy_readings([start + delta for delta in (0, 5000, 5000, 15000, 20000)])
        with patch.object(probe.signal, "alarm") as alarm, redirect_stdout(io.StringIO()) as out:
            status = probe.main(["--idle-energy", "--gpu", self.gpu, "--pci-bdf", self.bus])
        self.assertEqual(status, 0)
        self.assertEqual(alarm.call_args_list, [call(20), call(0)])
        result = json.loads(out.getvalue())
        self.assertNotIn("bytes_per_fill", result)
        rows = result["samples"]
        self.assertEqual([row["ms"] for row in rows], [0, 500, 1000, 1500, 2000])
        self.assertEqual([row.get("delta_mj") for row in rows], [None, 5000, 0, 10000, 5000])
        self.assertEqual(rows[-1]["fields"], {
            "energy_mj": [0, start + 20000], "power_mw": [0, 300], "temp_c": [0, 40],
        })
        self.cu_factory.assert_not_called()
        self.nv.shutdown.assert_called_once()

    def test_idle_energy_zero_baseline(self):
        self.energy_readings([0, 0, 500, 500, 1000])
        result = probe.capture(self.gpu, self.bus, energy_only=True)
        self.assertTrue(result["ok"], result)
        self.assertEqual([row.get("delta_mj") for row in result["samples"]],
                         [None, 0, 500, 0, 500])

    def test_idle_energy_errors_stop_without_retry_or_workload(self):
        self.gpu = "ad102"
        for values, expected, error in [
            ([None], [3, None], "energy_mj NVML status 3"),
            ([20, 19], [0, 19], "energy counter decreased"),
            ([(1 << 64) - 1], [0, (1 << 64) - 1], "invalid energy counter"),
        ]:
            with self.subTest(values=values):
                self.nv.reset_mock()
                self.energy_readings(values)
                result = probe.capture(self.gpu, self.bus, energy_only=True)
                self.assertFalse(result["ok"])
                self.assertEqual(result["error"], error)
                self.assertEqual(sum(c.args[0] == "nvmlDeviceGetTotalEnergyConsumption"
                                     for c in self.nv.raw.call_args_list), len(values))
                self.assertEqual(len(result["samples"]), len(values))
                self.assertEqual(result["samples"][-1]["fields"]["energy_mj"], expected)
                self.assertNotIn("delta_mj", result["samples"][-1])
                self.cu_factory.assert_not_called()
                self.nv.shutdown.assert_called_once()

    def test_failed_health_check_never_opens_driver(self):
        self.health.return_value = {"code": "blocked_driver_task"}
        self.assertFalse(self.run_capture()["ok"])
        probe.Nvml.assert_not_called()
        self.cu_factory.assert_not_called()

    def test_nvml_slot_mismatch_refused_before_cuda(self):
        self.pci_bus = 2
        self.assertIn("bad PCI info", self.run_capture()["error"])
        self.cu_factory.assert_not_called()

    def test_wrong_device_or_firmware_refused_before_context(self):
        self.count = 2
        self.assertFalse(self.run_capture()["ok"])
        self.count = 1
        self.assertFalse(probe.capture("ad102", self.bus)["ok"])
        self.nv.string.return_value = "620.85.02"
        self.assertFalse(self.run_capture()["ok"])
        self.cu_factory.assert_not_called()
        self.nv.string.return_value = probe.RELEASE
        self.bus = "0000:02:00.0"
        self.assertFalse(self.run_capture()["ok"])
        self.bus = "0000:01:00.0"
        self.cu.get.return_value = 2
        self.assertFalse(self.run_capture()["ok"])
        self.cu.context.assert_not_called()

    def test_thermal_or_hardware_slowdown_stops_before_work(self):
        self.temp = 82
        self.assertIn("temperature", self.run_capture()["error"])
        self.temp = 79
        self.nv.uint.return_value = 81
        self.assertIn("temperature", self.run_capture()["error"])
        self.temp = 40
        self.reasons = 0x40
        self.assertIn("slowdown", self.run_capture()["error"])
        self.cu_factory.assert_not_called()

    def test_failed_field_retains_status_and_stops(self):
        self.stop_field = "nvmlDeviceGetPowerUsage"
        result = self.run_capture()
        self.assertFalse(result["ok"])
        self.assertEqual(len(result["samples"]), 5)
        self.assertEqual(result["samples"][-1]["fields"]["power_mw"], [3, None])
        self.assertEqual(self.cu.fill.call_count, 2)
        self.verify.assert_not_called()
        self.cu.context.return_value.__exit__.assert_called_once()
        self.nv.shutdown.assert_called_once()

    def test_failed_readback_stops_before_next_interval(self):
        self.verify.side_effect = RuntimeError("readback")
        result = self.run_capture()
        self.assertEqual(result["error"], "readback")
        self.assertNotIn("verified", result["samples"][-1])
        self.assertEqual(self.cu.fill.call_count, 2)
        self.nv.shutdown.assert_called_once()

    def test_cuda_failure_exits_nonzero_without_retry(self):
        self.cu.fill.side_effect = RuntimeError("sync failure")
        with patch.object(probe.signal, "alarm") as alarm, redirect_stdout(io.StringIO()) as out:
            status = probe.main(["--run", "--gpu", self.gpu, "--pci-bdf", self.bus])
        self.assertEqual(status, 1)
        self.assertEqual(alarm.call_args_list, [call(20), call(0)])
        data = json.loads(out.getvalue())
        self.assertFalse(data["ok"])
        self.assertEqual(data["error"], "sync failure")
        self.assertEqual(len(data["samples"]), 4)
        self.cu.fill.assert_called_once()
        self.nv.shutdown.assert_called_once()

    def test_cleanup_failure_is_a_failed_capture(self):
        self.nv.shutdown.side_effect = RuntimeError("shutdown")
        self.assertFalse(self.run_capture()["ok"])

    def test_requires_opt_in_and_valid_address(self):
        for args in (["--gpu", "tu102", "--pci-bdf", self.bus],
                     ["--run", "--idle-energy", "--gpu", "tu102", "--pci-bdf", self.bus],
                     ["--run", "--gpu", "tu102", "--pci-bdf", "12340000:01:00.0"]):
            with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                probe.main(args)
        self.health.assert_not_called()


if __name__ == "__main__":
    unittest.main()
