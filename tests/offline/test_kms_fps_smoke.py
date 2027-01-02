"""Offline: tools/kms_fps_smoke.sh classifies kmscube timeout, interrupt, pass and fail from a stub binary."""
import os
import stat
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "kms_fps_smoke.sh"


def run_smoke(stub, frames="2", min_fps="1"):
    with tempfile.TemporaryDirectory() as tmp:
        bindir = Path(tmp) / "bin"
        bindir.mkdir()
        kmscube = bindir / "kmscube"
        kmscube.write_text(stub)
        kmscube.chmod(kmscube.stat().st_mode | stat.S_IEXEC)
        env = os.environ.copy()
        env["PATH"] = str(bindir) + os.pathsep + env.get("PATH", "")
        env["TMPDIR"] = tmp
        return subprocess.run(
            ["sh", str(SCRIPT), "/dev/dri/card0", frames, min_fps, "none"],
            capture_output=True, text=True, timeout=30, env=env)


class KmsFpsSmokeTests(unittest.TestCase):
    def test_a_complete_run_passes(self):
        result = run_smoke("#!/bin/sh\necho 'Rendered 2 frames in 0.010000 sec (200.000000 fps)'\n")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("PASS:", result.stdout)

    def test_user_interrupt_is_a_failed_smoke(self):
        result = run_smoke(
            "#!/bin/sh\necho 'Rendered 1 frames in 0.010000 sec (100.000000 fps)'\n"
            "echo 'user interrupted!'\n")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("user input", result.stdout)
        self.assertNotIn("PASS:", result.stdout)

    def test_stdin_is_open_and_never_readable(self):
        # kmscube polls its stdin before the first commit and stops when it is readable
        result = run_smoke(
            "#!/bin/sh\npython3 -c 'import select, sys; sys.exit(bool(select.select([0], [], [], 0.2)[0]))' ||"
            " { echo 'user interrupted!'; exit 0; }\n"
            "echo 'Rendered 2 frames in 0.010000 sec (200.000000 fps)'\n")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_a_rate_that_is_no_number_fails(self):
        for rate in ("inf", "nan", "-nan"):
            result = run_smoke(f"#!/bin/sh\necho 'Rendered 2 frames in 0.000000 sec ({rate} fps)'\n")
            self.assertEqual(result.returncode, 1, rate + result.stdout + result.stderr)
            self.assertIn("no frame rate", result.stdout)

    def test_bad_numbers_are_refused_before_kmscube_runs(self):
        for frames, min_fps in (("300", "29.5"), ("300", "0"), ("x", "30")):
            result = run_smoke("#!/bin/sh\necho started\n", frames=frames, min_fps=min_fps)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("whole numbers", result.stdout)
            self.assertNotIn("started", result.stdout)

    def test_timeout_exits_2(self):
        result = run_smoke("#!/bin/sh\ntrap '' TERM\nsleep 30\n", frames="1", min_fps="1")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("did not render", result.stdout)

    def test_a_kmscube_killed_before_the_deadline_is_no_timeout(self):
        result = run_smoke("#!/bin/sh\nkill -KILL $$\n")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("kmscube exit 137", result.stdout)

    def test_a_kmscube_killed_just_before_the_deadline_is_no_timeout(self):
        result = run_smoke("#!/bin/sh\nsleep 9.5\nkill -KILL $$\n", frames="1", min_fps="2")  # deadline: 10 s
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("kmscube exit 137", result.stdout)

    def test_sigterm_to_the_script_stops_kmscube_first(self):
        with tempfile.TemporaryDirectory() as tmp:
            kmscube, pidfile = Path(tmp) / "kmscube", Path(tmp) / "pid"
            kmscube.write_text(f"#!/bin/sh\necho $$ >'{pidfile}.new'\nmv '{pidfile}.new' '{pidfile}'\nexec sleep 30\n")
            kmscube.chmod(0o755)
            env = {**os.environ, "PATH": tmp + os.pathsep + os.environ.get("PATH", ""), "TMPDIR": tmp}
            with subprocess.Popen(["sh", str(SCRIPT), "/dev/dri/card0", "300", "10", "none"],
                                  stdout=subprocess.PIPE, text=True, env=env) as script:
                deadline = time.monotonic() + 10
                while not pidfile.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                pid = int(pidfile.read_text())
                script.terminate()
                out, _ = script.communicate(timeout=20)
            self.assertEqual(script.returncode, 1, out)
            self.assertIn("interrupted", out)
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)


if __name__ == "__main__":
    unittest.main()
