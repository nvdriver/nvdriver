"""Synthetic layouts for the V2 commands that share parameter types."""

import contextlib
import io
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import diff_uvm_ioctls as diff


class RouteLayoutAliasTests(unittest.TestCase):
    def test_check_rust_uses_shared_types_but_prefers_an_explicit_v2_layout(self):
        tracker = "UVM_TOOLS_INIT_EVENT_TRACKER_V2"
        uuid = "UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_V2"
        commands = {tracker: "76", uuid: "77"}
        layouts = {
            "UVM_TOOLS_INIT_EVENT_TRACKER_PARAMS": "/* 48 | 4 */ NV_STATUS rmStatus;\n/* total size (bytes): 56 */",
            "UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_PARAMS": "/* 8 | 4 */ NV_STATUS rmStatus;\n/* total size (bytes): 16 */",
        }
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "src/nvidia/src"
            routes = source / "uvm/ioctl.rs"
            profile = source / "profile/v615_71_09.rs"
            routes.parent.mkdir(parents=True)
            profile.parent.mkdir()
            routes.write_text(
                f'pub const ROUTES: Routes = [route(0x4c, "{tracker}", 56, 48, false, false),'
                f'route(0x4d, "{uuid}", 16, 8, true, false)];\n'
                "pub const EXT_ROUTES: Routes = [];"
            )
            profile.write_text("pub const UVM_ROUTES: Routes = [];\nremoved: &[]")
            with patch.object(diff, "__file__", str(root / "tools/diff_uvm_ioctls.py")), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(diff.check_rust(commands, commands, layouts, "615.71.09"), 0)
                self.assertIn("2 routes checked against 615, 0 removed; OK", output.getvalue())
                layouts[f"{uuid}_PARAMS"] = "/* 8 | 4 */ NV_STATUS rmStatus;\n/* total size (bytes): 24 */"
                self.assertEqual(diff.check_rust(commands, commands, layouts, "615.71.09"), 1)
                self.assertIn(f"{uuid} 0x4d: route (0x10, 0x8) != 615 (0x18, 0x8)", output.getvalue())
