from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


class TimerProvenanceEnvelopeTests(unittest.TestCase):
    def test_missing_text_payload_has_a_file_specific_diagnostic(self):
        source = Path(__file__).resolve().parents[2] / "tools/timer-timeout-provenance-report.py"
        evidence = runpy.run_path(str(source))["evidence"]
        with TemporaryDirectory() as tmp, patch.dict(evidence.__globals__, REA=Path(tmp)):
            path = Path(tmp) / "_nv000000rm.rea.json"
            for envelope in ('{}', '{"content":[]}', '{"content":[{"type":"image"}]}'):
                with self.subTest(envelope=envelope):
                    path.write_text(envelope, encoding="utf-8")
                    with self.assertRaises(SystemExit) as caught:
                        evidence("_nv000000rm")
                    self.assertEqual(str(caught.exception), f"missing evidence payload in {path}")
