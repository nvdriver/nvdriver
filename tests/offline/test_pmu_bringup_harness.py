"""An interrupted compile_and_run() ends by the signal and leaves no temporary directory and no process behind."""

import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest

if __package__:
    from . import processes, stop_signals
else:
    import processes
    import stop_signals

# compile_and_run() with a stand-in for the host rlib build, which this test does not need
CALLER = """
import sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
import _pmu_bringup_harness as harness
harness.ROOT = Path(sys.argv[2])
exec(sys.argv[3])
harness.compile_and_run("fn main() {}", "probe")
"""

FAILING_CLEANUP = """
def fail(directory):
    raise PermissionError("cleanup")
harness.tempfile.TemporaryDirectory.cleanup = fail
"""
OWN_HANDLER = """
import os, signal
signal.signal(signal.SIGTERM, lambda *_: os._exit(7))
"""


class InterruptedCompileAndRun(unittest.TestCase):
    def interrupt(self, compiler: str, *, setup: str = "", status: int = -signal.SIGTERM, left: int = 0) -> None:
        """SIGTERM for compile_and_run() while the stand-in goes on, started by this RUSTC script.

        The caller runs `setup` first. It ends with `status` and leaves `left` temporary directories."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "tools").mkdir()
            (root / "tools/ensure_host_rlibs.py").write_text("print('rlibs')\n")
            scratch = root / "scratch"
            scratch.mkdir()
            processes.write_stand_in(root / "stand-in", root)
            rustc = root / "rustc"
            rustc.write_text(f"#!/bin/sh\n{compiler}\n")
            rustc.chmod(0o755)
            caller = subprocess.Popen(
                [sys.executable, "-c", CALLER, str(Path(__file__).parent), str(root), setup],
                env={**os.environ, "TMPDIR": str(scratch), "RUSTC": str(rustc), "TEST_ROOT": str(root),
                     "TEST_APART": "0"},
                preexec_fn=stop_signals.by_default)
            try:
                processes.wait_until((root / "stuck.ready").exists)
                self.assertEqual(len(list(scratch.iterdir())), 1)
                caller.terminate()
                self.assertEqual(caller.wait(20), status)
                self.assertEqual(len(list(scratch.iterdir())), left)
                self.assertFalse(processes.end_by_pid_file(root / "stuck", root), "the child process went on")
            finally:
                caller.kill()
                caller.wait(10)
                processes.end_by_pid_file(root / "stuck", root)

    def test_sigterm_during_the_compile(self):
        self.interrupt('exec "$TEST_ROOT/stand-in"')

    def test_sigterm_during_the_run(self):
        # rustc gets "-o RUNNER" last
        self.interrupt('for runner; do :; done; cp "$TEST_ROOT/stand-in" "$runner"')

    def test_sigterm_when_the_cleanup_fails(self):
        self.interrupt('exec "$TEST_ROOT/stand-in"', setup=FAILING_CLEANUP, left=1)

    def test_own_handler_when_the_cleanup_fails(self):
        self.interrupt('exec "$TEST_ROOT/stand-in"', setup=FAILING_CLEANUP + OWN_HANDLER, status=7, left=1)


if __name__ == "__main__":
    unittest.main()
