"""Offline behavioral checks for the VFIO guest post-command block.

No QEMU, guest, module, sysfs or GPU access.  The generated shell is executed
under /bin/sh with stub commands that only append to a log file.  A nonzero
workload RC must defer unbind, rmmod and poweroff and idle until the caller's
external QEMU deadline; a zero RC must keep the normal teardown path.
"""

import importlib.util
import os
import pathlib
import shutil
import signal
import subprocess
import tempfile
import types
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "vm" / "run_vfio_guest.py"


def load():
    spec = importlib.util.spec_from_file_location("run_vfio_guest_postcommand", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


VFIO = load()

# Same shape as the generated rust unload block, with log-only commands so the
# control flow around it can be observed without touching a host driver.
UNLOAD_BLOCK = "\n".join((
    'for bdf in $GPU_BDF_LIST; do echo "UNBIND $bdf" >> "$LOG"; done',
    'if rmmod nvidia_rs; then echo "NV_RS_VFIO_RMMOD_OK" >> "$LOG"; '
    'else echo "NV_RS_VFIO_RMMOD_FAIL" >> "$LOG"; fi',
))

PRELUDE = """\
LOG=${VFIO_POST_LOG:?VFIO_POST_LOG must name the command log}
rmmod() { printf '%s\\n' "RMMOD $*" >> "$LOG"; return 0; }
dmesg() { printf '%s\\n' "DMESG $*" >> "$LOG"; }
sync() { :; }
poweroff() { printf '%s\\n' "POWEROFF" >> "$LOG"; }
GPU_BDF_LIST="0000:02:00.0"
"""


class GeneratedShellContract(unittest.TestCase):
    def test_helper_emits_marker_and_idle_loop(self):
        block = VFIO.build_post_command_block(UNLOAD_BLOCK)
        self.assertIn(VFIO.TEARDOWN_DEFERRED_MARKER, block)
        self.assertIn('if [ "$RC" -ne 0 ]', block)
        self.assertIn("while :; do", block)


@unittest.skipUnless(os.name == "posix", "requires a POSIX /bin/sh")
class GeneratedPostCommand(unittest.TestCase):
    def _run(self, rc, timeout):
        tmp = tempfile.mkdtemp(prefix="vfio-post.")
        self.addCleanup(shutil.rmtree, tmp, True)
        # A directory name with spaces proves the log path reaches the shell
        # through the environment, not through unquoted source injection.
        log_dir = os.path.join(tmp, "log dir with spaces")
        os.mkdir(log_dir)
        log = os.path.join(log_dir, "commands.log")
        script = os.path.join(tmp, "post.sh")
        body = ("#!/bin/sh\n" + PRELUDE + f"RC={rc}\n"
                + VFIO.build_post_command_block(UNLOAD_BLOCK))
        with open(script, "w", encoding="utf-8", newline="\n") as f:
            f.write(body)
        os.chmod(script, 0o755)
        env = dict(os.environ, VFIO_POST_LOG=log)
        proc = subprocess.Popen(["sh", script], stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True,
                                start_new_session=True, env=env)
        try:
            out, err = proc.communicate(timeout=timeout)
            finished = True
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            # The killed group may already have written the deferral marker.
            # Keep it: communicate() drains the pipes before returning.
            out, err = proc.communicate(timeout=10)
            finished = False
        commands = ""
        if os.path.exists(log):
            with open(log, encoding="utf-8") as f:
                commands = f.read()
        return types.SimpleNamespace(finished=finished, returncode=proc.returncode,
                                     commands=commands, stdout=out, stderr=err)

    def test_nonzero_rc_defers_every_teardown_step(self):
        res = self._run(7, timeout=5.0)
        self.assertFalse(res.finished, "guest must idle until the external deadline")
        self.assertIn(f"{VFIO.TEARDOWN_DEFERRED_MARKER} rc=7", res.stdout)
        self.assertNotIn("UNBIND", res.commands)
        self.assertNotIn("RMMOD", res.commands)
        self.assertNotIn("POWEROFF", res.commands)

    def test_zero_rc_keeps_normal_unload_and_poweroff(self):
        res = self._run(0, timeout=10.0)
        self.assertTrue(res.finished)
        self.assertEqual(res.returncode, 0)
        self.assertNotIn(VFIO.TEARDOWN_DEFERRED_MARKER, res.stdout)
        self.assertIn("UNBIND 0000:02:00.0", res.commands)
        self.assertIn("RMMOD nvidia_rs", res.commands)
        self.assertIn("POWEROFF", res.commands)


if __name__ == "__main__":
    unittest.main()
