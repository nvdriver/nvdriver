"""Verify parent report status without launching a guest."""
import contextlib
import hashlib
import io
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
import run_guest as subject


class GuestStatusTests(unittest.TestCase):
    def test_parent_report_preserves_rejections_and_process_failure(self):
        for code, edu, gp100, expected in (
            (0, ["synthetic EDU rejection"], [], ["synthetic EDU rejection"]),
            (0, [], ["synthetic GP100 rejection"], ["synthetic GP100 rejection"]),
            (7, [], [], ["EDU guest command exited with status 7: synthetic diagnostic"]),
            (0, [], [], []),
        ):
            with self.subTest(code=code, edu=edu, gp100=gp100), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                out = root / "out"
                for path in (out / "vmlinuz", out / "initramfs.cpio.gz",
                             root / "target/vm-module/nv_rs_edu_test.ko"):
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(b"synthetic")
                process = SimpleNamespace(
                    stdout="NV_RS_VM_PASS {}\n", stderr="synthetic diagnostic\n", returncode=code
                )
                stdout = io.StringIO()
                with (
                    patch.object(subject, "qemu_command", return_value=["fake-guest"]),
                    patch.object(subject.subprocess, "run", return_value=process),
                    patch.object(subject, "validate_guest_results", return_value=edu),
                    patch.object(subject, "validate_gp100_result", return_value=gp100),
                    patch.object(subject, "_packaged_module_sha256",
                                 return_value=hashlib.sha256(b"synthetic").hexdigest()),
                    contextlib.redirect_stdout(stdout),
                ):
                    self.assertEqual(subject.run_guest(root, out, SimpleNamespace(iommu=False)), int(bool(expected)))
                report = json.loads(stdout.getvalue())
                self.assertEqual(report, json.loads((root / "reports/vm-adapter-validation.json").read_text()))
                self.assertEqual(report["validation_errors"], expected)
                self.assertIs(report["passed"], not expected)


if __name__ == "__main__":
    unittest.main()
