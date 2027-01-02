"""Verify publication modes by executing only the extracted writer."""

import ast
import os
from pathlib import Path
import shutil
import sys
import tempfile
import unittest


class GeneratedModeTests(unittest.TestCase):
    def test_creation_respects_umask_and_replacement_preserves_mode(self):
        guarded = True

        def block_processes(event, _args):
            if guarded and (event == "subprocess.Popen" or event.startswith(
                ("os.exec", "os.spawn", "os.posix_spawn", "os.fork", "os.system", "os.startfile", "pty.spawn")
            )):
                raise AssertionError(f"unexpected process event: {event}")

        sys.addaudithook(block_processes)
        try:
            source = Path(__file__).resolve().parents[2] / "tools/driver_profile.py"
            tree = ast.parse(source.read_text())
            writer = next(node for node in tree.body
                          if isinstance(node, ast.FunctionDef) and node.name == "write_whole")
            scope = dict(Path=Path, os=os, shutil=shutil, tempfile=tempfile)
            exec(compile(ast.Module(body=[writer], type_ignores=[]), str(source), "exec"), scope)
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                fresh, existing, report = (root / name for name in ("fresh.rs", "existing.rs", "report.json"))
                text = "synthetic α\r\n"
                existing.write_bytes(b"previous")
                existing.chmod(0o664)
                umask = os.umask(0o027)
                try:
                    scope["write_whole"](fresh, text, create_mode=0o666)
                    scope["write_whole"](existing, text, create_mode=0o666)
                    scope["write_whole"](report, text)
                finally:
                    os.umask(umask)
                for path, mode in ((fresh, 0o640), (existing, 0o664), (report, 0o600)):
                    self.assertEqual(path.stat().st_mode & 0o777, mode)
                    self.assertEqual(path.read_bytes(), text.encode())
        finally:
            guarded = False
