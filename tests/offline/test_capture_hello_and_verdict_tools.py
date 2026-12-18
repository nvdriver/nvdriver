#!/usr/bin/env python3
"""Offline unit tests for capture_stock.sh, replay_live.sh, run_native_hello.py, and bringup_verdict.py."""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

if __package__:
    from .capture_fixtures import copy_capture_tools, fake_capture_writer
else:
    from capture_fixtures import copy_capture_tools, fake_capture_writer

ROOT = Path(__file__).resolve().parents[2]
CAPTURE_ENV_KEYS = {
    "CAPTURE_ALLOW_WORKLOAD_FAIL",
    "CAPTURE_BUILD_DIR",
    "CAPTURE_ROOT",
    "CAPTURE_SUDO",
    "CAPTURE_TIMEOUT",
    "NV_CAPTURE_ALLOW_WORKLOAD_FAIL",
    "NV_CAPTURE_BUILD_DIR",
    "NV_CAPTURE_LIBRARY_PATH",
    "NV_CAPTURE_PCI_BUS_ID",
    "NV_CAPTURE_ROOT",
    "NV_RS_CAPTURE_BDF",
    "STOCK_SRC",
}

SPAWN_CHILD_ENV = (
    "child_env = dict(os.environ)\n"
    "for key in ('LD_PRELOAD', 'LD_LIBRARY_PATH', 'NV_CAPTURE_STATUS', "
    "'NV_CAPTURE_FAILURE_FD', 'NV_CAPTURE_FORK_FD', 'NV_CAPTURE_PENDING'):\n"
    "    child_env.pop(key, None)\n"
)


def capture_env(**overrides: str) -> dict[str, str]:
    env = {key: value for key, value in os.environ.items() if key not in CAPTURE_ENV_KEYS}
    env.update(overrides)
    return env


