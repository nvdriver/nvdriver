"""Exercise CLI failure reporting without opening CUDA or running measurements."""

import contextlib
import io
from pathlib import Path
import tempfile
import unittest
from unittest import mock

from tools import gddr5x_vram_gate as gate


class VramGateFailedMeasurementTests(unittest.TestCase):
    def test_setup_and_measurement_errors_do_not_publish_a_pass(self):
        for failing_step in ("_load_cuda", "run_gate"):
            with self.subTest(step=failing_step), tempfile.TemporaryDirectory() as tmp:
                report = Path(tmp) / "report.json"
                report.write_bytes(b'{"previous": true}\n')
                stdout, stderr = io.StringIO(), io.StringIO()
                with mock.patch.object(gate, "_load_cuda") as load, \
                        mock.patch.object(gate, "run_gate") as run, \
                        contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                    failure = load if failing_step == "_load_cuda" else run
                    failure.side_effect = gate.GateError("synthetic failure")
                    rc = gate.main(["--json-out", str(report)])
                self.assertEqual(rc, 1)
                self.assertEqual(stdout.getvalue(), "")
                self.assertIn("error: synthetic failure", stderr.getvalue())
                self.assertEqual(report.read_bytes(), b'{"previous": true}\n')
                if failing_step == "_load_cuda":
                    run.assert_not_called()
                else:
                    run.assert_called_once()
