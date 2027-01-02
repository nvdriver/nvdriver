"""Synthetic release layouts; no header checkout, compiler or debugger."""

import contextlib
import io
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

from tools import diff_uvm_ioctls as diff


class OuterLayoutSizeTests(unittest.TestCase):
    def test_comparison_reports_outer_size_and_moved_field(self):
        layout = (
            "type = struct {\n/* 0 | 4 */ union {\n"
            "/* total size (bytes): 4 */\n} nested;\n"
            "/* 4 | 4 */ NV_STATUS rmStatus;\n/* total size (bytes): 16 */\n}"
        )
        old = ({"UVM_SYNTHETIC": "7"}, {"UVM_SYNTHETIC_PARAMS": layout})
        moved = layout.replace("/* 4 | 4 */", "/* 8 | 4 */")
        for new_layout, status, verdict in ((layout, 0, "same"), (moved, 1, "DIFF")):
            with (
                self.subTest(verdict=verdict),
                patch.object(diff, "checkout_release", side_effect=lambda root, *_: Path(root)),
                patch.object(diff, "collect", side_effect=[old, (old[0], {"UVM_SYNTHETIC_PARAMS": new_layout})]),
                patch.object(sys, "argv", ["diff", "--root580", "older", "--root615", "newer"]),
                contextlib.redirect_stdout(io.StringIO()) as output,
            ):
                self.assertEqual(diff.main(), status)
                self.assertIn(f"{verdict:7s} 0x00000007 UVM_SYNTHETIC (16 bytes)", output.getvalue())
                if status:
                    self.assertIn("-/* 4 | 4 */ NV_STATUS rmStatus;", output.getvalue())
                    self.assertIn("+/* 8 | 4 */ NV_STATUS rmStatus;", output.getvalue())
