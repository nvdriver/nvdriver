import contextlib
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import extract_nvoc_methods as nvoc  # noqa: E402


class ExitStatusTests(unittest.TestCase):
    """0 same, 1 different, 2 not compared: run over trees small enough to compile."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.first = self.tree("first", "{0x20800101u, 8, 0, 0}")

    def tree(self, name, rows, extra=""):
        rm = self.tmp / name / "src/nvidia"
        (rm / "generated").mkdir(parents=True)
        (self.tmp / name / "version.mk").write_text("NVIDIA_VERSION = 580.178.04\n")
        (rm / "Makefile").write_text("CFLAGS += -I generated\n")
        (rm / "generated/g_demo_nvoc.c").write_text(
            "struct NVOC_EXPORTED_METHOD_DEF { unsigned methodId, paramSize, flags, accessRight; };\n"
            "static const struct NVOC_EXPORTED_METHOD_DEF __nvoc_exported_method_def_Demo[] = "
            f"{{ {rows} }};\n{extra}")
        return self.tmp / name

    def run_main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with patch.object(sys, "argv", ["extract_nvoc_methods.py", *map(str, args)]), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            status = nvoc.main()
        return status, out.getvalue(), err.getvalue()

    def test_same_trees_exit_0(self):
        same = self.tree("same", "{0x20800101u, 8, 0, 0}")
        status, out, _ = self.run_main("--root", self.first, "--diff", same)
        self.assertEqual(status, 0, out)
        self.assertIn("added 0, removed 0, changed 0", out)

    def test_each_kind_of_difference_exits_1(self):
        row, new = "{0x20800101u, 8, 0, 0}", "{0x20800102u, 4, 0, 0}"
        for kind, rows in (("changed", "{0x20800101u, 16, 0, 0}"), ("added", f"{row}, {new}"), ("removed", new)):
            with self.subTest(kind):
                status, out, _ = self.run_main("--root", self.first, "--diff", self.tree(kind, rows))
                self.assertIn(f"  {kind}", out)
                self.assertEqual(status, 1)

    def test_a_tree_that_cannot_be_compared_exits_2(self):
        broken = self.tree("broken", "{0x20800101u, 8, 0, 0}", "#error broken\n")
        flags = self.tree("flags", "{0x20800101u, 8, 0, 0}")
        (flags / "src/nvidia/Makefile").write_text("CFLAGS += -I\n")
        for name, args, message in (
                ("missing", ("--diff", self.tmp / "missing"), "no such directory"),
                ("not extracted", ("--diff", broken), "no diff"),
                ("first tree not extracted", ("--root", broken, "--diff", self.first), "nothing written or compared"),
                ("makefile not understood", ("--diff", flags), "without an argument"),
                ("output not written", ("--out", self.tmp / "missing/methods.json"), "No such file")):
            with self.subTest(name):
                status, out, err = self.run_main("--root", self.first, *args)
                self.assertIn(message, out + err)
                self.assertEqual(status, 2)

    def test_extraction_without_diff_exits_0(self):
        status, _, _ = self.run_main("--root", self.first, "--out", self.tmp / "methods.json")
        self.assertEqual(status, 0)
        self.assertIn("20800101", hex(nvoc.json.loads((self.tmp / "methods.json").read_text())[0]["id"]))


class ExtractTests(unittest.TestCase):
    def test_timeouts_are_reported_and_next_source_is_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "src/nvidia/generated"
            sources.mkdir(parents=True)
            for name in ("a", "b", "c"):
                (sources / f"g_{name}_nvoc.c").write_text(
                    f"static const struct NVOC_EXPORTED_METHOD_DEF __nvoc_exported_method_def_{name}[];")
            ok = subprocess.CompletedProcess([], 0, "c 1 4 0 0", "")
            steps = [subprocess.TimeoutExpired("gcc", 120), ok,
                     subprocess.TimeoutExpired("probe", 30), ok, ok]
            with patch.object(nvoc, "makefile_flags", return_value=[]), \
                    patch.object(subprocess, "run", side_effect=steps) as run:
                methods, failed = nvoc.extract(root, root)
        self.assertEqual([call.kwargs["timeout"] for call in run.call_args_list], [120, 120, 30, 120, 30])
        self.assertEqual(failed, [("g_a_nvoc.c", "compile timed out after 120 seconds"),
                                  ("g_b_nvoc.c", "probe timed out after 30 seconds")])
        self.assertEqual([row["class"] for row in methods], ["c"])
