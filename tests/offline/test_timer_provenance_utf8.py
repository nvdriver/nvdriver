from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


class TimerProvenanceEncodingTests(unittest.TestCase):
    def test_invalid_utf8_in_required_evidence_preserves_existing_report(self):
        source = Path(__file__).resolve().parents[2] / "tools/timer-timeout-provenance-report.py"
        main = runpy.run_path(str(source))["main"]
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            reports = root / "reports"
            reports.mkdir()
            report = reports / "timer-timeout-provenance.json"
            report.write_bytes(b'{"previous":true}\n')
            evidence = root / "_nv049808rm.rea.json"
            evidence.write_bytes(b'{"content":"\xff"}')

            with patch.dict(main.__globals__, ROOT=root, REA=root):
                with self.assertRaises(SystemExit) as caught:
                    main()

            self.assertTrue(str(caught.exception).startswith(f"invalid UTF-8 evidence in {evidence}:"))
            self.assertEqual(report.read_bytes(), b'{"previous":true}\n')
