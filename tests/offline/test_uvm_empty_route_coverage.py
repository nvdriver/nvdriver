"""Synthetic Rust tables and release inventories; no probe processes."""

import contextlib
import io
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import diff_uvm_ioctls as diff


class EmptyRouteCoverageTests(unittest.TestCase):
    def test_valid_route_does_not_hide_missing_parameter_layout(self):
        routes = (
            'pub const ROUTES: Routes = [route(0x7, "UVM_VALID", 8, 4, false, false),'
            'route(0x8, "UVM_UNDESCRIBED", 8, 4, false, false),'
            'route(0x9, "UVM_DEINITIALIZE", 0, 0, false, false)];\n'
            "pub const EXT_ROUTES: Routes = [];"
        )
        commands = {"UVM_VALID": "7", "UVM_UNDESCRIBED": "8", "UVM_DEINITIALIZE": "9"}
        layout = "/* 4 | 4 */ NV_STATUS rmStatus;\n/* total size (bytes): 8 */"
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "src/nvidia/src"
            baseline = source / "uvm/ioctl.rs"
            profile = source / "profile/v615_71_09.rs"
            baseline.parent.mkdir(parents=True)
            profile.parent.mkdir()
            baseline.write_text(routes)
            profile.write_text("pub const UVM_ROUTES: Routes = [];\nremoved: &[]")
            for layouts, expected in (({"UVM_VALID_PARAMS": layout}, 1),
                                      ({"UVM_VALID_PARAMS": layout, "UVM_UNDESCRIBED_PARAMS": layout}, 0)):
                with self.subTest(expected=expected), \
                        patch.object(diff, "__file__", str(root / "tools/diff_uvm_ioctls.py")), \
                        contextlib.redirect_stdout(io.StringIO()) as output:
                    self.assertEqual(diff.check_rust(commands, commands, layouts, "615.71.09"), expected)
                    self.assertNotIn("FAIL UVM_DEINITIALIZE", output.getvalue())
                    if expected:
                        self.assertIn("UVM_UNDESCRIBED 0x8: missing 615 layout for UVM_UNDESCRIBED_PARAMS",
                                      output.getvalue())
                        self.assertIn("1 routes checked against 615, 0 removed; FAILED", output.getvalue())

    def test_check_rust_requires_at_least_one_compared_route(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "src/nvidia/src"
            routes = source / "uvm/ioctl.rs"
            profile = source / "profile/v615_71_09.rs"
            routes.parent.mkdir(parents=True)
            profile.parent.mkdir()
            profile.write_text("pub const UVM_ROUTES: Routes = [];\nremoved: &[]")
            routes.write_text("pub const ROUTES: Routes = [];\npub const EXT_ROUTES: Routes = [];")
            no_params = {"UVM_DEINITIALIZE": "7"}
            with patch.object(diff, "__file__", str(root / "tools/diff_uvm_ioctls.py")), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                status = diff.check_rust(no_params, no_params, {}, "615.71.09")
            self.assertEqual(status, 1)
            self.assertIn("no UVM route layouts checked", output.getvalue())
            self.assertIn("0 routes checked against 615, 0 removed; FAILED", output.getvalue())
