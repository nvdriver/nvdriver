"""A name given to tools/test_kernel_unit.sh must select a kernel unit test."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
TESTS = """
#[test] fn gsp_boot() {}
#[test] fn gsp_reset() {}
#[test] fn uvm_map() {}
#[test] #[ignore] fn slow_scan() {}
"""


class TestKernelUnitSelection(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        rustc = shutil.which(os.environ.get("RUSTC", "rustc"))
        if rustc is None:
            raise unittest.SkipTest("requires rustc (or RUSTC)")
        temporary = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temporary.cleanup)
        cls.tree = Path(temporary.name)
        (cls.tree / "tools").mkdir()
        shutil.copy(ROOT / "tools/test_kernel_unit.sh", cls.tree / "tools")
        # A small test binary stands in for the kernel crate; its argument handling is the real libtest.
        (cls.tree / "tests.rs").write_text(TESTS)
        # From ROOT, so that rustup picks the pinned toolchain.
        subprocess.run(
            [rustc, "--edition=2024", "--test", str(cls.tree / "tests.rs"), "-o", str(cls.tree / "prebuilt")],
            cwd=ROOT, check=True, capture_output=True, timeout=120,
        )
        (cls.tree / "tools/host_rlib_env.sh").write_text("RUSTC=./rustc HOST_RLIB_DIR=.\n")
        fake_rustc = cls.tree / "rustc"
        fake_rustc.write_text('#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\ncp prebuilt "$2"\n')
        fake_rustc.chmod(0o755)

    def run_script(self, *args):
        return subprocess.run(
            ["sh", "tools/test_kernel_unit.sh", *args],
            cwd=self.tree, env=dict(os.environ, CC="true"),
            capture_output=True, text=True, check=False, timeout=60,
        )

    def test_name_that_selects_nothing_is_refused(self):
        for args, name in (
            (["no_such_test"], "no_such_test"),
            (["gsp_boot", "no_such_test"], "no_such_test"),
            (["gsp_*"], "gsp_*"),  # names are substrings, not patterns
            (["tool*"], "tool*"),  # nor file names
            (["gsp_boot uvm_map"], "gsp_boot uvm_map"),
            (["--exact", "gsp"], "gsp"),
            (["gsp", "--exact"], "gsp"),
            (["gsp_boot", "--ignored"], "gsp_boot"),
            (["--skip", "gsp", "gsp_boot"], "gsp_boot"),
            (["--skip=gsp", "uvm", "gsp_boot"], "gsp_boot"),
        ):
            with self.subTest(args=args):
                result = self.run_script(*args)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertEqual(result.stderr, f"error: no kernel unit test matches '{name}'\n")
                self.assertNotIn("test result:", result.stdout)

    def test_matching_selection_runs(self):
        for args, passed in (
            (["gsp"], 2),
            (["gsp_boot", "uvm_map"], 2),
            (["--exact", "gsp_boot"], 1),
            (["gsp_boot", "--exact"], 1),
            (["slow_scan", "--ignored"], 1),
            (["slow_scan", "--include-ignored"], 1),
            (["gsp", "--skip", "reset"], 1),
            (["--skip", "no_such_test"], 3),
            (["--format", "pretty", "--color", "never", "uvm"], 1),
            (["--nocapture"], 3),
        ):
            with self.subTest(args=args):
                result = self.run_script(*args)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"test result: ok. {passed} passed;", result.stdout)

    def test_list_and_full_run_still_work(self):
        result = self.run_script("gsp", "--list")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("2 tests, 0 benchmarks", result.stdout)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("kernel unit tests: 4 of 4 run", result.stdout)


if __name__ == "__main__":
    unittest.main()
