# SPDX-License-Identifier: MIT
"""Verify that the replay generator preserves argument variants."""

import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[2] / "tools"), *sys.path]):
    import generate_software_control_replay as generator


class SoftwareControlReplayArgumentsTests(unittest.TestCase):
    def test_equal_requests_keep_distinct_arguments_and_responses(self):
        records = [
            dict(label="variant", request="0x1", input_top="aa01",
                 input_payload="1020", response="03", payload="40"),
            dict(label="variant", request="0x1", input_top="aa02",
                 input_payload="3040", response="04", payload="50"),
        ]
        evidence = {
            "evidence_id": "synthetic",
            "normalized_result": {"frames": [{"data": json.dumps({"records": records})}]},
        }

        with TemporaryDirectory() as tmp, patch.object(generator, "R", Path(tmp)):
            reports = Path(tmp) / "reports"
            reports.mkdir()
            (reports / "software-controls-replay-original-rea.json").write_text(
                json.dumps(evidence), encoding="utf-8"
            )
            generator.main([])

            replay = reports / "software-controls-replay-original.json"
            self.assertEqual(json.loads(replay.read_text(encoding="utf-8"))["records"], records)
            fixture = Path(tmp) / "src/nvidia/tests/fixtures/software_controls.rs"
            rows = fixture.read_text(encoding="utf-8").splitlines()[2:-1]
            self.assertEqual(rows, [
                '    ("variant",0x1,&[0xaa,0x01],&[0x10,0x20],&[0x03],&[0x40]),',
                '    ("variant",0x1,&[0xaa,0x02],&[0x30,0x40],&[0x04],&[0x50]),',
            ])
