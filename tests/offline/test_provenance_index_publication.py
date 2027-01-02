import ast
from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import os
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "tools"), str(ROOT)]
import _gpu_bar1_engine_oracle_check as writer
import tools._gpu_bar1_engine_oracle_check as package_writer


class ProvenanceIndexTests(unittest.TestCase):
    def test_partial_write_preserves_previous_index(self):
        with TemporaryDirectory() as tmp:
            index = Path(tmp) / "index.json"
            previous = b'[{"previous":true}]\n'
            index.write_bytes(previous)
            fdopen = os.fdopen

            def failing_fdopen(*args):
                stream = fdopen(*args)
                write = stream.write

                def interrupted(text):
                    write(text[:3])
                    raise OSError("synthetic write interruption")

                stream.write = interrupted
                return stream

            with patch.object(writer.os, "fdopen", side_effect=failing_fdopen):
                with self.assertRaisesRegex(OSError, "synthetic write interruption"):
                    writer.atomic_write_text(index, '[{"new":true}]\n')
            self.assertEqual(index.read_bytes(), previous)
            self.assertEqual(list(Path(tmp).iterdir()), [index])

    def test_index_is_published_only_after_successful_capture(self):
        root = Path(__file__).resolve().parents[2]
        for name in ("gpu_clock_owner_provenance_rea.py", "timer-timeout-provenance-rea.py"):
            source = root / "tools" / name
            tree = ast.parse(source.read_text())
            names = next(ast.literal_eval(node.value) for node in ast.walk(tree)
                         if isinstance(node, ast.Assign)
                         and any(isinstance(target, ast.Name) and target.id == "names"
                                 for target in node.targets))
            code = compile(tree, str(source), "exec")
            for package, failure in (("", "read"), ("", "reset"), ("", None), ("tools", None)):
                with self.subTest(script=name, package=package, failure=failure):
                    process = Mock()
                    replies = [{"result": {}}, {"result": {"structuredContent": {}}}]
                    replies.extend(
                        {"result": {"structuredContent": {"evidence_id": symbol}}}
                        for symbol in names
                    )
                    replies.extend([{"result": {"structuredContent": {}}}] * 2)
                    if failure:
                        replies[2 if failure == "read" else -1] = {
                            "error": {"message": "synthetic capture failure"}
                        }
                    process.stdout.readline.side_effect = [
                        json.dumps({"id": index, **reply})
                        for index, reply in enumerate(replies, 1)
                    ]
                    rows = StringIO("\n".join(json.dumps({"name": symbol, "mapped_entry": "10"})
                                              for symbol in names))
                    config = json.dumps({"mcp": {"servers": {"rea": {
                        "command": "fake-rea", "args": [], "env": {},
                    }}}})
                    previous_index = '{"previous":true}\n'
                    files = {"index.json": previous_index}

                    def write(path, text):
                        files[path.name] = text

                    with (
                        patch.object(Path, "mkdir"),
                        patch.object(Path, "read_text", return_value=config),
                        patch.object(Path, "open", side_effect=[StringIO(), rows]),
                        patch.object(Path, "write_text", autospec=True, side_effect=write),
                        patch.object(package_writer if package else writer, "atomic_write_text", side_effect=write),
                        patch("subprocess.Popen", return_value=process),
                        patch.object(sys, "argv", [str(source), "--foreign-option"] if package else [str(source)]),
                        patch.object(sys, "path", [p for p in sys.path if not package or p != str(ROOT / "tools")]),
                        redirect_stdout(StringIO()),
                    ):
                        if failure:
                            with self.assertRaisesRegex(RuntimeError, "synthetic capture failure"):
                                exec(code, {"__name__": "__main__", "__package__": package})
                            self.assertEqual(files["index.json"], previous_index)
                        else:
                            namespace = {"__name__": "synthetic_capture" if package else "__main__",
                                         "__package__": package}
                            exec(code, namespace)
                            expected = [{"name": symbol, "address": "ram:0x10", "evidence_id": symbol,
                                         "file": str(namespace["OUT"] / f"{symbol}.rea.json")}
                                        for symbol in names]
                            self.assertEqual(files["index.json"], json.dumps(expected, indent=2) + "\n")
