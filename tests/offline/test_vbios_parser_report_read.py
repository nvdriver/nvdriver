"""Synthetic replay inputs only; no VBIOS parser process."""

import contextlib
import hashlib
import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import vbios_corpus_check as corpus


class ParserReportReadTests(unittest.TestCase):
    def test_conflicting_replay_rows_are_rejected_in_either_order(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source, replay, report = (root / name for name in ("source.bin", "replay.jsonl", "report.json"))
            payload = b"synthetic"
            source.write_bytes(payload)
            key = hashlib.sha256(payload).hexdigest() + ".image"
            args = [str(source), "--checks", "ccb", "--parser-jsonl", str(replay), "--json", str(report)]
            report.write_bytes(b"existing report\n")
            for statuses in ((False, True), (True, False)):
                with self.subTest(statuses=statuses):
                    replay.write_text("".join(
                        json.dumps({"key": key, "dcb": {"ok": status, "ccb": []}}) + "\n"
                        for status in statuses
                    ))
                    stderr = io.StringIO()
                    with patch.object(corpus, "nvidia_image", return_value=(0, 0x174d)), \
                            contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as exit_status:
                        corpus.main(args)
                    self.assertEqual(exit_status.exception.code, 2)
                    self.assertIn(f"{replay}:2: duplicate parser result for {key!r}", stderr.getvalue())
                    self.assertEqual(report.read_bytes(), b"existing report\n")

    def test_bad_second_replay_line_preserves_existing_report(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source, replay, report = (root / name for name in ("source.bin", "replay.jsonl", "report.json"))
            payload = b"synthetic"
            source.write_bytes(payload)
            key = hashlib.sha256(payload).hexdigest() + ".image"
            valid_row = f'{{"key": "{key}", "dcb": {{"ok": false}}}}\n'
            existing = b'{"previous": true}\n'
            bad_rows = (
                ('{"key":', "invalid JSON"),
                ("null", "expected a JSON object"),
                ('{"dcb": {"ok": false}}', "missing or non-string key"),
                (f'{{"key": ["{key}"]}}', "missing or non-string key"),
                ("[" * 100000, "JSON nesting too deep"),
                ("1" * 5000, "invalid JSON value"),
            )
            for bad_row, message in bad_rows:
                with self.subTest(bad_row=bad_row):
                    replay.write_text(valid_row + bad_row + "\n")
                    report.write_bytes(existing)
                    stderr = io.StringIO()
                    with patch.object(corpus, "nvidia_image", return_value=(0, 0x174d)), \
                            contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as exit_status:
                        corpus.main([str(source), "--checks", "ccb", "--parser-jsonl", str(replay), "--json", str(report)])
                    self.assertEqual(exit_status.exception.code, 2)
                    self.assertIn(f"{replay}:2:", stderr.getvalue())
                    self.assertIn(message, stderr.getvalue())
                    self.assertEqual(report.read_bytes(), existing)

    def test_unreadable_replay_is_a_cli_error_without_a_report(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source, replay, report = (root / name for name in ("source.bin", "replay.jsonl", "report.json"))
            source.write_bytes(b"synthetic")
            args = [str(source), "--checks", "ccb", "--parser-jsonl", str(replay), "--json", str(report)]
            for case in ("missing", "invalid encoding"):
                with self.subTest(case=case):
                    if case == "invalid encoding":
                        replay.write_bytes(b"\xff")
                    stderr = io.StringIO()
                    with patch.object(corpus, "nvidia_image", return_value=(0, 0x174d)), \
                            contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as exit_status:
                        corpus.main(args)
                    self.assertEqual(exit_status.exception.code, 2)
                    self.assertIn(f"cannot read parser output {replay}", stderr.getvalue())
                    self.assertFalse(report.exists())
