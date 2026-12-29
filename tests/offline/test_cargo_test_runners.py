#!/usr/bin/env python3
"""Offline tests for portable Cargo discovery and import safety in
test_gpu_acr_bootstrap, test_gpu_falcon_boot_parent, and test_gpu_wpr_shadow.
"""
import importlib.util
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def _write_fake_cargo(directory: Path, body: str) -> Path:
    script = directory / "fake_cargo.py"
    script.write_text(f"#!{sys.executable}\n{body}", encoding="utf-8")
    script.chmod(0o755)
    return script


def _write_surviving_descendant_cargo(
    directory: Path, leader_pid_file: Path, desc_pid_file: Path
) -> Path:
    desc_code = (
        f"import os, pathlib, signal, time; "
        f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
        f"pathlib.Path({str(desc_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
        f"time.sleep(60)"
    )
    return _write_fake_cargo(
        directory,
        f"""
import os, pathlib, signal, subprocess, sys, time
subprocess.Popen([sys.executable, "-c", {desc_code!r}])
def _exit_now(_sig, _frame):
    os._exit(0)
signal.signal(signal.SIGTERM, _exit_now)
pathlib.Path({str(leader_pid_file)!r}).write_text(str(os.getpid()), encoding="utf-8")
time.sleep(60)
""",
    )


