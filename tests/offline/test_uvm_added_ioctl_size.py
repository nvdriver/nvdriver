"""Synthetic release comparison without external processes."""

import contextlib
import io
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

from tools import diff_uvm_ioctls as diff


class AddedIoctlSizeTests(unittest.TestCase):
    def test_only_newer_commands_report_known_newer_size(self):
        layout = "type = struct {\n/* total size (bytes): 16 */\n}"
        old = ({"UVM_REMOVED": "7"}, {"UVM_REMOVED_PARAMS": layout})
        new = ({"UVM_ADDED": "8", "UVM_FLAG_ONLY": "9"}, {"UVM_ADDED_PARAMS": layout})
        with (
            patch.object(diff, "checkout_release", side_effect=lambda root, *_: Path(root)),
            patch.object(diff, "collect", side_effect=[old, new]),
            patch.object(sys, "argv", ["diff", "--root580", "older", "--root615", "newer"]),
            contextlib.redirect_stdout(io.StringIO()) as output,
        ):
            self.assertEqual(diff.main(), 1)
        self.assertEqual(output.getvalue().splitlines(), [
            "only580 0x00000007 UVM_REMOVED",
            "only615 0x00000008 UVM_ADDED (16 bytes)",
            "only615 0x00000009 UVM_FLAG_ONLY",
            "3 difference(s)",
        ])
