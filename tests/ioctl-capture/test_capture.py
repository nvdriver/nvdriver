"""Exercise the preload writer with a synthetic workload and no GPU I/O."""
from collections import Counter
import errno
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tools/ioctl_capture/nv_ioctl_capture.c"
FIXTURES = Path(__file__).resolve().parent


class CaptureTests(unittest.TestCase):
    def check_capture(self, flags, expect_ring=False):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            shim = work / "capture.so"
            fixture = work / "fixture.so"
            workload = work / "workload"
            trace = work / "trace.jsonl"
            cc = ["cc", "-O2", "-Wall", "-Wextra", "-Werror"]
            probe = ([str(FIXTURES / "uring_probe.c"), "-Wl,--wrap=io_uring_queue_init",
                      "-Wl,--wrap=io_uring_submit_and_wait"] if flags else [])
            subprocess.run(cc + ["-shared", "-fPIC", "-pthread", str(SOURCE), *probe,
                                 "-o", str(shim), "-ldl", *flags], check=True)
            subprocess.run(cc + ["-shared", "-fPIC", str(FIXTURES / "fixture.c"), "-o", str(fixture)], check=True)
            subprocess.run(cc + ["-pthread", str(FIXTURES / "workload.c"), "-o", str(workload), "-ldl"], check=True)
            env = dict(os.environ, NV_CAPTURE_OUT=str(trace), LD_PRELOAD=f"{shim}:{fixture}")
            result = subprocess.run([workload], env=env, timeout=20, capture_output=True, check=True)
            self.assertNotIn(b"NV_CAPTURE_ERROR", result.stderr)
            if expect_ring:
                self.assertNotIn(b"io_uring unavailable", result.stderr)
            if probe and b"io_uring unavailable" not in result.stderr:
                self.assertEqual(result.stderr.count(b"fixture: ring setup"), 1)
                self.assertEqual(result.stderr.count(b"fixture: ring submit"), 24)

            with trace.open() as stream:
                records = [json.loads(line) for line in stream]
            counts = Counter()
            for record in records:
                self.assertEqual(record["dev"], '/dev/nvidia"fixture\\device')
                self.assertEqual(record["rc"], 0)
                value = bytes.fromhex(record["pin"])
                self.assertEqual(record["pin"], record["pout"])
                self.assertEqual(value, value[:1] * len(value))
                counts[(value[0], len(value))] += 1
            self.assertEqual(counts, {(0x11, 16): 1, (0xAA, 65536): 24, (0xBB, 65536): 24,
                                      (0x22, 64): 180, (0xCC, 8): 1})
            trace.unlink()
            result = subprocess.run([workload, "quick-exit"], env=env, timeout=20,
                                    capture_output=True, check=True)
            self.assertNotIn(b"NV_CAPTURE_ERROR", result.stderr)
            if expect_ring:
                self.assertNotIn(b"io_uring unavailable", result.stderr)
            if probe and b"io_uring unavailable" not in result.stderr:
                self.assertEqual(result.stderr.count(b"fixture: ring submit"), 1)
            with trace.open() as stream:
                sizes = [len(bytes.fromhex(json.loads(line)["pin"])) for line in stream]
            self.assertEqual(sizes, [65536, 64])
            trace.unlink()
            result = subprocess.run([workload, "small-only"], env=env, timeout=20,
                                    capture_output=True, check=True)
            self.assertEqual(result.stderr, b"")
            self.assertEqual(len(bytes.fromhex(json.loads(trace.read_text())["pin"])), 4096)
            trace.unlink()
            result = subprocess.run([workload, "small-only"],
                                    env=dict(env, NV_CAPTURE_FIXTURE_SHORT_OUTPUT="1"),
                                    timeout=20, capture_output=True, check=True)
            self.assertIn(b"NV_CAPTURE_ERROR:", result.stderr)
            self.assertEqual(trace.read_text(), "")
            status = work / "status"
            status.touch()
            supervised = dict(env, NV_CAPTURE_STATUS=str(status))
            result = subprocess.run([workload, "small-only"], env=supervised, timeout=5,
                                    capture_output=True, check=True)
            self.assertEqual(result.stderr, b"")
            self.assertEqual(status.read_text(), "NV_CAPTURE_BEGIN\nNV_CAPTURE_OK\n")
            trace.unlink()
            status.write_text("")
            result = subprocess.run([workload, "small-only"],
                                    env=dict(supervised, NV_CAPTURE_FIXTURE_FAIL_STATUS="1"),
                                    timeout=5, capture_output=True, check=True)
            self.assertIn(b"NV_CAPTURE_ERROR:", result.stderr)
            self.assertEqual(status.read_text(), "")
            trace.unlink()
            result = subprocess.run([workload, "incomplete-child"], env=supervised,
                                    timeout=5, capture_output=True, check=True)
            self.assertEqual(result.stderr, b"")
            self.assertEqual(len(trace.read_text().splitlines()), 1)
            self.assertEqual(status.read_text(), "NV_CAPTURE_BEGIN\nNV_CAPTURE_OK\nNV_CAPTURE_BEGIN\n")
            for mode, payloads in (
                ("fork-handlers", [(0x11, 16), (0xdd, 8), (0xee, 8)]),
                ("fork-contended", [(0x11, 16), (0xee, 8), (0x77, 8)]),
                ("exec", [(0x11, 65536), (0x44, 32)]),
            ):
                trace.unlink()
                result = subprocess.run([workload, mode], env=env, timeout=5, capture_output=True, check=True)
                self.assertNotIn(b"NV_CAPTURE_ERROR:", result.stderr)
                records = [json.loads(line) for line in trace.read_text().splitlines()]
                self.assertEqual([row["pout"] for row in records],
                                 [(bytes([tag]) * size).hex() for tag, size in payloads])

            trace.unlink()
            result = subprocess.run([workload, "errno-only"], env=dict(env, NV_CAPTURE_FIXTURE_ERRNO_ONLY="1"),
                                    timeout=5, capture_output=True, check=True)
            self.assertNotIn(b"NV_CAPTURE_ERROR:", result.stderr)
            record = json.loads(trace.read_text())
            self.assertEqual((record["rc"], record["errno"], record["out"]), (-1, errno.EFAULT, ""))
            trace.unlink()
            result = subprocess.run([workload, "oversize"], env=env, timeout=5, capture_output=True, check=True)
            self.assertIn(b"65536-byte capture limit", result.stderr)
            self.assertEqual(trace.read_text(), "")

    def test_sync_capture(self):
        self.check_capture([])

    def test_optional_io_uring_capture(self):
        require_ring = os.environ.get("NV_CAPTURE_TEST_REQUIRE_RING") == "1"
        flags = os.environ.get("NV_CAPTURE_TEST_URING_FLAGS")
        if flags is None:
            try:
                flags = subprocess.check_output(["pkg-config", "--cflags", "--libs", "liburing"], text=True,
                                                stderr=subprocess.DEVNULL)
            except (OSError, subprocess.CalledProcessError):
                if require_ring:
                    self.fail("io_uring validation requires liburing development flags")
                self.skipTest("liburing development flags unavailable")
        self.check_capture(["-DNV_CAPTURE_IO_URING", *shlex.split(flags)],
                           expect_ring=require_ring)

    def test_stock_runner_keeps_last_trace_on_failure_and_replaces_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            tools = work / "tools/ioctl_capture"
            tools.mkdir(parents=True)
            shutil.copy2(SOURCE, tools)
            shutil.copy2(SOURCE.with_name("capture_stock.sh"), tools)
            captures = work / "captures"
            captures.mkdir()
            commands = work / "bin"
            commands.mkdir()
            # Exercise shell publication without depending on the test host's GPU health.
            for name, script in (("cat", "printf '0\\n'\n"), ("ps", "exit 0\n")):
                stub = commands / name
                stub.write_text("#!/bin/sh\n" + script)
                stub.chmod(0o700)
            env = dict(os.environ, PATH=f"{commands}:{os.environ['PATH']}")
            sentinel = work / "sentinel"
            sentinel.write_text("previous file\n")
            trace = captures / "sample.jsonl"
            trace.symlink_to(sentinel)
            command = ["sh", str(tools / "capture_stock.sh"), "run", "sample", "--", "sh", "-c"]
            failed = subprocess.run(command + ['printf "partial\\n" > "$NV_CAPTURE_OUT"; exit 7'],
                                    env=env, timeout=10, capture_output=True)
            self.assertEqual(failed.returncode, 7, failed.stderr)
            self.assertTrue(trace.is_symlink())
            incomplete = subprocess.run(command + ['printf "partial\\n" > "$NV_CAPTURE_OUT"; '
                                                    'exec 2>/dev/null; '
                                                    'printf "NV_CAPTURE_ERROR: simulated\\n" > "$NV_CAPTURE_STATUS"'],
                                        env=env, timeout=10, capture_output=True)
            self.assertEqual(incomplete.returncode, 1, incomplete.stderr)
            self.assertTrue(trace.is_symlink())
            completed_record = ('printf "{}\\n" > "$NV_CAPTURE_OUT"; '
                                'printf "NV_CAPTURE_BEGIN\\nNV_CAPTURE_OK\\n" > "$NV_CAPTURE_STATUS"; ')
            for script in ('printf "{}\\n" > "$NV_CAPTURE_OUT"',
                           completed_record + 'echo "NV_CAPTURE_ERROR: simulated" >&2',
                           completed_record + 'echo NV_CAPTURE_BEGIN >> "$NV_CAPTURE_STATUS"'):
                result = subprocess.run(command + [script], env=env, timeout=10, capture_output=True)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertTrue(trace.is_symlink())
            subprocess.run(command + [
                completed_record + 'echo retained; (exec 8<&-; sleep 1; echo late; echo late >&2) &'
            ],
                           env=env, timeout=10, check=True, capture_output=True)
            subprocess.run(["sleep", "1.1"], check=True, timeout=3)
            self.assertFalse(trace.is_symlink())
            self.assertEqual(trace.read_text(), "{}\n")
            self.assertEqual(trace.stat().st_mode & 0o777, 0o600)
            self.assertEqual(sentinel.read_text(), "previous file\n")
            rejected = subprocess.run(command + ['echo replacement; echo error >&2; exit 7'],
                                      env=env, timeout=10, capture_output=True)
            self.assertEqual(rejected.returncode, 7, rejected.stderr)
            self.assertEqual((captures / "sample.stdout").read_text(), "retained\n")
            self.assertEqual((captures / "sample.stderr").read_text(), "")
            failed_logs = list(captures.glob("sample.failed.*/stderr"))
            self.assertEqual(len(failed_logs), 6)
            rejected_log = next(path for path in failed_logs if path.read_text() == "error\n")
            self.assertIn(str(rejected_log.parent.relative_to(work)), rejected.stderr.decode())

            mv = commands / "mv"
            mv.write_text(
                "#!/bin/sh\nfor target do :; done\n"
                'case "$target" in *.jsonl) exit 1 ;; esac\n'
                f'exec {shlex.quote(shutil.which("mv"))} "$@"\n'
            )
            mv.chmod(0o700)
            partial = subprocess.run(command + [
                completed_record + 'echo changed; echo changed >&2',
            ], env=env, timeout=10, capture_output=True)
            self.assertEqual(partial.returncode, 2, partial.stderr)
            self.assertEqual(trace.read_text(), "{}\n")
            self.assertEqual((captures / "sample.stdout").read_text(), "retained\n")
            self.assertEqual((captures / "sample.stderr").read_text(), "")
            self.assertEqual(list(captures.glob(".capture.*")), [])

            mv.write_text(
                "#!/bin/sh\nfor target do :; done\n"
                f'{shlex.quote(shutil.which("mv"))} "$@" || exit $?\n'
                'case "$target" in *.stderr) kill -TERM "$PPID" ;; esac\n'
            )
            interrupted = subprocess.run(command + [
                completed_record + 'echo changed; echo changed >&2',
            ], env=env, timeout=10, capture_output=True)
            self.assertEqual(interrupted.returncode, 2, interrupted.stderr)
            self.assertEqual(trace.read_text(), "{}\n")
            self.assertEqual((captures / "sample.stdout").read_text(), "retained\n")
            self.assertEqual((captures / "sample.stderr").read_text(), "")
            mv.unlink()

            for child in (
                '(sleep 2; echo late; echo late >&2) &',
                'exec 7>>"$NV_CAPTURE_OUT"; flock -s 7 || exit; '
                '(exec 8<&-; sleep 2; echo late >&7) >/dev/null 2>&1 &',
            ):
                still_writing = subprocess.run(command + [completed_record + child],
                                               env=dict(env, NV_CAPTURE_TIMEOUT="1"),
                                               timeout=10, capture_output=True)
                self.assertEqual(still_writing.returncode, 1, still_writing.stderr)
                self.assertEqual(trace.read_text(), "{}\n")
            active_failures = [state for state in captures.glob("sample.failed.*/status")
                               if "writer remained active" in state.read_text()]
            self.assertEqual(len(active_failures), 2)
            for state in active_failures:
                self.assertEqual(state.with_name("stdout").read_text(), "")
                self.assertEqual(state.with_name("stderr").read_text(), "")


if __name__ == "__main__":
    unittest.main()
