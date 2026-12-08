"""CPU-only regressions for replay comparison and baseline publication."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

TOOL = Path(__file__).resolve().parents[2] / "tools/ioctl_capture/replay_diff.py"
sys.path.insert(0, str(TOOL.parent))
import replay_diff


class ReplayDiffTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.golden = self.root / "golden.json"
        self.baseline = self.root / "baseline.json"
        self.trace = self.root / "sample.jsonl"
        self.record = {"out": "", "nr": "0x1", "dev": "/dev/nvidia-uvm", "rc": 0}
        self.step = replay_diff.step_of(self.record)
        self.golden.write_text(json.dumps({"workloads": {"sample": [self.step]}}))

    def compare(self, *args):
        return subprocess.run([sys.executable, str(TOOL), "diff", str(self.golden), "sample",
                               str(self.trace), *args], capture_output=True, text=True, timeout=10)

    def test_baseline_counts_each_repeated_divergence(self):
        flag = ["--baseline", str(self.baseline)]
        self.trace.write_text((json.dumps(self.record) + "\n") * 2)
        first = self.compare(*flag, "--update-baseline")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(len(json.loads(self.baseline.read_text())), 1)
        self.trace.write_text((json.dumps(self.record) + "\n") * 3)
        repeated = self.compare(*flag)
        self.assertEqual(repeated.returncode, 1, repeated.stderr)
        self.assertIn("(new 1, fixed 0)", repeated.stdout)

    def test_first_compare_handles_an_absent_baseline(self):
        self.trace.write_text(json.dumps(self.record) + "\n")
        first = self.compare("--baseline", str(self.baseline))
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertFalse(self.baseline.exists())

    def test_invalid_or_empty_capture_preserves_the_baseline(self):
        self.baseline.write_text('["previous"]')
        for trace, reason in (("", "trace contains no records"), ("{broken\n", "invalid trace record")):
            with self.subTest(trace=trace):
                self.trace.write_text(trace)
                result = self.compare("--baseline", str(self.baseline), "--update-baseline")
                self.assertEqual(result.returncode, 2)
                self.assertIn(reason, result.stderr)
                self.assertEqual(self.baseline.read_text(), '["previous"]')

    def test_short_extended_rm_alloc_cannot_update_baseline(self):
        self.baseline.write_text('["previous"]')
        record = dict(self.record, dev="/dev/nvidiactl", nr="0x2b",
                      request=hex((48 << 16) | (ord("F") << 8) | 0x2b), out="00" * 32)
        self.trace.write_text(json.dumps(record) + "\n")
        result = self.compare("--baseline", str(self.baseline), "--update-baseline")
        self.assertEqual(result.returncode, 2)
        self.assertIn("truncated RM_ALLOC", result.stderr)
        self.assertEqual(self.baseline.read_text(), '["previous"]')

    def test_decodes_compact_and_extended_rm_alloc_outputs(self):
        for length, size_offset, status_offset in ((32, 24, 28), (48, 32, 40)):
            with self.subTest(length=length):
                top = bytearray(length)
                top[12:16] = (17).to_bytes(4, "little")
                top[size_offset:size_offset + 4] = (64).to_bytes(4, "little")
                top[status_offset:status_offset + 4] = (5).to_bytes(4, "little")
                record = dict(self.record, dev="/dev/nvidiactl", nr="0x2b",
                              request=hex((length << 16) | (ord("F") << 8) | 0x2b), out=top.hex())
                self.assertEqual(replay_diff.step_of(record), {"kind": "alloc", "class": 17, "size": 64, "status": 5})

    def test_baseline_distinguishes_extra_control_parameter_sizes(self):
        control = dict(self.record, dev="/dev/nvidiactl", nr="0x2a",
                       request=hex((32 << 16) | (ord("F") << 8) | 0x2a))
        flag = ["--baseline", str(self.baseline)]
        for size in (16, 64):
            top = bytearray(32)
            top[24:28] = size.to_bytes(4, "little")
            self.trace.write_text(json.dumps(self.record) + "\n" +
                                  json.dumps(dict(control, out=top.hex())) + "\n")
            result = self.compare(*flag, *(["--update-baseline"] if size == 16 else []))
            self.assertEqual(result.returncode, 0 if size == 16 else 1, result.stdout)
        self.assertIn("size=64", result.stdout)

    def test_atomic_write_preserves_prior_baseline_on_serialization_error(self):
        self.baseline.write_text('["previous"]')
        with patch.object(replay_diff.json, "dump", side_effect=OSError("simulated full disk")):
            with self.assertRaises(OSError):
                replay_diff.replace_json(self.baseline, ["replacement"])
        self.assertEqual(self.baseline.read_text(), '["previous"]')
        self.assertEqual(list(self.root.glob(".baseline.json.*")), [])

    def test_equal_keys_skip_alignment_without_losing_status_checks(self):
        candidate = dict(self.step, status="errno5")
        with patch.object(replay_diff.difflib, "SequenceMatcher", side_effect=AssertionError):
            issues = replay_diff.diff_workload("sample", [self.step] * 4, [candidate] * 4)
        self.assertEqual(len(issues), 4)
        self.assertIn("ours status=errno5", issues[0])


if __name__ == "__main__":
    unittest.main()
