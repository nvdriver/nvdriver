"""Check paired timing validation without building or running a benchmark."""
import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import bench_map_accounting as bench

try:
    from git_isolation import isolate_git_env
except ImportError:
    from tests.offline.git_isolation import isolate_git_env


class BenchMapAccountingComparisonTests(unittest.TestCase):
    def test_incomplete_candidate_batch_is_not_compared(self):
        for count in (0, 10, 12):
            with self.subTest(count=count), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "ledger.rs").write_bytes(b"synthetic candidate")
                with (
                    mock.patch.object(sys, "argv", ["bench", "base", "--pairs", "1"]),
                    mock.patch.object(bench, "ROOT", root),
                    mock.patch.object(bench, "SOURCE", "ledger.rs"),
                    mock.patch.object(bench.os, "sched_getaffinity", return_value={0}, create=True),
                    mock.patch.object(bench.os, "sched_setaffinity", create=True),
                    mock.patch.object(bench, "run_in_process_group"),
                    mock.patch.object(bench.subprocess, "check_output",
                                      side_effect=["base\n", b"synthetic baseline", "1\n" * 11, "2\n" * count]),
                    mock.patch.object(bench.statistics, "median") as median,
                ):
                    with self.assertRaisesRegex(
                        SystemExit, f"candidate, records=1, mode=refund, pair=1: expected 11 timed batches, got {count}"
                    ):
                        bench.main()
                median.assert_not_called()

    def test_zero_pairs_rejected_before_starting_any_process(self):
        with (
            mock.patch.object(sys, "argv", ["bench", "base", "--pairs", "0"]),
            mock.patch.object(bench.subprocess, "check_output") as run,
        ):
            with self.assertRaises(SystemExit) as error:
                bench.main()
        self.assertEqual(error.exception.code, 2)
        run.assert_not_called()


class BenchMapAccountingBaselineTests(unittest.TestCase):
    """Real git objects as the baseline; compilation and timing are stubbed."""

    def setUp(self):
        isolate_git_env(self)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.git("init", "-q")
        (self.root / "ledger.rs").write_text("synthetic ledger\n")
        self.git("add", "ledger.rs")
        self.git("commit", "-qm", "first")
        self.git("tag", "-am", "release", "annotated")
        self.commit = self.git("rev-parse", "HEAD")
        self.git("commit", "-qm", "second", "--allow-empty")

    def git(self, *arguments):
        return subprocess.check_output(
            ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
             "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false", *arguments],
            cwd=self.root, text=True, timeout=bench.GIT_TIMEOUT,
        ).strip()

    def run_bench(self, base_ref):
        """Return the exit status, stdout, stderr and number of compilations."""
        check_output = subprocess.check_output

        def output(command, **options):
            if command[0] == "git":
                return check_output(command, **options)
            return "synthetic rustc\n" if command[0] == "rustc" else "1\n" * 11

        stdout, stderr = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(sys, "argv", ["bench", base_ref, "--pairs", "1"]),
            mock.patch.object(bench, "ROOT", self.root),
            mock.patch.object(bench, "SOURCE", "ledger.rs"),
            mock.patch.object(bench.os, "sched_getaffinity", return_value={0}, create=True),
            mock.patch.object(bench.os, "sched_setaffinity", create=True),
            mock.patch.object(bench, "run_in_process_group") as compile_bench,
            mock.patch.object(bench.subprocess, "check_output", side_effect=output),
            contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr),
        ):
            status = 0
            try:
                bench.main()
            except SystemExit as error:
                status = error.code
        return status, stdout.getvalue(), stderr.getvalue(), compile_bench.call_count

    def test_baseline_that_is_not_one_commit_is_a_usage_error(self):
        for base_ref in ("HEAD^{tree}", "HEAD:ledger.rs", "annotated..HEAD", "^HEAD", "missing"):
            with self.subTest(base_ref=base_ref):
                status, stdout, stderr, compilations = self.run_bench(base_ref)
                self.assertEqual((status, stdout, compilations), (2, "", 0))
                self.assertIn(f"base_ref must resolve to a commit: {base_ref}", stderr)

    def test_report_names_the_baseline_commit(self):
        for base_ref in (self.commit, "HEAD~1", "annotated"):
            with self.subTest(base_ref=base_ref):
                status, stdout, _, _ = self.run_bench(base_ref)
                self.assertEqual(status, 0)
                self.assertEqual(json.loads(stdout)["base"], self.commit)