def load_module(name: str, rel_path: str):
    path = ROOT / rel_path
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestBringupVerdict(unittest.TestCase):
    def test_pri_error_words_cannot_confirm_register_state(self):
        mod = load_module("bringup_verdict", "tools/bringup_verdict.py")
        # The low bits of these error words happen to match the success masks.
        bar1 = {"result": "00000000", "block_1704_after_bind": "badf0000",
                "bind_status_1710": "badf1000"}
        reasons = mod.bar1_failures(True, bar1)
        self.assertTrue(any("0x1704 AFTER THE BIND" in reason for reason in reasons))
        self.assertTrue(any("BIND STATUS 0x1710" in reason for reason in reasons))
        reasons = mod.failures(8, {"sec2_stop": "bad00005"}, {}, None)
        self.assertTrue(any("SEC2 NOT CONFIRMED STOPPED" in reason for reason in reasons))

    def test_builtin_check_passes(self) -> None:
        res = subprocess.run(
            [sys.executable, str(ROOT / "tools/bringup_verdict.py"), "--check"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("cases passed", res.stdout)

    def test_malformed_and_bus_error_values(self) -> None:
        mod = load_module("bringup_verdict", "tools/bringup_verdict.py")
        self.assertEqual(mod.outcome({"stage": None}, mod.ACR_COMPLETED), "invalid")
        self.assertEqual(mod.outcome({"stage": "-1"}, mod.ACR_COMPLETED), "invalid")
        self.assertEqual(mod.outcome({"stage": "100000000"}, mod.ACR_COMPLETED), "invalid")
        self.assertEqual(mod.outcome({"stage": "00080000"}, mod.ACR_COMPLETED), "completed")


class TestRunNativeHello(unittest.TestCase):
    def test_import_has_no_side_effects_and_helpers_handle_missing(self) -> None:
        mod = load_module("run_native_hello", "tools/run_native_hello.py")
        with tempfile.TemporaryDirectory() as td:
            self.assertIsNone(mod.binding(Path(td)))
        self.assertIsNone(mod.resolve_libcuda("\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6\n"))
        self.assertIsNone(mod.resolve_libcuda("\tlibcuda.so.1 => not found\n"))

    def test_main_refuses_unbound_device_cleanly(self) -> None:
        mod = load_module("run_native_hello", "tools/run_native_hello.py")
        with self.assertRaises(SystemExit) as ctx:
            mod.main(["--pci", "ffff:ff:ff.0", "--expect-pci-driver", "nvidia_rs", "--label", "test"])
        self.assertIn("refusing mismatched PCI driver: None", str(ctx.exception))


class TestCaptureAndReplayScripts(unittest.TestCase):
    def test_shell_syntax_clean(self) -> None:
        for script in ("tools/ioctl_capture/capture_stock.sh", "tools/ioctl_capture/replay_live.sh"):
            res = subprocess.run(["sh", "-n", str(ROOT / script)], capture_output=True, text=True)
            self.assertEqual(res.returncode, 0, f"{script}: {res.stderr}")

    def test_capture_stock_rejects_bad_bdf_and_path_traversal(self) -> None:
        script = str(ROOT / "tools/ioctl_capture/capture_stock.sh")
        for bad_bdf in ("", "0000:01:00.0;id", "0000:01:00.8", "0000:01:00.A", "ffff:ff:ff.0"):
            env = capture_env(NV_RS_CAPTURE_BDF=bad_bdf)
            res = subprocess.run(["sh", script, "swap"], env=env, capture_output=True, text=True)
            self.assertEqual(res.returncode, 2, f"bdf={bad_bdf!r}: {res.stdout}{res.stderr}")

        for bad_name in ("../escape", "/abs", "a/../b", "bad name", "trailing/"):
            res = subprocess.run(
                ["sh", script, "run", bad_name, "--", "true"],
                env=capture_env(), capture_output=True, text=True)
            self.assertEqual(res.returncode, 2, f"name={bad_name!r}: {res.stdout}{res.stderr}")

        res_nocmd = subprocess.run(
            ["sh", script, "run", "okname", "--"],
            env=capture_env(), capture_output=True, text=True)
        self.assertEqual(res_nocmd.returncode, 2, res_nocmd.stdout + res_nocmd.stderr)

        res_extra = subprocess.run(
            ["sh", script, "restore", "extra"],
            env=capture_env(), capture_output=True, text=True)
        self.assertEqual(res_extra.returncode, 2, res_extra.stdout + res_extra.stderr)

    def test_capture_stock_run_propagates_exit_code_and_creates_subdir(self) -> None:
        script = str(ROOT / "tools/ioctl_capture/capture_stock.sh")
        with tempfile.TemporaryDirectory() as td:
            # Run inside a temporary copy layout so repo captures/ stays clean.
            tmp_root = Path(td)
            copy_capture_tools(tmp_root, ROOT)
            tmp_script = str(tmp_root / "tools/ioctl_capture/capture_stock.sh")
            fake_writer = tmp_root / "fake-writer.sh"
            fake_writer.write_text(
                "#!/bin/sh\n"
                "pid=$$\n"
                "printf 'started pid=%s instance=fake\\n' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.started.$pid.fake\"\n"
                "if [ \"${FAKE_WRITER_DONE:-1}\" = 1 ]; then\n"
                "  if [ \"${FAKE_WRITER_PARTIAL:-0}\" = 1 ]; then\n"
                "    printf 'complete=1 pid=%s instance=fake' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.done.$pid.fake\"\n"
                "  else\n"
                "    printf 'complete=1 pid=%s instance=fake\\n' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.done.$pid.fake\"\n"
                "  fi\n"
                "fi\n"
                "if [ \"${FAKE_FAILURE:-0}\" = 1 ]; then\n"
                "  eval \"printf 'capture failure phase=fake pid=%s\\\\n' \\\"$$\\\" >&$NV_CAPTURE_FAILURE_FD\"\n"
                "fi\n"
                "exec \"$@\"\n"
            )
            fake_writer.chmod(0o755)
            # Existing permissive capture artifacts must be tightened before use.
            (tmp_root / "captures/sub").mkdir(parents=True)
            for suffix in ("jsonl", "stdout", "stderr", "verdict"):
                artifact = tmp_root / f"captures/sub/ok_case.{suffix}"
                artifact.write_text("old private data\n")
                artifact.chmod(0o644)
            victim_artifacts = []
            for suffix in ("jsonl", "stdout", "stderr", "verdict"):
                artifact = tmp_root / f"captures/sub/ok_case.status.started.victim.{suffix}"
                artifact.write_text(f"victim {suffix}\n")
                artifact.chmod(0o600)
                victim_artifacts.append((artifact, f"victim {suffix}\n"))
            ok = subprocess.run(
                ["sh", tmp_script, "run", "sub/ok_case", "--", str(fake_writer),
                 "sh", "-c", "echo hi"],
                env=capture_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
            self.assertTrue((tmp_root / "captures/sub/ok_case.jsonl").is_file())
            self.assertEqual((tmp_root / "captures/sub/ok_case.stdout").read_text(), "hi\n")
            ok_verdict = (tmp_root / "captures/sub/ok_case.verdict").read_text()
            self.assertTrue(ok_verdict.startswith("exit=0 records=0 capture=complete sha256="))
            self.assertEqual(
                ok_verdict.split("sha256=", 1)[1].strip(),
                hashlib.sha256(
                    (tmp_root / "captures/sub/ok_case.jsonl").read_bytes()
                ).hexdigest(),
            )
            run_dirs = list((tmp_root / "captures").glob(".capture-run.*"))
            self.assertEqual(len(run_dirs), 1)
            self.assertEqual(
                len(list(run_dirs[0].glob("status.started.*"))), 1
            )
            self.assertEqual(
                len(list(run_dirs[0].glob("status.done.*"))), 1
            )
            for suffix in ("jsonl", "stdout", "stderr", "verdict"):
                mode = (tmp_root / f"captures/sub/ok_case.{suffix}").stat().st_mode & 0o777
                self.assertEqual(mode, 0o600, f"ok_case.{suffix} mode={mode:o}")
            for artifact, contents in victim_artifacts:
                self.assertEqual(artifact.read_text(), contents)

            # A caller can isolate one invocation's artifacts.  The preload
            # library stays under the trusted checkout and is removed afterward.
            private_root = tmp_root / "private-run"
            isolated = subprocess.run(
                ["sh", tmp_script, "run", "isolated", "--", str(fake_writer),
                 "sh", "-c", "echo isolated"],
                env=capture_env(NV_CAPTURE_ROOT=str(private_root)),
                capture_output=True,
                text=True,
            )
            self.assertEqual(isolated.returncode, 0, isolated.stdout + isolated.stderr)
            self.assertFalse((tmp_root / "captures" / "isolated.jsonl").exists())
            for suffix in ("jsonl", "stdout", "stderr", "verdict"):
                artifact = private_root / f"isolated.{suffix}"
                self.assertTrue(artifact.is_file(), artifact)
                self.assertEqual(artifact.stat().st_mode & 0o777, 0o600)
            self.assertFalse((private_root / ".build").exists())
            self.assertEqual(list((tmp_root / "captures/.build").glob("run.*")), [])

            # A writer-reported failure is distinct from workload exit status and
            # makes the capture ineligible even when the workload itself exits 0.
            writer_failed = subprocess.run(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "writer_failed",
                    "--",
                    str(fake_writer),
                    "true",
                ],
                env=capture_env(FAKE_WRITER_DONE="0"),
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                writer_failed.returncode, 2,
                writer_failed.stdout + writer_failed.stderr,
            )
            self.assertIn(
                "capture writer",
                writer_failed.stderr,
            )

            partial_writer = subprocess.run(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "partial_writer",
                    "--",
                    str(fake_writer),
                    "true",
                ],
                env=capture_env(FAKE_WRITER_PARTIAL="1"),
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                partial_writer.returncode, 2,
                partial_writer.stdout + partial_writer.stderr,
            )
            self.assertIn("capture writer", partial_writer.stderr)

            failure_channel = subprocess.run(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "failure_channel",
                    "--",
                    str(fake_writer),
                    "true",
                ],
                env=capture_env(FAKE_FAILURE="1"),
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                failure_channel.returncode, 2,
                failure_channel.stdout + failure_channel.stderr,
            )
            self.assertIn("internal failure", failure_channel.stderr)
            self.assertTrue(
                (tmp_root / "captures/failure_channel.verdict").read_text().startswith(
                    "exit=0 records=0 capture=failed sha256="
                )
            )

            # Artifact-root names are ordinary file-system paths, not LD_PRELOAD
            # values.  Spaces, colons, dollar tokens, and a trailing newline are
            # therefore preserved rather than interpreted or trimmed.
            for index, special_root in enumerate((
                tmp_root / "private run",
                tmp_root / "private:root",
                tmp_root / "$ORIGIN",
                tmp_root / "${LIB}",
                tmp_root / "$PLATFORM",
                Path(str(tmp_root / "trailing\nroot")),
            )):
                name = f"special-{index}"
                special = subprocess.run(
                    ["sh", tmp_script, "run", name, "--", str(fake_writer), "true"],
                    env=capture_env(NV_CAPTURE_ROOT=str(special_root)),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(
                    special.returncode, 0,
                    special.stdout + special.stderr,
                )
                transcript = special_root / f"{name}.jsonl"
                self.assertTrue(transcript.is_file())
                verdict = (special_root / f"{name}.verdict").read_text()
                self.assertEqual(
                    verdict.split("sha256=", 1)[1].strip(),
                    hashlib.sha256(transcript.read_bytes()).hexdigest(),
                )

            long_name = "l" * 240
            long_capture = subprocess.run(
                ["sh", tmp_script, "run", long_name, "--", str(fake_writer), "true"],
                env=capture_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                long_capture.returncode, 0,
                long_capture.stdout + long_capture.stderr,
            )
            self.assertTrue((tmp_root / "captures" / f"{long_name}.jsonl").is_file())

            text_workload = tmp_root / "executable-text-workload"
            text_workload.write_text(
                "pid=$$\n"
                "printf 'started pid=%s instance=text\\n' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.started.$pid.text\"\n"
                "printf 'complete=1 pid=%s instance=text\\n' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.done.$pid.text\"\n"
                "printf 'text workload\\n'\n"
            )
            text_workload.chmod(0o755)
            text_capture = subprocess.run(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "text_workload",
                    "--",
                    str(text_workload),
                ],
                env=capture_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                text_capture.returncode, 0,
                text_capture.stdout + text_capture.stderr,
            )
            self.assertEqual(
                (tmp_root / "captures/text_workload.stdout").read_text(),
                "text workload\n",
            )

            # Direct captures to one destination are serialized for the full
            # truncation/workload/verdict span.
            overlap_marker = tmp_root / "overlap.started"
            overlap_release = tmp_root / "overlap.release.fifo"
            os.mkfifo(overlap_release)
            first = subprocess.Popen(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "overlap_case",
                    "--",
                    str(fake_writer),
                    "sh",
                    "-c",
                    'touch "$OVERLAP_MARKER"; read release < "$OVERLAP_RELEASE"',
                ],
                env=capture_env(
                    OVERLAP_MARKER=str(overlap_marker),
                    OVERLAP_RELEASE=str(overlap_release),
                ),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5
                while not overlap_marker.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(overlap_marker.exists(), "first capture did not start")
                overlap = subprocess.run(
                    ["sh", tmp_script, "run", "overlap_case", "--", "true"],
                    env=capture_env(),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(overlap.returncode, 2, overlap.stdout + overlap.stderr)
                self.assertIn("another capture is already using", overlap.stderr)
            finally:
                release_fd = None
                deadline = time.monotonic() + 5
                while release_fd is None and time.monotonic() < deadline:
                    try:
                        release_fd = os.open(
                            overlap_release,
                            os.O_WRONLY | os.O_NONBLOCK,
                        )
                    except OSError:
                        time.sleep(0.02)
                if release_fd is not None:
                    os.write(release_fd, b"release\n")
                    os.close(release_fd)
                first.wait(timeout=5)
                first.stdout.close()
                first.stderr.close()

            # The checkout's build path is the LD_PRELOAD value, so it remains
            # subject to loader delimiter and token restrictions.
            space_checkout = tmp_root / "checkout with space"
            space_tools = copy_capture_tools(space_checkout, tmp_root)
            unsafe_build = subprocess.run(
                ["sh", str(space_tools / "capture_stock.sh"), "run", "unsafe", "--", "true"],
                env=capture_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(unsafe_build.returncode, 2, unsafe_build.stdout + unsafe_build.stderr)
            self.assertIn("loader-incompatible capture build path", unsafe_build.stderr)

            # A refused rerun must preserve the previous capture diagnostics.
            for suffix in ("jsonl", "stdout", "stderr", "verdict"):
                artifact = tmp_root / f"captures/sub/preflight_case.{suffix}"
                artifact.write_text("previous diagnostics\n")
                artifact.chmod(0o644)
            refused = subprocess.run(
                ["sh", tmp_script, "run", "sub/preflight_case", "--", "true"],
                env=capture_env(CAPTURE_TIMEOUT="0"),
                capture_output=True,
                text=True,
            )
            self.assertEqual(refused.returncode, 2, refused.stdout + refused.stderr)
            for suffix in ("jsonl", "stdout", "stderr", "verdict"):
                artifact = tmp_root / f"captures/sub/preflight_case.{suffix}"
                self.assertEqual(artifact.read_text(), "previous diagnostics\n")
                self.assertEqual(artifact.stat().st_mode & 0o777, 0o600)

            fail = subprocess.run(
                ["sh", tmp_script, "run", "sub/fail_case", "--", str(fake_writer),
                 "sh", "-c", "exit 7"],
                env=capture_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(fail.returncode, 7, fail.stdout + fail.stderr)
            self.assertIn("exit=7", fail.stdout)
            self.assertTrue(
                (tmp_root / "captures/sub/fail_case.verdict").read_text().startswith(
                    "exit=7 records=0 capture=complete sha256="
                )
            )

            # NV_CAPTURE_ALLOW_WORKLOAD_FAIL=1 permits ordinary non-zero workload exits when
            # ioctl records were captured, but keeps sudo failures, empty captures (0 records),
            # launch errors (126/127), and timeouts (124) fatal.
            allow_env = capture_env(NV_CAPTURE_ALLOW_WORKLOAD_FAIL="1")
            allowed = subprocess.run(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "sub/allowed_fail",
                    "--",
                    str(fake_writer),
                    "sh",
                    "-c",
                    'printf "{}\\n" >> "$NV_CAPTURE_OUT"; exit 7',
                ],
                env=allow_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(allowed.returncode, 0, allowed.stdout + allowed.stderr)
            self.assertTrue(
                (tmp_root / "captures/sub/allowed_fail.verdict").read_text().startswith(
                    "exit=7 records=1 capture=complete sha256="
                )
            )

            empty_fail = subprocess.run(
                ["sh", tmp_script, "run", "sub/empty_fail", "--", str(fake_writer),
                 "sh", "-c", "exit 7"],
                env=allow_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(empty_fail.returncode, 7, empty_fail.stdout + empty_fail.stderr)

            sudo_fail = subprocess.run(
                ["sh", tmp_script, "run", "sub/sudo_fail", "--", "true"],
                env=capture_env(
                    NV_CAPTURE_ALLOW_WORKLOAD_FAIL="1", CAPTURE_SUDO="false"),
                capture_output=True,
                text=True,
            )
            self.assertEqual(sudo_fail.returncode, 1, sudo_fail.stdout + sudo_fail.stderr)

            missing = subprocess.run(
                ["sh", tmp_script, "run", "sub/missing_bin", "--", "/nonexistent/capture_bin"],
                env=allow_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(missing.returncode, 127, missing.stdout + missing.stderr)

            timed = subprocess.run(
                ["sh", tmp_script, "run", "sub/timeout_case", "--", str(fake_writer), "sleep", "5"],
                env={**allow_env, "CAPTURE_TIMEOUT": "1", "FAKE_WRITER_DONE": "0"},
                capture_output=True,
                text=True,
            )
            self.assertEqual(timed.returncode, 124, timed.stdout + timed.stderr)
            self.assertTrue(
                (tmp_root / "captures/sub/timeout_case.verdict").read_text().startswith(
                    "exit=124 records=0 capture=failed sha256="
                )
            )

            # A verdict-persistence failure must not replace a timeout status:
            # the caller still needs the timeout to gate module restoration.
            fake_bin = tmp_root / "fake-bin"
            fake_bin.mkdir()
            real_python = shutil.which("python3")
            self.assertIsNotNone(real_python)
            fake_python = fake_bin / "python3"
            fake_python.write_text(
                "#!/bin/sh\n"
                "if [ \"${1:-}\" = tools/ioctl_capture/capture_fs.py ] && "
                "[ \"${2:-}\" = publish ] && "
                "[ -n \"${FAKE_PUBLISH_FAIL_MARKER:-}\" ] && "
                "[ -e \"${FAKE_PUBLISH_FAIL_AFTER_MARKER:-}\" ]; then\n"
                "  case \"${4:-}\" in\n"
                "  */status_verdict.verdict)\n"
                "    : > \"$FAKE_PUBLISH_FAIL_MARKER\"\n"
                "    exit 1\n"
                "    ;;\n"
                "  esac\n"
                "fi\n"
                f"exec {shlex.quote(real_python)} \"$@\"\n"
            )
            fake_python.chmod(0o755)
            move_marker = tmp_root / "publish-failure.enabled"
            previous_verdict = tmp_root / "captures/sub/status_verdict.verdict"
            previous_verdict.write_text("previous verdict\n")
            status_preserved = subprocess.run(
                [
                    "sh",
                    tmp_script,
                    "run",
                    "sub/status_verdict",
                    "--",
                    str(fake_writer),
                    "sh",
                    "-c",
                    'touch "$FAKE_PUBLISH_FAIL_AFTER_MARKER"; exec sleep 5',
                ],
                env=capture_env(
                    PATH=f"{fake_bin}:{os.environ['PATH']}",
                    CAPTURE_TIMEOUT="1",
                    FAKE_PUBLISH_FAIL_MARKER=str(move_marker),
                    FAKE_PUBLISH_FAIL_AFTER_MARKER=str(move_marker),
                    FAKE_WRITER_DONE="0",
                    NV_CAPTURE_ALLOW_WORKLOAD_FAIL="1",
                ),
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                status_preserved.returncode, 124,
                status_preserved.stdout + status_preserved.stderr,
            )
            self.assertIn(
                "could not persist a complete capture verdict",
                status_preserved.stderr,
            )
            self.assertTrue(move_marker.exists(), "verdict move failure was not injected")
            self.assertTrue(
                previous_verdict.read_text().startswith(
                    "exit=125 records=0 capture=failed "
                )
            )

            for bad_timeout in ("--help", "0", "00", "000", "-5", "abc"):
                bad_to = subprocess.run(
                    ["sh", tmp_script, "run", "sub/bad_timeout", "--", "true"],
                    env={**allow_env, "CAPTURE_TIMEOUT": bad_timeout},
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(bad_to.returncode, 2, f"timeout={bad_timeout!r}: {bad_to.stdout}{bad_to.stderr}")

    def test_recapture_invalidates_success_verdict_before_workload_starts(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            writer = fake_capture_writer(root)
            captures = root / "captures"
            captures.mkdir()
            transcript = captures / "same.jsonl"
            transcript.write_bytes(b"old transcript\n")
            digest = hashlib.sha256(transcript.read_bytes()).hexdigest()
            verdict = captures / "same.verdict"
            verdict.write_text(
                f"exit=0 records=1 capture=complete sha256={digest}\n"
            )
            observed = root / "observed-verdict"
            started = root / "workload-started"
            release = root / "release.fifo"
            os.mkfifo(release)
            process = subprocess.Popen(
                [
                    "sh",
                    str(tools / "capture_stock.sh"),
                    "run",
                    "same",
                    "--",
                    str(writer),
                    "sh",
                    "-c",
                    'cat "$VERDICT_PATH" > "$OBSERVED"; touch "$WORKLOAD_STARTED"; '
                    'read release < "$RELEASE_FIFO"',
                ],
                env=capture_env(
                    VERDICT_PATH=str(verdict),
                    OBSERVED=str(observed),
                    WORKLOAD_STARTED=str(started),
                    RELEASE_FIFO=str(release),
                ),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5
                while not started.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(started.exists(), "workload did not start")
                self.assertTrue(observed.exists(), "workload did not inspect the verdict")
                observed_text = observed.read_text()
                self.assertIn("capture=failed", observed_text)
                self.assertNotIn(digest, observed_text)
                release_fd = os.open(release, os.O_WRONLY)
                os.write(release_fd, b"release\n")
                os.close(release_fd)
                stdout, stderr = process.communicate(timeout=10)
                self.assertEqual(process.returncode, 0, stdout + stderr)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)

    def test_failed_prelaunch_invalidation_does_not_start_the_workload(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            fake_bin = root / "fake-bin"
            fake_bin.mkdir()
            real_python = shutil.which("python3")
            self.assertIsNotNone(real_python)
            fake_python = fake_bin / "python3"
            fake_python.write_text(
                "#!/bin/sh\n"
                "if [ \"${1:-}\" = tools/ioctl_capture/capture_fs.py ] && "
                "[ \"${2:-}\" = publish ]; then\n"
                "  case \"${4:-}\" in\n"
                "  */status_verdict.verdict) exit 1 ;;\n"
                "  esac\n"
                "fi\n"
                f"exec {shlex.quote(real_python)} \"$@\"\n"
            )
            fake_python.chmod(0o755)
            workload_marker = root / "workload-started"
            result = subprocess.run(
                [
                    "sh",
                    str(tools / "capture_stock.sh"),
                    "run",
                    "status_verdict",
                    "--",
                    "true",
                    "sh",
                    "-c",
                    'touch "$WORKLOAD_MARKER"',
                ],
                env=capture_env(
                    PATH=f"{fake_bin}:{os.environ['PATH']}",
                    WORKLOAD_MARKER=str(workload_marker),
                ),
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertFalse(workload_marker.exists())
            self.assertIn("refusing to start the workload", result.stderr)

    def test_failed_recapture_invalidates_an_older_success_verdict(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            writer = root / "fake-writer.sh"
            writer.write_text(
                "#!/bin/sh\n"
                "pid=$$\n"
                "printf 'started pid=%s instance=fake\\n' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.started.$pid.fake\"\n"
                "if [ \"${FAKE_WRITER_DONE:-1}\" = 1 ]; then\n"
                "  printf 'complete=1 pid=%s instance=fake\\n' \"$pid\" > "
                "\"$NV_CAPTURE_STATUS.done.$pid.fake\"\n"
                "fi\n"
                "exec \"$@\"\n"
            )
            writer.chmod(0o755)
            captures = root / "captures"
            captures.mkdir()
            transcript = captures / "same.jsonl"
            transcript.write_bytes(b"same\n")
            digest = hashlib.sha256(transcript.read_bytes()).hexdigest()
            (captures / "same.verdict").write_text(
                f"exit=0 records=1 capture=complete sha256={digest}\n"
            )
            result = subprocess.run(
                [
                    "sh",
                    str(tools / "capture_stock.sh"),
                    "run",
                    "same",
                    "--",
                    str(writer),
                    "sh",
                    "-c",
                    'printf "same\\n" >> "$NV_CAPTURE_OUT"',
                ],
                env=capture_env(FAKE_WRITER_DONE="0"),
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            verdict = (captures / "same.verdict").read_text()
            self.assertTrue(verdict.startswith("exit=0 records=1 capture=failed "))
            self.assertIn(f"sha256={digest}", verdict)

    def test_descendant_failure_is_checked_after_quiescence(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            writer = fake_capture_writer(root)
            result = subprocess.run(
                [
                    "sh",
                    str(tools / "capture_stock.sh"),
                    "run",
                    "descendant_failure",
                    "--",
                    str(writer),
                    "sh",
                    "-c",
                    '(sleep 0.2; eval "printf \'capture failure phase=child pid=%s\\n\' \\\"$$\\\" >&$NV_CAPTURE_FAILURE_FD") & exit 0',
                ],
                env=capture_env(),
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertIn("internal failure", result.stderr)

    def test_capture_launcher_does_not_claim_fd8_as_its_lock(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            run_dir = root / "run"
            run_dir.mkdir(mode=0o700)
            (run_dir / "failure").touch(mode=0o600)
            (run_dir / "forks").touch(mode=0o600)
            inherited = [
                os.open(os.devnull, os.O_RDONLY | os.O_CLOEXEC)
                for _ in range(5)
            ]
            try:
                result = subprocess.run(
                    [
                        "sh",
                        "-c",
                        'exec "$@"',
                        "sh",
                        sys.executable,
                        str(ROOT / "tools/ioctl_capture/capture_fs.py"),
                        "launch",
                        str(run_dir),
                        str(os.getuid()),
                        "",
                        str(root / "transcript.jsonl"),
                        str(root / "status"),
                        "",
                        "",
                        "test-run",
                        "default",
                        "true",
                    ],
                    pass_fds=tuple(inherited),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
            finally:
                for fd in inherited:
                    os.close(fd)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual((run_dir / "descendants").read_text(), "exited\n")

    def test_capture_publisher_rejects_a_replaced_output_directory(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            output_dir = root / "output"
            output_dir.mkdir()
            source = root / "source"
            source.write_text("snapshot\n")
            identity = subprocess.check_output(
                [
                    sys.executable,
                    str(ROOT / "tools/ioctl_capture/capture_fs.py"),
                    "directory-identity",
                    str(output_dir),
                    str(os.getuid()),
                ],
                text=True,
            ).split()
            self.assertEqual(len(identity), 2)
            first = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/ioctl_capture/capture_fs.py"),
                    "publish",
                    str(source),
                    str(output_dir / "first"),
                    *identity,
                ],
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            output_dir.rename(root / "moved")
            output_dir.mkdir()
            second = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/ioctl_capture/capture_fs.py"),
                    "publish",
                    str(source),
                    str(output_dir / "second"),
                    *identity,
                ],
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(second.returncode, 2, second.stdout + second.stderr)
            self.assertFalse((output_dir / "second").exists())

    def test_posix_spawn_descendant_cannot_escape_quiescence(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            child_group = root / "child-process-group"
            workload = root / "posix-spawn-workload.py"
            workload.write_text(
                "#!/usr/bin/env python3\n"
                "import os\n"
                "import sys\n"
                "pid = os.getpid()\n"
                "status = os.environ['NV_CAPTURE_STATUS']\n"
                "with open(f'{status}.started.{pid}.fake', 'w') as handle:\n"
                "    handle.write(f'started pid={pid} instance=fake\\n')\n"
                "with open(f'{status}.done.{pid}.fake', 'w') as handle:\n"
                "    handle.write(f'complete=1 pid={pid} instance=fake\\n')\n"
                "child_code = (\n"
                "    'import os, time\\n'\n"
                "    'os.setpgid(0, 0)\\n'\n"
                "    \"open(os.environ['CHILD_GROUP'], 'w').write(str(os.getpgrp()))\\n\"\n"
                "    'time.sleep(1.0)\\n'\n"
                "    \"open(os.environ['NV_CAPTURE_OUT'], 'a').write('child\\\\n')\\n\"\n"
                ")\n"
                + SPAWN_CHILD_ENV
                + "os.posix_spawn(sys.executable, [sys.executable, '-c', child_code], child_env)\n"
                "os._exit(0)\n"
            )
            workload.chmod(0o755)
            result = subprocess.run(
                [
                    "sh",
                    str(tools / "capture_stock.sh"),
                    "run",
                    "posix_spawn",
                    "--",
                    str(workload),
                ],
                env=capture_env(CHILD_GROUP=str(child_group)),
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            run_dirs = list((root / "captures").glob(".capture-run.*"))
            self.assertEqual(len(run_dirs), 1)
            supervised_group = int((run_dirs[0] / "process-group").read_text())
            self.assertNotEqual(int(child_group.read_text()), supervised_group)
            self.assertEqual(
                (root / "captures/posix_spawn.jsonl").read_text(),
                "child\n",
            )
            self.assertEqual(
                (run_dirs[0] / "descendants").read_text(),
                "exited\n",
            )

    def test_timeout_stops_a_descendant_in_a_separate_process_group(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            writer = fake_capture_writer(root)
            child_pid_file = root / "descendant.pid"
            workload = root / "separate-group-workload.py"
            workload.write_text(
                "#!/usr/bin/env python3\n"
                "import os\n"
                "import sys\n"
                "import time\n"
                "child_code = (\n"
                "    'import os, signal, time\\n'\n"
                "    'os.setpgid(0, 0)\\n'\n"
                "    'signal.signal(signal.SIGTERM, signal.SIG_IGN)\\n'\n"
                "    \"open(os.environ['DESCENDANT_PID'], 'w').write(str(os.getpid()))\\n\"\n"
                "    'time.sleep(30)\\n'\n"
                ")\n"
                + SPAWN_CHILD_ENV
                + "os.posix_spawn(sys.executable, [sys.executable, '-c', child_code], child_env)\n"
                "time.sleep(30)\n"
            )
            workload.chmod(0o755)
            process = subprocess.Popen(
                [
                    "sh",
                    str(tools / "capture_stock.sh"),
                    "run",
                    "separate_group_timeout",
                    "--",
                    str(writer),
                    str(workload),
                ],
                env=capture_env(
                    CAPTURE_TIMEOUT="2",
                    DESCENDANT_PID=str(child_pid_file),
                ),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            pidfd = -1
            try:
                deadline = time.monotonic() + 5
                while not child_pid_file.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(child_pid_file.exists(), "descendant did not start")
                child_pid = int(child_pid_file.read_text())
                pidfd = os.pidfd_open(child_pid)
                stdout, stderr = process.communicate(timeout=10)
                self.assertEqual(process.returncode, 124, stdout + stderr)
                with self.assertRaises(ProcessLookupError):
                    signal.pidfd_send_signal(pidfd, 0)
            finally:
                if pidfd >= 0:
                    os.close(pidfd)
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)

    def test_direct_capture_lock_is_global_across_checkouts(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            shared_root = root / "shared-captures"
            shared_root.mkdir()
            checkouts = []
            for index in range(2):
                checkout = root / f"checkout-{index}"
                tools = copy_capture_tools(checkout, ROOT)
                checkouts.append(checkout)
            writer = fake_capture_writer(root)
            started = root / "first.started"
            release = root / "first.release.fifo"
            os.mkfifo(release)
            second_started = root / "second.started"
            first = subprocess.Popen(
                [
                    "sh",
                    str(checkouts[0] / "tools/ioctl_capture/capture_stock.sh"),
                    "run",
                    "shared",
                    "--",
                    str(writer),
                    "sh",
                    "-c",
                    'touch "$FIRST_MARKER"; read release < "$RELEASE_MARKER"',
                ],
                env=capture_env(
                    NV_CAPTURE_ROOT=str(shared_root),
                    FIRST_MARKER=str(started),
                    RELEASE_MARKER=str(release),
                ),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5
                while not started.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(started.exists(), "first capture did not start")
                second = subprocess.run(
                    [
                        "sh",
                        str(checkouts[1] / "tools/ioctl_capture/capture_stock.sh"),
                        "run",
                        "shared",
                        "--",
                        str(writer),
                        "sh",
                        "-c",
                        'touch "$SECOND_MARKER"',
                    ],
                    env=capture_env(
                        NV_CAPTURE_ROOT=str(shared_root),
                        SECOND_MARKER=str(second_started),
                    ),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(second.returncode, 2, second.stdout + second.stderr)
                self.assertIn("another capture is already using", second.stderr)
                self.assertFalse(second_started.exists())
            finally:
                release_fd = None
                deadline = time.monotonic() + 5
                while release_fd is None and time.monotonic() < deadline:
                    try:
                        release_fd = os.open(release, os.O_WRONLY | os.O_NONBLOCK)
                    except OSError:
                        time.sleep(0.02)
                if release_fd is not None:
                    os.write(release_fd, b"release\n")
                    os.close(release_fd)
                first.wait(timeout=5)
                first.stdout.close()
                first.stderr.close()
            self.assertEqual(first.returncode, 0)
            verdict = (shared_root / "shared.verdict").read_text()
            digest = hashlib.sha256((shared_root / "shared.jsonl").read_bytes()).hexdigest()
            self.assertTrue(verdict.startswith("exit=0 records=0 capture=complete "))
            self.assertIn(f"sha256={digest}", verdict)

    def test_late_writer_cannot_contaminate_a_successor_capture(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = copy_capture_tools(root, ROOT)
            script = str(tools / "capture_stock.sh")
            writer = fake_capture_writer(root)
            child_ready = root / "late-writer.ready.fifo"
            release_late_writer = root / "late-writer.release.fifo"
            late_writer_done = root / "late-writer.done"
            late_writer_script = root / "late-writer.sh"
            late_writer_script.write_text(
                "#!/bin/sh\n"
                "printf 'ready\\n' > \"$CHILD_READY\"\n"
                "read release < \"$RELEASE_LATE_WRITER\"\n"
                "printf 'late\\n' >> \"$NV_CAPTURE_OUT\"\n"
                "touch \"$LATE_WRITER_DONE\"\n"
            )
            late_writer_script.chmod(0o755)
            os.mkfifo(child_ready)
            os.mkfifo(release_late_writer)
            first = None
            second = None
            first_run_dirs = []
            try:
                first = subprocess.Popen(
                    [
                        "sh",
                        script,
                        "run",
                        "shared",
                        "--",
                        str(writer),
                        "sh",
                        "-c",
                        'timeout 10 "$LATE_WRITER_SCRIPT" & '
                        'read ready < "$CHILD_READY"',
                    ],
                    env=capture_env(
                        CHILD_READY=str(child_ready),
                        RELEASE_LATE_WRITER=str(release_late_writer),
                        LATE_WRITER_DONE=str(late_writer_done),
                        LATE_WRITER_SCRIPT=str(late_writer_script),
                    ),
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                )
                deadline = time.monotonic() + 5
                while not child_ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(child_ready.exists(), "late writer did not start")
                release_fd = os.open(release_late_writer, os.O_WRONLY)
                os.write(release_fd, b"release\n")
                os.close(release_fd)
                first_stdout, first_stderr = first.communicate(timeout=10)
                self.assertEqual(first.returncode, 0, first_stdout + first_stderr)
                first_run_dirs = list((root / "captures").glob(".capture-run.*"))
                self.assertEqual(len(first_run_dirs), 1)

                second = subprocess.run(
                    [
                        "sh",
                        script,
                        "run",
                        "shared",
                        "--",
                        str(writer),
                        "sh",
                        "-c",
                        'printf "successor\\n" >> "$NV_CAPTURE_OUT"',
                    ],
                    env=capture_env(),
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            finally:
                release_fd = None
                deadline = time.monotonic() + 5
                while release_fd is None and time.monotonic() < deadline:
                    try:
                        release_fd = os.open(
                            release_late_writer,
                            os.O_WRONLY | os.O_NONBLOCK,
                        )
                    except OSError:
                        time.sleep(0.02)
                if release_fd is not None:
                    os.write(release_fd, b"release\n")
                    os.close(release_fd)
                if first is not None and first.poll() is None:
                    first.communicate(timeout=10)
            self.assertTrue(late_writer_done.exists(), "late writer did not finish")
            expected = b"successor\n"
            self.assertEqual((root / "captures/shared.jsonl").read_bytes(), expected)
            verdict = (root / "captures/shared.verdict").read_text()
            self.assertIn(
                f"sha256={hashlib.sha256(expected).hexdigest()}",
                verdict,
            )
            staged = (first_run_dirs[0] / "transcript.jsonl").read_bytes()
            self.assertIn(b"late\n", staged)
            self.assertEqual((root / "captures/shared.jsonl").read_bytes(), expected)

    def test_replay_restore_documentation_requires_descendant_clearance(self) -> None:
        source = (ROOT / "docs/REPLAY_TESTING.md").read_text()
        self.assertIn(
            'if [ "$stock_status" -eq 124 ] || [ "$stock_status" -ge 128 ]; then\n'
            "  stock_descendant=1",
            source,
        )
        self.assertIn('if [ "$stock_descendant" -ne 0 ]; then', source)
        self.assertNotIn("run_cuda_capture()", source)
        self.assertNotIn("Always attempt the restore, including after a workload timeout.", source)
        self.assertIn("capture_stock.sh run cuda-basic --", source)

    def test_capture_signal_traps_preserve_signal_status(self) -> None:
        source = (ROOT / "tools/ioctl_capture/capture_stock.sh").read_text()
        self.assertIn("trap 'exit 129' 1", source)
        self.assertIn("trap 'exit 130' 2", source)
        self.assertIn("trap 'exit 143' 15", source)
        self.assertNotIn("trap 'exit 2' 1 2 15", source)

    def test_replay_live_uses_run_specific_artifacts_and_lock(self) -> None:
        source = (ROOT / "tools/ioctl_capture/replay_live.sh").read_text()
        self.assertIn('flock -n 9', source)
        self.assertIn('mktemp -d "$PWD/captures/ours/replay.XXXXXX"', source)
        self.assertIn('NV_CAPTURE_ROOT="$run_dir"', source)
        self.assertNotIn('NV_CAPTURE_BUILD_DIR', source)
        self.assertNotIn('captures/ours/$name.jsonl', source)

    def test_replay_live_serializes_handoff_and_survives_parent_exit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tool_dir = root / "tools/ioctl_capture"
            tool_dir.mkdir(parents=True)
            (root / "captures/golden").mkdir(parents=True)
            (root / "captures/golden/stock-620.73.04.json").write_text("{}\n")
            (root / "tools/fake-nvidia-rs").write_text("")
            (root / "tools/dev_health.sh").write_text("#!/bin/sh\nexit 0\n")

            source = (ROOT / "tools/ioctl_capture/replay_live.sh").read_text()
            module_check = (
                '[ -d /sys/module/nvidia_rs ] || '
                '{ echo "nvidia_rs is not loaded"; exit 1; }'
            )
            self.assertIn(module_check, source)
            source = source.replace(
                module_check,
                '[ -f tools/fake-nvidia-rs ] || '
                '{ echo "nvidia_rs is not loaded"; exit 1; }',
            )
            script = tool_dir / "replay_live.sh"
            script.write_text(source)

            (tool_dir / "capture_stock.sh").write_text(textwrap.dedent("""\
                #!/bin/sh
                set -eu
                [ "$1" = "run" ] || exit 2
                name=$2
                shift 2
                [ "$1" = "--" ] && shift
                capture_root=${NV_CAPTURE_ROOT:?}
                mkdir -p "$capture_root"
                printf '{}\\n' > "$capture_root/$name.jsonl"
                : > "$capture_root/$name.stdout"
                : > "$capture_root/$name.stderr"
                digest_line=$(sha256sum "$capture_root/$name.jsonl")
                digest=${digest_line%% *}
                printf 'started pid=%s\\n' "$$" > "$capture_root/$name.status.started.$$"
                printf 'complete=1 pid=%s\\n' "$$" > "$capture_root/$name.status.done.$$"
                printf 'exit=0 records=1 capture=complete sha256=%s\\n' "$digest" > "$capture_root/$name.verdict"
                if [ -n "${FAKE_CAPTURE_RELEASE:-}" ]; then
                    trap '' HUP TERM INT
                    : > "$FAKE_CAPTURE_MARKER"
                    waited=0
                    while [ ! -e "$FAKE_CAPTURE_RELEASE" ]; do
                        waited=$((waited + 1))
                        if [ "$waited" -gt 10 ]; then
                            echo "fake capture release watchdog expired" >&2
                            exit 99
                        fi
                        sleep 1
                    done
                    : > "$FAKE_CAPTURE_DONE"
                fi
                """))
            (tool_dir / "replay_diff.py").write_text(textwrap.dedent("""\
                #!/usr/bin/env python3
                import json
                import os
                from pathlib import Path
                import sys

                candidate = Path(sys.argv[4])
                verdict = candidate.with_suffix(".verdict")
                if not verdict.is_file():
                    raise SystemExit(f"missing verdict for {candidate}")
                baseline = Path(sys.argv[sys.argv.index("--baseline") + 1])
                update = "--update-baseline" in sys.argv
                if update:
                    baseline.parent.mkdir(parents=True, exist_ok=True)
                    baseline.write_text("[]\\n")
                record = {
                    "candidate": str(candidate),
                    "verdict": str(verdict),
                    "baseline": str(baseline),
                    "update": update,
                }
                with open(os.environ["FAKE_DIFF_LOG"], "a") as log:
                    log.write(json.dumps(record) + "\\n")
                """))

            diff_log = root / "diff.jsonl"
            normal = subprocess.run(
                ["sh", str(script), "--update"],
                cwd=root,
                env=capture_env(FAKE_DIFF_LOG=str(diff_log)),
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(normal.returncode, 0, normal.stdout + normal.stderr)
            records = [json.loads(line) for line in diff_log.read_text().splitlines()]
            self.assertEqual(len(records), 3)
            for record in records:
                candidate = Path(record["candidate"])
                verdict = Path(record["verdict"])
                self.assertTrue(candidate.is_file())
                self.assertTrue(verdict.is_file())
                self.assertEqual(candidate.parent, verdict.parent)
                self.assertTrue(candidate.parent.name.startswith("replay."))
                self.assertTrue(record["update"])

            marker = root / "capture.started"
            done = root / "capture.done"
            release = root / "capture.release"
            block_env = capture_env(
                FAKE_CAPTURE_RELEASE=str(release),
                FAKE_CAPTURE_MARKER=str(marker),
                FAKE_CAPTURE_DONE=str(done),
                FAKE_DIFF_LOG=str(root / "blocked-diff.jsonl"),
            )
            first = None
            try:
                with (root / "first.stdout").open("w") as stdout, \
                        (root / "first.stderr").open("w") as stderr:
                    first = subprocess.Popen(
                        ["sh", str(script)],
                        cwd=root,
                        env=block_env,
                        stdout=stdout,
                        stderr=stderr,
                    )
                    deadline = time.monotonic() + 5
                    while not marker.exists() and time.monotonic() < deadline:
                        time.sleep(0.02)
                    self.assertTrue(marker.exists(), "fake capture did not start")

                    overlap = subprocess.run(
                        ["sh", str(script)], cwd=root, env=block_env,
                        capture_output=True, text=True, timeout=5)
                    self.assertEqual(overlap.returncode, 2, overlap.stdout + overlap.stderr)
                    self.assertIn("another live replay", overlap.stderr)

                    first.terminate()
                    first.wait(timeout=5)
                    after_parent = subprocess.run(
                        ["sh", str(script)], cwd=root, env=block_env,
                        capture_output=True, text=True, timeout=5)
                    self.assertEqual(
                        after_parent.returncode, 2,
                        after_parent.stdout + after_parent.stderr,
                    )
                    self.assertIn("another live replay", after_parent.stderr)

                    release.touch()
                    deadline = time.monotonic() + 6
                    while not done.exists() and time.monotonic() < deadline:
                        time.sleep(0.02)
                    self.assertTrue(done.exists(), "surviving capture child did not finish")
            finally:
                release.touch()
                if first is not None and first.poll() is None:
                    first.terminate()
                    first.wait(timeout=5)

            deadline = time.monotonic() + 6
            while True:
                released = subprocess.run(
                    ["sh", str(script)], cwd=root,
                    env=capture_env(FAKE_DIFF_LOG=str(root / "released-diff.jsonl")),
                    capture_output=True, text=True, timeout=10)
                if released.returncode == 0:
                    break
                self.assertEqual(
                    released.returncode, 2,
                    released.stdout + released.stderr,
                )
                self.assertIn("another live replay", released.stderr)
                if time.monotonic() >= deadline:
                    self.fail("surviving capture child did not release the replay lock")
                time.sleep(0.02)

    def test_replay_live_arguments_without_golden(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            script = root / "tools/ioctl_capture/replay_live.sh"
            script.parent.mkdir(parents=True)
            script.write_text((ROOT / "tools/ioctl_capture/replay_live.sh").read_text())

            def run(*args):
                return subprocess.run(
                    ["sh", script, *args], env=capture_env(),
                    capture_output=True, text=True, timeout=5)

            for flag in ("-h", "--help"):
                result = run(flag)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("--update", result.stdout)
                self.assertIn("baseline", result.stdout)
                self.assertEqual(result.stderr, "")
            self.assertFalse((root / "captures").exists())

            for args in (("--bogus",), ("--update", "extra"), ("--help", "--update"), ("--update", "-h")):
                result = run(*args)
                self.assertEqual(result.returncode, 2, args)
                self.assertIn("usage:", result.stderr)

            pinned_env = capture_env(NV_CAPTURE_PCI_BUS_ID="0000:b3:00.0")
            for args in ((), ("--update",)):
                result = subprocess.run(
                    ["sh", script, *args],
                    env=pinned_env,
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 2, args)
                self.assertIn("refusing PCI-pinned live replay", result.stderr)
            self.assertFalse((root / "captures").exists())

            for args in ((), ("--update",)):
                result = run(*args)
                self.assertEqual(result.returncode, 2, args)
                self.assertIn("missing golden capture", result.stderr)


if __name__ == "__main__":
    unittest.main()
