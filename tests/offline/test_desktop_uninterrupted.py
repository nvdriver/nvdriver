"""tools/desktop_release.sh: nv_rs_publish replaces a file in one rename, and after nv_rs_finish_uninterrupted the
script runs to its end through Ctrl+C, SIGTERM, a closed terminal and a reader that went away, with its output in a
log."""
import os
from pathlib import Path
import shlex
import stat
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]
DESKTOP_RELEASE = ROOT / "tools/desktop_release.sh"


def bash(body, **kwargs):
    script = f"set -euo pipefail\nsource {shlex.quote(str(DESKTOP_RELEASE))}\n{body}\n"
    return subprocess.run(["bash", "-c", script], text=True, timeout=30, **kwargs)


class PublishTests(unittest.TestCase):
    def test_new_content_and_mode_without_a_leftover_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "42_nvidia_rs"
            target.write_text("old\n")
            old_inode = target.stat().st_ino
            q = shlex.quote(str(target))
            result = bash(f'printf "new\\n" > "$(nv_rs_staged {q})"\nnv_rs_publish {q} 0755', capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(target.read_text(), "new\n")
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o755)
            # A rename, not a rewrite in place: a reader holding the old file keeps reading the old content.
            self.assertNotEqual(target.stat().st_ino, old_inode)
            self.assertEqual(sorted(os.listdir(tmp)), ["42_nvidia_rs"])

    def test_the_staged_copy_is_hidden_beside_the_file(self):
        result = bash("nv_rs_staged /etc/grub.d/42_nvidia_rs; nv_rs_staged /etc/runit/core-services/nvidia-rs-boot.sh",
                      capture_output=True)
        self.assertEqual(result.stdout.splitlines(),
                         ["/etc/grub.d/.42_nvidia_rs.new", "/etc/runit/core-services/.nvidia-rs-boot.sh.new"])

    def test_a_failed_write_stops_the_script_with_the_file_unchanged(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "nvidia-rs-boot.sh"
            target.write_text("old\n")
            q = shlex.quote(str(target))
            # The renderer fails half way, after part of the new content is written.
            result = bash(f'{{\n    echo part\n    false\n    echo rest\n}} > "$(nv_rs_staged {q})"\n'
                          f"nv_rs_publish {q} 0755\necho published", capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("published", result.stdout)
            self.assertEqual(target.read_text(), "old\n")

    def test_a_failed_rename_is_reported(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "42_nvidia_rs"
            # No staged copy: nothing to publish.
            result = bash(f"nv_rs_publish {shlex.quote(str(target))} 0755 || echo status=$?", capture_output=True)
            self.assertIn("status=1", result.stdout)
            self.assertFalse(target.exists())


class FinishUninterruptedTests(unittest.TestCase):
    def test_signals_are_ignored_by_the_script_and_its_commands(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            result = bash(
                f"nv_rs_finish_uninterrupted {shlex.quote(str(log))}\n"
                "kill -INT $$; kill -TERM $$; kill -HUP $$\n"
                # a command the script starts inherits the ignored signals
                "bash -c 'kill -INT $$; kill -TERM $$; kill -HUP $$; echo child-finished'\n"
                "echo script-finished\n"
                "echo to-stderr >&2",
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("child-finished", result.stdout)
            self.assertIn("script-finished", result.stdout)
            # Standard error stays standard error, and both reach the log.
            self.assertIn("to-stderr", result.stderr)
            self.assertNotIn("to-stderr", result.stdout)
            text = log.read_text()
            for line in ("ignores Ctrl+C", "child-finished", "script-finished", "to-stderr"):
                self.assertIn(line, text)

    def test_a_reader_that_went_away_does_not_stop_the_script(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "run.log"
            done = Path(tmp) / "done"
            # The terminal or SSH session closes: writes to the script's original output fail. Under set -e an echo
            # that failed would stop the script; tee -p keeps writing the log instead.
            process = subprocess.Popen(
                ["bash", "-c",
                 f"set -euo pipefail\nsource {shlex.quote(str(DESKTOP_RELEASE))}\n"
                 f"nv_rs_finish_uninterrupted {shlex.quote(str(log))}\n"
                 "sleep 0.5\n"
                 "for i in $(seq 1 2000); do echo line-$i; echo err-$i >&2; done\n"
                 f"touch {shlex.quote(str(done))}\n"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            process.stdout.close()
            process.stderr.close()
            self.assertEqual(process.wait(timeout=30), 0)
            self.assertTrue(done.exists())
            # tee keeps the log after the script has ended; wait for it to catch up.
            for _ in range(100):
                text = log.read_text()
                if "line-2000" in text and "err-2000" in text:
                    break
                time.sleep(0.05)
            self.assertIn("line-2000", text)
            self.assertIn("err-2000", text)


if __name__ == "__main__":
    unittest.main()
