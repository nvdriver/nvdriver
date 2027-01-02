"""Verify formatter failure on temporary output files only."""

from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest import mock


TOOL = Path(__file__).resolve().parents[2] / "tools/gpu_generate_owned_clock_templates.py"
write_outputs = runpy.run_path(str(TOOL))["write_outputs"]


class OwnedClockRustfmtFailureTests(unittest.TestCase):
    def test_formatter_errors_preserve_both_outputs(self):
        errors = (FileNotFoundError("rustfmt"), subprocess.CalledProcessError(1, ["rustfmt"], output="partial"))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outputs = [root / name for name in (
                "src/nvidia/src/gpu/clock_owned_templates.rs",
                "reports/gpu-clock-owned-templates.json",
            )]
            for output in outputs:
                output.parent.mkdir(parents=True)
                output.write_bytes(b"existing output\n")
            for error in errors:
                with self.subTest(error=type(error).__name__), \
                        mock.patch.dict(write_outputs.__globals__, {"find_rustfmt": lambda _: "rustfmt"}), \
                        mock.patch.object(subprocess, "run", side_effect=error) as formatter:
                    with self.assertRaises(type(error)):
                        write_outputs(root, "unformatted", {}, check=False)
                    self.assertTrue(formatter.call_args.kwargs["check"])
                    for output in outputs:
                        self.assertEqual(output.read_bytes(), b"existing output\n")
