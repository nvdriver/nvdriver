"""Statically extract the comparison entry points, with process starts blocked."""

import ast
import json
from pathlib import Path
import re
import sys
from tempfile import TemporaryDirectory
import unittest


class SavedReportBaseTests(unittest.TestCase):
    def test_self_or_newer_saved_base_is_rejected_before_comparison(self):
        guarded = True

        def block_processes(event, _args):
            if guarded and (event == "subprocess.Popen" or event.startswith(
                ("os.exec", "os.spawn", "os.posix_spawn", "os.fork", "os.system", "os.startfile", "pty.spawn")
            )):
                raise AssertionError(f"unexpected process event: {event}")

        sys.addaudithook(block_processes)
        try:
            source = Path(__file__).resolve().parents[2] / "tools/driver_profile.py"
            names = {"open_items", "report_items", "check_base", "version_key", "die"}
            body = [node for node in ast.parse(source.read_text()).body
                    if isinstance(node, ast.FunctionDef) and node.name in names]

            def unexpected_load(*_):
                raise AssertionError("an invalid base must not load profile data")

            with TemporaryDirectory() as directory:
                root = Path(directory)
                scope = dict(REPORTS=root, json=json, re=re, load=unexpected_load)
                exec(compile(ast.Module(body=body, type_ignores=[]), str(source), "exec"), scope)
                for base in ("2.0", "3.0"):
                    with self.subTest(base=base):
                        (root / "2.0.json").write_text(json.dumps({"base": base}))
                        with self.assertRaisesRegex(SystemExit, "a report of 2.0 needs an older release"):
                            scope["open_items"]("2.0")
        finally:
            guarded = False
