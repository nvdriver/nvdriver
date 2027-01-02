"""Synthetic runtime output only; no model or subprocess."""

from pathlib import Path
import subprocess
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import llama_cpp_load as load  # noqa: E402


class AbortedLoadProfileTests(unittest.TestCase):
    def test_abort_overrides_early_cuda_load_evidence(self):
        output = (
            "load_tensors: CUDA0 model buffer size = 8.00 MiB\n"
            "model initialization aborted\n"
        )
        command = ["synthetic-runtime"]
        with mock.patch.object(load.subprocess, "run", return_value=subprocess.CompletedProcess(
            command, -6, "", output,
        )) as runner:
            report = load.run_profile(command, 10, {"capture_output": True, "text": True}, False)
        runner.assert_called_once()
        self.assertEqual(report["cuda_model_mib"], {"CUDA0": 8.0})
        self.assertEqual(report["returncode"], -6)
        self.assertFalse(report["passed"])
        self.assertEqual(report["errors"], ["runtime returned a nonzero exit status"])
        self.assertIn("model initialization aborted", report["stderr_tail"])
