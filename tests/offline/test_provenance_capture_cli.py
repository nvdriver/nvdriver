from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path
import sys
import unittest
from unittest.mock import patch


class ProvenanceCaptureCliTests(unittest.TestCase):
    def test_unknown_argument_is_rejected_before_io(self):
        tools = Path(__file__).resolve().parents[2] / "tools"
        for name in ("gpu_clock_owner_provenance_rea.py", "timer-timeout-provenance-rea.py"):
            with self.subTest(script=name):
                source = tools / name
                script = compile(source.read_bytes(), str(source), "exec")
                stderr = StringIO()
                with (
                    patch.object(sys, "argv", [str(source), "--check"]),
                    patch.object(Path, "mkdir", side_effect=AssertionError("unexpected output setup")),
                    patch("subprocess.Popen", side_effect=AssertionError("unexpected capture")),
                    redirect_stderr(stderr),
                    self.assertRaises(SystemExit) as result,
                ):
                    exec(script, {"__name__": "__main__", "__file__": str(source)})
                self.assertEqual(result.exception.code, 2)
                self.assertIn("unrecognized arguments: --check", stderr.getvalue())
