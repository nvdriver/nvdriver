"""Exercise EDU JSON intake without launching a guest."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
import run_guest as subject


class GuestJsonInputTests(unittest.TestCase):
    def test_only_unambiguous_json_objects_reach_validation(self):
        cases = (
            ('{"checks":144}', [], [{"checks": 144}]),
            ("null", ["EDU guest result is not a JSON object"], []),
            ("[]", ["EDU guest result is not a JSON object"], []),
            ('{"checks":0,"checks":144}', ["unreadable EDU guest result"], []),
        )
        for payload, errors, records in cases:
            with self.subTest(payload=payload), TemporaryDirectory() as tmp:
                root = Path(tmp)
                out = root / "out"
                for path in (out / "vmlinuz", out / "initramfs.cpio.gz",
                             root / "target/vm-module/nv_rs_edu_test.ko"):
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(b"synthetic")
                process = SimpleNamespace(
                    stdout=f"NV_RS_VM_PASS {payload}\n", stderr="", returncode=0
                )
                stdout = io.StringIO()
                with (
                    patch.object(subject, "qemu_command", return_value=["fake-guest"]),
                    patch.object(subject.subprocess, "run", return_value=process),
                    patch.object(subject, "validate_guest_results", return_value=[]) as validate,
                    patch.object(subject, "validate_gp100_result", return_value=[]),
                    redirect_stdout(stdout),
                ):
                    self.assertEqual(subject.run_guest(root, out, SimpleNamespace(iommu=False)), int(bool(errors)))
                validate.assert_called_once_with(records, process.stdout, False)
                report = json.loads(stdout.getvalue())
                self.assertEqual(report["validation_errors"], errors)
                self.assertIs(report["passed"], not errors)
