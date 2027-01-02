from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest


class LedgerSummaryShapeTests(unittest.TestCase):
    def test_identical_malformed_reports_are_rejected(self):
        source = Path(__file__).resolve().parents[2] / "tools/build_parity_ledger.py"
        compare = runpy.run_path(str(source))["run_semantic_diff"]
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "ledger.json"
            for field, value in (("summary", []), ("totals", None)):
                with self.subTest(field=field):
                    report = {"summary": {}, "totals": {}, "entries": [], field: value}
                    path.write_text(json.dumps(report), encoding="utf-8")
                    stdout, stderr = StringIO(), StringIO()
                    with redirect_stdout(stdout), redirect_stderr(stderr):
                        self.assertEqual(compare(path, path), 2)
                    self.assertEqual(stdout.getvalue(), "")
                    self.assertIn(f"{path} is not a parity ledger report: {field} is not an object",
                                  stderr.getvalue())