def _wait_pid_file(path: Path, timeout: float = 5.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            text = path.read_text(encoding="utf-8").strip()
            if text:
                return int(text)
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for PID file {path}")


def _is_pid_running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    try:
        stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return False
    rparen = stat.rfind(")")
    if rparen != -1:
        fields = stat[rparen + 2 :].split()
        if fields and fields[0] in ("Z", "X", "x"):
            return False
    return True


def _wait_pid_gone(pid: int, timeout: float = 3.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _is_pid_running(pid):
            return True
        time.sleep(0.02)
    return not _is_pid_running(pid)


class CargoTestRunnersTest(unittest.TestCase):
    def test_python_runners_are_import_safe_and_resolve_cargo_portably(self):
        for rel in (
            "tools/test_gpu_acr_bootstrap.py",
            "tools/test_gpu_falcon_boot_parent.py",
            "tools/test_gpu_wpr_shadow.py",
        ):
            mod = _load(Path(rel).stem, rel)
            self.assertTrue(callable(mod.main))
            with mock.patch.dict(os.environ, {"CARGO": "/custom/cargo"}, clear=True):
                self.assertEqual(mod.find_cargo(), "/custom/cargo")
            with tempfile.TemporaryDirectory() as tmp:
                fake = Path(tmp) / "bin/cargo"
                fake.parent.mkdir(parents=True)
                fake.write_text("", encoding="utf-8")
                fake.chmod(0o755)
                with (
                    mock.patch.dict(os.environ, {"CARGO_HOME": tmp}, clear=True),
                    mock.patch.object(shutil, "which", return_value=None),
                    mock.patch.object(Path, "home", side_effect=RuntimeError("no home")),
                ):
                    self.assertEqual(mod.find_cargo(), str(fake))
            with (
                mock.patch.dict(os.environ, {}, clear=True),
                mock.patch.object(shutil, "which", return_value=None),
                mock.patch.object(Path, "home", side_effect=RuntimeError("no home")),
            ):
                with self.assertRaises(SystemExit):
                    mod.find_cargo()

    def test_run_cargo_test_success_and_nonzero_exit(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        with tempfile.TemporaryDirectory() as tmp:
            ok = _write_fake_cargo(Path(tmp), "import sys\nsys.exit(0)\n")
            runner.run_cargo_test(str(ok), Path(tmp) / "Cargo.toml", timeout=5)

            fail = _write_fake_cargo(Path(tmp), "import sys\nsys.exit(7)\n")
            with self.assertRaises(subprocess.CalledProcessError) as ctx:
                runner.run_cargo_test(str(fail), Path(tmp) / "Cargo.toml", timeout=5)
            self.assertEqual(ctx.exception.returncode, 7)

    def test_run_cargo_test_timeout_kills_process_and_surviving_descendant(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            fake = _write_surviving_descendant_cargo(tmp_path, leader_pid_file, desc_pid_file)
            original_wait = runner._wait_readable
            received_timeouts: list[float | None] = []
            calls = 0

            def wait_ready_then_timeout(channel, timeout):
                nonlocal calls
                calls += 1
                if calls == 1:
                    received_timeouts.append(timeout)
                    _wait_pid_file(leader_pid_file)
                    _wait_pid_file(desc_pid_file)
                    return original_wait(channel, 0.05)
                return original_wait(channel, timeout)

            with mock.patch.object(runner, "_wait_readable", side_effect=wait_ready_then_timeout):
                with self.assertRaises(subprocess.TimeoutExpired):
                    runner.run_cargo_test(str(fake), tmp_path / "Cargo.toml", timeout=10, grace=0.5)
            self.assertEqual(received_timeouts, [10])
            leader_pid = _wait_pid_file(leader_pid_file)
            desc_pid = _wait_pid_file(desc_pid_file)
            self.assertTrue(_wait_pid_gone(leader_pid), "leader process should be terminated")
            self.assertTrue(
                _wait_pid_gone(desc_pid),
                "descendant ignoring SIGTERM must be killed by unconditional SIGKILL",
            )

    def test_run_cargo_test_keyboard_interrupt_and_repeated_sigint_during_cleanup(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            fake = _write_surviving_descendant_cargo(tmp_path, leader_pid_file, desc_pid_file)
            original_wait = runner._wait_readable
            calls = 0

            def wait_with_sigints(channel, timeout):
                nonlocal calls
                calls += 1
                if calls == 1:
                    _wait_pid_file(leader_pid_file)
                    _wait_pid_file(desc_pid_file)
                    os.kill(os.getpid(), signal.SIGINT)
                    return original_wait(channel, timeout)

            original_killpg = os.killpg

            def interrupt_cleanup(group, sig):
                if sig == signal.SIGTERM:
                    os.kill(os.getpid(), signal.SIGINT)
                original_killpg(group, sig)

            with mock.patch.object(os, "killpg", side_effect=interrupt_cleanup), \
                    mock.patch.object(runner, "_wait_readable", side_effect=wait_with_sigints):
                with self.assertRaises(KeyboardInterrupt):
                    runner.run_cargo_test(str(fake), tmp_path / "Cargo.toml", timeout=10, grace=0.5)
            leader_pid = _wait_pid_file(leader_pid_file)
            desc_pid = _wait_pid_file(desc_pid_file)
            self.assertTrue(_wait_pid_gone(leader_pid), "leader must be cleaned up on SIGINT")
            self.assertTrue(_wait_pid_gone(desc_pid), "second SIGINT during cleanup must not skip SIGKILL")

    def test_cleanup_reaped_leader_still_kills_surviving_group_members(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            desc_pid_file = tmp_path / "desc.pid"
            desc_code = (
                f"import os, pathlib, signal, time; "
                f"signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                f"pathlib.Path({str(desc_pid_file)!r}).write_text(str(os.getpid()), encoding='utf-8'); "
                f"time.sleep(60)"
            )
            leader_code = (
                f"import subprocess, sys; "
                f"subprocess.Popen([sys.executable, '-c', {desc_code!r}])"
            )
            proc = subprocess.Popen([sys.executable, "-c", leader_code], start_new_session=True)
            desc_pid = _wait_pid_file(desc_pid_file)
            proc.wait(timeout=5)
            runner._cleanup_process_group(proc, 0.5)
            self.assertTrue(_wait_pid_gone(desc_pid), "reaped leader must not skip group cleanup")

    def test_cancel_after_cargo_reaped(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        for sig, exception in ((signal.SIGINT, KeyboardInterrupt), (signal.SIGTERM, SystemExit)):
            with self.subTest(sig=sig), tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                leader = directory / "leader.pid"
                descendant = directory / "desc.pid"
                fake = _write_surviving_descendant_cargo(directory, leader, descendant)
                original_wait = runner._wait_readable

                def cancel_at_result(channel, timeout):
                    pid = _wait_pid_file(leader)
                    _wait_pid_file(descendant)
                    os.kill(pid, signal.SIGTERM)
                    ready = original_wait(channel, timeout)
                    self.assertTrue(ready)
                    os.kill(os.getpid(), sig)
                    return ready

                previous = signal.signal(signal.SIGCHLD, signal.SIG_IGN)
                try:
                    with mock.patch.object(os, "waitid", None, create=True), \
                            mock.patch.object(runner, "_wait_readable", side_effect=cancel_at_result):
                        with self.assertRaises(exception):
                            runner.run_cargo_test(str(fake), directory / "Cargo.toml", grace=0.1)
                    self.assertEqual(signal.getsignal(signal.SIGCHLD), signal.SIG_IGN)
                    self.assertTrue(_wait_pid_gone(_wait_pid_file(descendant)))
                finally:
                    signal.signal(signal.SIGCHLD, previous)

    def test_run_cargo_test_sigterm_cancels_isolated_group(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            fake = _write_surviving_descendant_cargo(tmp_path, leader_pid_file, desc_pid_file)
            driver = subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    (
                        f"import sys; sys.path.insert(0, {str(ROOT / 'tools')!r}); "
                        f"import _cargo_test_runner as r; "
                        f"r.run_cargo_test({str(fake)!r}, {str(tmp_path / 'Cargo.toml')!r}, timeout=30, grace=0.5)"
                    ),
                ],
                start_new_session=True,
            )
            try:
                leader_pid = _wait_pid_file(leader_pid_file)
                desc_pid = _wait_pid_file(desc_pid_file)
                os.killpg(driver.pid, signal.SIGTERM)
                rc = driver.wait(timeout=5)
            finally:
                if driver.poll() is None:
                    os.killpg(driver.pid, signal.SIGKILL)
                    driver.wait(timeout=5)
            self.assertEqual(rc, 128 + signal.SIGTERM)
            self.assertTrue(_wait_pid_gone(leader_pid), "isolated cargo leader must exit on runner SIGTERM")
            self.assertTrue(_wait_pid_gone(desc_pid), "surviving descendant must be killed on runner SIGTERM")

    def test_signal_during_timeout_cleanup_propagates_cancellation(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            fake = _write_surviving_descendant_cargo(tmp_path, leader_pid_file, desc_pid_file)
            original_wait = runner._wait_readable
            original_killpg = os.killpg

            def wait_then_timeout(channel, _timeout):
                _wait_pid_file(leader_pid_file)
                _wait_pid_file(desc_pid_file)
                return original_wait(channel, 0.05)

            def signal_during_cleanup(group, sig):
                if sig == signal.SIGTERM:
                    os.kill(os.getpid(), signal.SIGINT)
                original_killpg(group, sig)

            prev_sigint = signal.getsignal(signal.SIGINT)
            with (
                mock.patch.object(os, "killpg", side_effect=signal_during_cleanup),
                mock.patch.object(runner, "_wait_readable", side_effect=wait_then_timeout),
                self.assertRaises(KeyboardInterrupt),
            ):
                runner.run_cargo_test(str(fake), tmp_path / "Cargo.toml", timeout=10, grace=0.5)
            self.assertEqual(signal.getsignal(signal.SIGINT), prev_sigint)
            self.assertTrue(_wait_pid_gone(_wait_pid_file(leader_pid_file)))
            self.assertTrue(_wait_pid_gone(_wait_pid_file(desc_pid_file)))

    def test_second_signal_during_finally_cleanup_does_not_skip_sigkill(self):
        runner = _load("_cargo_test_runner", "tools/_cargo_test_runner.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            leader_pid_file = tmp_path / "leader.pid"
            desc_pid_file = tmp_path / "desc.pid"
            fake = _write_surviving_descendant_cargo(tmp_path, leader_pid_file, desc_pid_file)
            original_wait = runner._wait_readable
            original_killpg = os.killpg
            sent_second = False

            def cancel_after_result(channel, timeout):
                pid = _wait_pid_file(leader_pid_file)
                _wait_pid_file(desc_pid_file)
                os.kill(pid, signal.SIGTERM)
                ready = original_wait(channel, timeout)
                self.assertTrue(ready)
                os.kill(os.getpid(), signal.SIGINT)
                return ready

            def interrupt_finally_cleanup(group, sig):
                nonlocal sent_second
                if sig == signal.SIGTERM and not sent_second:
                    sent_second = True
                    os.kill(os.getpid(), signal.SIGINT)
                original_killpg(group, sig)

            prev_sigint = signal.getsignal(signal.SIGINT)
            with (
                mock.patch.object(os, "killpg", side_effect=interrupt_finally_cleanup),
                mock.patch.object(runner, "_wait_readable", side_effect=cancel_after_result),
                self.assertRaises(KeyboardInterrupt),
            ):
                runner.run_cargo_test(str(fake), tmp_path / "Cargo.toml", timeout=10, grace=0.2)
            self.assertTrue(sent_second)
            self.assertEqual(signal.getsignal(signal.SIGINT), prev_sigint)
            self.assertTrue(_wait_pid_gone(_wait_pid_file(desc_pid_file)))


if __name__ == "__main__":
    unittest.main()
