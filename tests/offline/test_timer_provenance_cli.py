from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
import sys
import unittest
from unittest.mock import patch


class TimerProvenanceCliTests(unittest.TestCase):
    def test_cli_handles_arguments_without_generating_report(self):
        source = Path(__file__).resolve().parents[2] / "tools/timer-timeout-provenance-report.py"
        script = compile(source.read_bytes(), str(source), "exec")
        for flag, status in (("--help", 0), ("--check", 2)):
            with self.subTest(flag=flag):
                out, err = StringIO(), StringIO()
                with (
                    patch.object(sys, "argv", [str(source), flag]),
                    patch.object(Path, "read_text", side_effect=AssertionError("unexpected evidence access")),
                    redirect_stdout(out),
                    redirect_stderr(err),
                    self.assertRaises(SystemExit) as result,
                ):
                    exec(script, {"__name__": "__main__", "__file__": str(source)})
                self.assertEqual(result.exception.code, status)
                if status:
                    self.assertIn("unrecognized arguments: --check", err.getvalue())
                else:
                    self.assertIn("usage:", out.getvalue())
