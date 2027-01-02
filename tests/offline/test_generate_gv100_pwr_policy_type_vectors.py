import contextlib
import importlib.util
import io
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, call, patch


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "generate_gv100_pwr_policy_type_vectors",
    ROOT / "tools/generate_gv100_pwr_policy_type_vectors.py",
)
generator = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(generator)


class PowerPolicyVectorCheckTest(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        self.original = root / "synthetic-object"
        self.original.touch()
        self.output = root / "synthetic-vectors.txt"
        self.cases = [(0x0A, 1, 0, 0), (0x2A, 2, 1, 1)]
        self.parsed = object()
        elf = MagicMock(elfclass=64)
        elf.__getitem__.side_effect = {"e_machine": "EM_X86_64"}.__getitem__
        stack.enter_context(patch.dict(sys.modules, {
            "elftools.elf.elffile": SimpleNamespace(ELFFile=lambda _: elf),
        }))
        stack.enter_context(patch.multiple(generator, ROOT=root, OUT=self.output))
        stack.enter_context(patch.object(generator, "resolve_580_binary", return_value=self.original))
        stack.enter_context(patch.object(generator, "verify_580_binary"))
        stack.enter_context(patch.object(generator, "require_unicorn"))
        stack.enter_context(patch.object(generator, "load_relocated_rm_object", return_value=self.parsed))
        self.run_case = stack.enter_context(patch.object(generator, "run_case", side_effect=self.cases))
        self.stdout = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
        self.stderr = stack.enter_context(contextlib.redirect_stderr(io.StringIO()))

    def test_check_skip_returns_two_and_preserves_output(self):
        self.original.unlink()
        self.output.write_bytes(b"existing output")
        self.assertEqual(generator.main(["--check"]), 2)
        self.assertIn("SKIP:", self.stderr.getvalue())
        self.assertEqual(self.stdout.getvalue(), "")
        self.run_case.assert_not_called()
        self.assertEqual(self.output.read_bytes(), b"existing output")

    def test_check_match_returns_zero_without_writing(self):
        expected = generator.render(self.cases)
        self.output.write_text(expected)
        with patch.object(Path, "write_text", side_effect=AssertionError("check must not write")):
            self.assertEqual(generator.main(["--check"]), 0)
        self.assertIn("vectors match:", self.stdout.getvalue())
        self.assertEqual(self.stderr.getvalue(), "")
        self.assertEqual(self.run_case.call_args_list, [call(self.parsed, 0x0A), call(self.parsed, 0x2A)])
        self.assertEqual(self.output.read_text(), expected)

    def test_check_stale_and_missing_outputs_fail_without_writing(self):
        for existing in (b"stale output", None):
            with self.subTest(existing=existing):
                if existing is not None:
                    self.output.write_bytes(existing)
                else:
                    self.output.unlink()
                self.run_case.side_effect = self.cases
                with self.assertRaisesRegex(SystemExit, "synthetic-vectors.txt differs"):
                    generator.main(["--check"])
                if existing is not None:
                    self.assertEqual(self.output.read_bytes(), existing)
                else:
                    self.assertFalse(self.output.exists())
        self.assertEqual(self.stdout.getvalue(), "")
        self.assertEqual(self.stderr.getvalue(), "")

    def test_failed_second_case_preserves_output_in_write_mode(self):
        self.output.write_bytes(b"existing output")
        self.run_case.side_effect = [self.cases[0], RuntimeError("synthetic case failure")]
        with self.assertRaisesRegex(RuntimeError, "synthetic case failure"):
            generator.main([])
        self.assertEqual(self.output.read_bytes(), b"existing output")


if __name__ == "__main__":
    unittest.main()
