import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


TOOLS = Path(__file__).resolve().parents[2] / "tools"
SCRIPT = TOOLS / "summarize_original_live_init.py"
DECODER = TOOLS / "decode_original_pt_bounded.py"


class LiveInitSummaryTest(unittest.TestCase):
    def test_repeated_trace_errors_survive_a_retry_and_incomplete_api_call(self):
        enter = {"kind": "cuda_enter", "tid": 1, "name": "cuInit"}
        leave = {**enter, "kind": "cuda_leave", "result": 0}
        trace_error = "instruction trace error code 9: synthetic overflow\n"
        marker = "fixture 12.345678: call 10 _nv000001rm+0x1 ([kernel]) => 20 callee+0x0\n"

        for first_result, expected in ((7, False), (0, None)):
            with self.subTest(first_result=first_result), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                events = [enter, {**leave, "result": first_result}, enter, leave, enter]
                (root / "rea-evidence-bundle.json").write_text(json.dumps({"records": [{
                    "operation": "frida_session_status",
                    "normalized_result": {
                        "messages": [{"payload": event} for event in events],
                        "messages_truncated": False,
                    },
                }]}))
                (root / "overflow-aware-init-calls.txt").write_text(
                    trace_error + marker + trace_error + marker + trace_error
                )
                subprocess.run([sys.executable, str(SCRIPT), str(root)],
                               check=True, capture_output=True, timeout=10)
                timeline = json.loads((root / "live-initialization-timeline.json").read_text())

                self.assertIs(timeline["api_success"], expected)
                self.assertEqual(timeline["errors"], {"code 9: synthetic overflow": 3})
                self.assertEqual([event["overflow_barriers_before"] for event in timeline["events"]], [1, 2])
                self.assertEqual([marker["observed_source_callsites"] for marker in timeline["markers"]], [2])

    def summarize_decode(self, root, *decoder_args, edit_report=None):
        """Decode three lines with a stand-in perf, then summarize what the decoder saved."""
        perf = root / "bin/perf"
        perf.parent.mkdir()
        marker = "fixture 12.345678: call 10 _nv000001rm+0x1 ([kernel]) => 20 callee+0x0"
        perf.write_text(f"#!/bin/sh\nfor i in 1 2 3; do echo '{marker}'; done\n")
        perf.chmod(0o755)
        calls = root / "overflow-aware-init-calls.txt"
        subprocess.run([sys.executable, str(DECODER), "--input", "perf.data", "--kallsyms", "kallsyms",
                        "--output", str(calls), *decoder_args],
                       check=True, capture_output=True, timeout=30,
                       env={**os.environ, "PATH": f"{perf.parent}{os.pathsep}{os.environ['PATH']}"})
        if edit_report is not None:
            edit_report(calls.with_suffix(".json"))
        (root / "rea-evidence-bundle.json").write_text(json.dumps({"records": [{
            "operation": "frida_session_status",
            "normalized_result": {"messages": [], "messages_truncated": False},
        }]}))
        return subprocess.run([sys.executable, str(SCRIPT), str(root)],
                              capture_output=True, text=True, timeout=10)

    def test_source_eof_follows_the_decode_report(self):
        def lose_last_line(report):
            calls = report.with_suffix(".txt")
            calls.write_text("".join(calls.read_text().splitlines(keepends=True)[:-1]))

        for name, decoder_args, edit_report, expected in (
            ("whole decode", (), None, True),
            ("line limit", ("--max-lines", "2"), None, False),
            ("requested time range", ("--time", "12.0,12.5"), None, False),
            ("text cut after the decode", (), lose_last_line, False),
            ("no report", (), Path.unlink, None),
        ):
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                result = self.summarize_decode(root, *decoder_args, edit_report=edit_report)
                self.assertEqual(result.returncode, 0, result.stderr)
                timeline = json.loads((root / "live-initialization-timeline.json").read_text())
                self.assertIs(timeline["decoded_to_source_eof"], expected)

    def test_an_unusable_decode_report_is_an_error(self):
        for text in ('{"stop": nu', "[]", '{"stop": null}',
                     '{"command": null, "exit_code": 0, "stop": null, "output_lines": 3}'):
            with self.subTest(text), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                result = self.summarize_decode(root, edit_report=lambda report: report.write_text(text))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("overflow-aware-init-calls.json", result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertFalse((root / "live-initialization-timeline.json").exists())
