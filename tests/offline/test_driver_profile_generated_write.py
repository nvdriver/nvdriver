"""Exercise the generated-file publication block with a synthetic write failure."""

import ast
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import driver_profile as profile


class GeneratedWriteTests(unittest.TestCase):
    def test_failed_publication_preserves_previous_generated_file(self):
        source = Path(profile.__file__)
        tree = ast.parse(source.read_text())
        generate = next(node for node in tree.body
                        if isinstance(node, ast.FunctionDef) and node.name == "generate_locked")
        publication = next(node for node in generate.body
                           if isinstance(node, ast.For) and ast.unparse(node.iter) == "stale")
        code = compile(ast.Module(body=[publication], type_ignores=[]), str(source), "exec")
        with TemporaryDirectory() as directory:
            root = Path(directory)
            destination = root / "profile.rs"
            previous = b"previous profile\n"
            destination.write_bytes(previous)
            destination.chmod(0o644)

            real_fdopen = profile.os.fdopen
            injected = []

            class PartialStream:
                def __init__(self, stream):
                    self.stream = stream

                def __enter__(self):
                    return self

                def __exit__(self, *exc):
                    self.stream.close()
                    return False

                def write(self, text):
                    self.stream.write(text[:4])
                    self.stream.flush()
                    injected.append(True)
                    raise OSError("synthetic write failure")

            def partial_fdopen(fd, mode="r", *args, **kwargs):
                return PartialStream(real_fdopen(fd, mode, *args, **kwargs))

            scope = dict(ROOT=root, stale=[destination], rendered={destination: "replacement"},
                         write_whole=profile.write_whole)
            with patch.object(profile.os, "fdopen", partial_fdopen), \
                    self.assertRaises(OSError):
                exec(code, scope)
            self.assertEqual(injected, [True])
            self.assertEqual(destination.read_bytes(), previous)
            self.assertEqual(list(root.iterdir()), [destination])
            with patch.object(profile.os, "replace", side_effect=OSError("synthetic rename failure")), \
                    self.assertRaises(OSError):
                exec(code, scope)
            self.assertEqual(destination.read_bytes(), previous)
            self.assertEqual(list(root.iterdir()), [destination])
            exec(code, scope)
            self.assertEqual(destination.read_text(), "replacement")
            self.assertEqual(destination.stat().st_mode & 0o777, 0o644)
