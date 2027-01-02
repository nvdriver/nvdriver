from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import extract_nvoc_methods as nvoc  # noqa: E402


class ExtractTests(unittest.TestCase):
    def test_timeouts_are_reported_and_next_source_is_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "src/nvidia/generated"
            sources.mkdir(parents=True)
            for name in ("a", "b", "c"):
                (sources / f"g_{name}_nvoc.c").write_text(
                    f"static const struct NVOC_EXPORTED_METHOD_DEF __nvoc_exported_method_def_{name}[];")
            ok = subprocess.CompletedProcess([], 0, "__nvoc_exported_method_def_c 1\n1 4 0 0\n", "")
            steps = [subprocess.TimeoutExpired("gcc", 120), ok,
                     subprocess.TimeoutExpired("probe", 30), ok, ok]
            with patch.object(nvoc, "makefile_flags", return_value=[]), \
                    patch.object(subprocess, "run", side_effect=steps) as run:
                methods, failed = nvoc.extract(root, root)
        self.assertEqual([call.kwargs["timeout"] for call in run.call_args_list], [120, 120, 30, 120, 30])
        self.assertEqual(failed, [("g_a_nvoc.c", "compile timed out after 120 seconds"),
                                  ("g_b_nvoc.c", "probe timed out after 30 seconds")])
        self.assertEqual([row["class"] for row in methods], ["c"])

    def test_partial_probe_is_rejected_and_shared_ids_stay_class_scoped(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "src/nvidia/generated"
            sources.mkdir(parents=True)
            (sources / "g_shared_nvoc.c").write_text("".join(
                f"static const struct NVOC_EXPORTED_METHOD_DEF __nvoc_exported_method_def_{cls}[];\n"
                for cls in ("a", "b")
            ))
            complete = "__nvoc_exported_method_def_a 1\n7 4 0 0\n__nvoc_exported_method_def_b 1\n7 8 0 0\n"
            for output, valid in (
                (complete, True),
                ("a 7 4 0 0\n", False),
                (complete.rsplit("7 8 0 0", 1)[0], False),
                (complete.replace("__nvoc_exported_method_def_b", "__nvoc_exported_method_def_a"), False),
            ):
                with self.subTest(output=output), patch.object(nvoc, "makefile_flags", return_value=[]), \
                        patch.object(subprocess, "run", side_effect=[
                            subprocess.CompletedProcess([], 0, "", ""),
                            subprocess.CompletedProcess([], 0, output, ""),
                        ]):
                    methods, failed = nvoc.extract(root, root)
                    if valid:
                        self.assertFalse(failed)
                        self.assertEqual({key: rows[0]["size"] for key, rows in nvoc.by_key(methods).items()},
                                         {("a", 7): 4, ("b", 7): 8})
                    else:
                        self.assertFalse(methods)
                        self.assertEqual(len(failed), 1)
