"""Check that the FIFO bitmap and related benchmarks reject nonpositive counts before any setup."""
import contextlib
import io
from pathlib import Path
import runpy
import subprocess
import sys
import unittest
from unittest.mock import patch


TOOLS = Path(__file__).resolve().parents[2] / "tools"
COUNT_OPTIONS = (
    ("bench_fifo_bitmap.py", "--pairs"),
    ("bench_gsp_sections.py", "--pairs"),
    ("bench_mmu_arena_zero.py", "--pairs"),
    ("bench_native_program.py", "--pairs"),
    ("bench_native_program.py", "--baseline-writes"),
    ("bench_uvm_prefetch_cursor.py", "--pairs"),
)


class FirstProcessReached(Exception):
    pass


class BenchmarkCountCliTests(unittest.TestCase):
    def test_nonpositive_counts_fail_before_starting_a_process(self):
        for script, option in COUNT_OPTIONS:
            main = runpy.run_path(str(TOOLS / script))["main"]
            for count in ("0", "-1"):
                with self.subTest(script=script, option=option, count=count):
                    with (patch.object(sys, "argv", [script, "base", option, count]),
                          patch.object(subprocess, "check_output", side_effect=FirstProcessReached) as process,
                          contextlib.redirect_stderr(io.StringIO()) as stderr,
                          self.assertRaises(SystemExit) as failure):
                        main()
                    self.assertEqual(failure.exception.code, 2)
                    self.assertIn(f"{option} must be at least 1", stderr.getvalue())
                    process.assert_not_called()

    def test_count_of_one_passes_argument_validation(self):
        for script, option in COUNT_OPTIONS:
            main = runpy.run_path(str(TOOLS / script))["main"]
            with self.subTest(script=script, option=option):
                with (patch.object(sys, "argv", [script, "base", option, "1"]),
                      patch.object(subprocess, "check_output", side_effect=FirstProcessReached) as process,
                      self.assertRaises(FirstProcessReached)):
                    main()
                self.assertEqual(process.call_args.args[0], ["git", "rev-parse", "base"])
