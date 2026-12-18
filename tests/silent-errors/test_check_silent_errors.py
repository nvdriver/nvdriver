#!/usr/bin/env python3
"""Fixture tests for tools/check_silent_errors.py.

Each fixture marks the lines that must be reported with an `expect Rn` comment;
every other line must stay quiet.
"""
import importlib.util
import json
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TOOL = ROOT / "tools" / "check_silent_errors.py"
FIXTURES = HERE / "fixtures"

spec = importlib.util.spec_from_file_location("check_silent_errors", TOOL)
cse = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cse)


def expected(path):
    return sorted((i, m.group(1)) for i, line in enumerate(path.read_text().split("\n"), 1)
                  for m in re.finditer(r"expect (R\d)", line))


def found(path):
    return sorted((line, rule) for _, line, rule, _, _ in cse.scan([str(path)]))


def run(*args):
    return subprocess.run([sys.executable, str(TOOL), *args], capture_output=True, text=True)


class FixtureTests(unittest.TestCase):
    def check(self, name, nonempty):
        path = FIXTURES / name
        want = expected(path)
        self.assertEqual(bool(want), nonempty, f"{name}: fixture markers")
        self.assertEqual(found(path), want)

    def test_r1_pass(self):
        self.check("r1_pass.c", False)

    def test_r1_fail(self):
        self.check("r1_fail.c", True)

    def test_r2_pass(self):
        self.check("r2_pass.c", False)

    def test_r2_fail(self):
        self.check("r2_fail.c", True)

    def test_r3_pass(self):
        self.check("r3_pass.c", False)

    def test_r3_fail_reports_wrapper_once(self):
        self.check("r3_fail.c", True)

    def test_silent_ok(self):
        self.check("silent_ok.c", True)

    def test_r4(self):
        self.check("r4.rs", True)


class CliTests(unittest.TestCase):
    def test_exit_codes(self):
        self.assertEqual(run(str(FIXTURES / "r1_pass.c")).returncode, 0)
        r = run(str(FIXTURES / "r2_fail.c"))
        self.assertEqual(r.returncode, 1)
        self.assertRegex(r.stdout, r"r2_fail\.c:3: R2 ")
        self.assertIn("R1=0, R2=5, R3=0, R4=0; 5 fatal", r.stdout)

    def test_r4_is_warning_unless_strict(self):
        rs = str(FIXTURES / "r4.rs")
        self.assertEqual(run(rs).returncode, 0)
        self.assertIn("R4 (warning)", run(rs).stdout)
        self.assertEqual(run("--strict", rs).returncode, 1)

    def test_unbalanced_is_parse_error(self):
        with tempfile.TemporaryDirectory() as d:
            bad = pathlib.Path(d) / "bad.c"
            bad.write_text("static void f(void)\n{\n")
            self.assertEqual(run(str(bad)).returncode, 2)

    def test_baseline_is_a_multiset(self):
        with tempfile.TemporaryDirectory() as d:
            base = pathlib.Path(d) / "base.json"
            src = pathlib.Path(d) / "dup.c"
            src.write_text("void f(void)\n{\n\t(void)kms_rm_alloc(1);\n\t(void)kms_rm_alloc(1);\n}\n")
            self.assertEqual(run("--write-baseline", str(base), str(src)).returncode, 0)
            entries = json.loads(base.read_text())
            self.assertEqual(len(entries), 2)
            self.assertEqual(entries[0]["text"], "(void)kms_rm_alloc(1);")
            self.assertEqual(run("--baseline", str(base), str(src)).returncode, 0)
            src.write_text(src.read_text().replace("}\n", "\t(void)kms_rm_alloc(1);\n}\n"))
            r = run("--baseline", str(base), str(src))
            self.assertEqual(r.returncode, 1)
            self.assertIn("2 baselined", r.stdout)


if __name__ == "__main__":
    unittest.main()
