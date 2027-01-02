# SPDX-License-Identifier: MIT
"""Exercise captured benchmark diagnostics on timeout and failure."""

from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace
import unittest
from unittest import mock

TOOLS_DIR = Path(__file__).resolve().parents[2] / "tools"
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import _bench_subprocess as bench  # noqa: E402


class BenchSubprocessDiagnosticsTests(unittest.TestCase):
    def setUp(self):
        self.proc = mock.Mock(returncode=23)
        self.proc.stdin = None
        self.proc.stdout = mock.Mock(closed=False)
        self.proc.stderr = mock.Mock(closed=False)
        self.selector = mock.MagicMock()
        patches = (
            mock.patch.object(bench.subprocess, "Popen", return_value=self.proc),
            mock.patch.object(bench.selectors, "DefaultSelector", return_value=self.selector),
            mock.patch.object(bench.os, "set_blocking"),
            mock.patch.object(bench.os, "read"),
            mock.patch.object(bench, "_wait_leader_unreaped", return_value=True),
            mock.patch.object(bench, "_terminate_process_group"),
        )
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

        self.selector.__enter__.return_value = self.selector
        self.out = SimpleNamespace(fd=10, data="stdout", fileobj=self.proc.stdout)
        self.err = SimpleNamespace(fd=11, data="stderr", fileobj=self.proc.stderr)

    def run_bench(self):
        bench.run_in_process_group(
            ["synthetic-bench"], timeout=8, stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )

    def assert_both_streams_registered(self):
        self.assertEqual(
            self.selector.register.call_args_list,
            [
                mock.call(self.proc.stdout, bench.selectors.EVENT_READ, "stdout"),
                mock.call(self.proc.stderr, bench.selectors.EVENT_READ, "stderr"),
            ],
        )

    def test_timeout_preserves_partial_text_and_original_timeout(self):
        self.selector.get_map.return_value = True
        self.selector.select.side_effect = [[(self.out, 1), (self.err, 1)], [(self.out, 1)], []]
        bench.os.read.side_effect = [b"caf\xc3", b"error: \xe2", b"\xa9"]

        with self.assertRaises(subprocess.TimeoutExpired) as caught:
            self.run_bench()

        self.assertEqual(caught.exception.cmd, ["synthetic-bench"])
        self.assertEqual(caught.exception.timeout, 8)
        self.assertEqual(caught.exception.stdout, "café")
        self.assertEqual(caught.exception.stderr, "error: \ufffd")
        self.assert_both_streams_registered()
        bench._terminate_process_group.assert_called_once()
        self.assertIs(bench._terminate_process_group.call_args.args[0], self.proc)

    def test_nonzero_exit_preserves_status_and_diagnostics(self):
        self.selector.get_map.side_effect = [True, True, False]
        events = [(self.out, 1), (self.err, 1)]
        self.selector.select.side_effect = [events, events]
        bench.os.read.side_effect = [b"partial", b"failure", b"", b""]

        with self.assertRaises(subprocess.CalledProcessError) as caught:
            self.run_bench()

        self.assertEqual(caught.exception.returncode, 23)
        self.assertEqual(caught.exception.stdout, "partial")
        self.assertEqual(caught.exception.stderr, "failure")
        self.assert_both_streams_registered()
        self.proc.wait.assert_called_once_with()
        bench._terminate_process_group.assert_not_called()


class BenchSubprocessTerminationTests(unittest.TestCase):
    def test_output_written_during_sigterm_reaches_timeout(self):
        child = (
            "import signal, sys, time\n"
            "def on_term(*_):\n"
            "    sys.stderr.write('on-term\\n'); sys.stderr.flush()\n"
            "    sys.exit(0)\n"
            "signal.signal(signal.SIGTERM, on_term)\n"
            "sys.stderr.write('before\\n'); sys.stderr.flush()\n"
            "time.sleep(60)\n"
        )
        with self.assertRaises(subprocess.TimeoutExpired) as caught:
            bench.run_in_process_group([sys.executable, "-c", child], timeout=5, stderr=subprocess.PIPE)
        self.assertEqual(caught.exception.stderr, "before\non-term\n")

    def test_captured_output_keeps_only_the_newest_bytes(self):
        child = (
            "import sys\n"
            f"sys.stdout.write('a' * {bench.DIAG_BYTES}); sys.stdout.write('tail')\n"
            "sys.exit(3)\n"
        )
        with self.assertRaises(subprocess.CalledProcessError) as caught:
            bench.run_in_process_group([sys.executable, "-c", child], timeout=30, stdout=subprocess.PIPE)
        self.assertEqual(len(caught.exception.output), bench.DIAG_BYTES)
        self.assertTrue(caught.exception.output.endswith("tail"))


if __name__ == "__main__":
    unittest.main()
