"""Offline checks for the parity suite's device-trait assertion. No GPU access."""

import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "ga10x_core_parity", ROOT / "tools" / "vm" / "ga10x_core_parity.py")
PARITY = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PARITY)


class FakeGpu:
    name = "NVIDIA RTX A400"
    sm = (8, 6)
    sm_count = 6


class DeviceTraits(unittest.TestCase):
    def test_reports_the_observed_traits_without_an_expectation(self):
        text = PARITY.check_device_traits(FakeGpu(), {})
        self.assertIn("sms=6", text)
        self.assertIn("sm_86", text)
        self.assertIn("no expectation set", text)

    def test_matching_expectations_pass(self):
        text = PARITY.check_device_traits(FakeGpu(), {"expect_sm": 6, "expect_cc": (8, 6)})
        self.assertIn("matches the expectation", text)

    def test_sm_mismatch_fails(self):
        with self.assertRaises(RuntimeError):
            PARITY.check_device_traits(FakeGpu(), {"expect_sm": 20})

    def test_compute_capability_mismatch_fails(self):
        with self.assertRaises(RuntimeError):
            PARITY.check_device_traits(FakeGpu(), {"expect_cc": (8, 9)})


if __name__ == "__main__":
    unittest.main()
