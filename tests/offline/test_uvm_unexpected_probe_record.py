"""Synthetic ioctl inventory and probe responses; no external processes."""

from pathlib import Path
from subprocess import CompletedProcess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import diff_uvm_ioctls as diff


class UnexpectedProbeRecordTests(unittest.TestCase):
    def test_numeric_probe_cannot_introduce_an_undiscovered_command(self):
        macro = "#define UVM_FIXTURE UVM_IOCTL_BASE(7)\n"
        with TemporaryDirectory() as directory:
            root = Path(directory)
            uvm = root / "kernel-open/nvidia-uvm"
            uvm.mkdir(parents=True)
            for name in (*diff.HEADERS, "uvm.c"):
                (uvm / name).write_text(macro if name == "uvm_ioctl.h" else "")
            responses = [macro, "", "", "UVM_FIXTURE 7\nUVM_NOT_DISCOVERED 8\n", ""]
            with patch.object(diff, "_run_bounded", side_effect=[
                CompletedProcess([], 0, stdout=text, stderr="") for text in responses
            ]) as run, self.assertRaisesRegex(SystemExit, "615: unexpected ioctl probe results: UVM_NOT_DISCOVERED"):
                diff.collect(root, root, "615")
            self.assertEqual(run.call_count, 4)
