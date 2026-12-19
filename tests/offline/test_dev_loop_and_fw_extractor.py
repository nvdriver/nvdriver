#!/usr/bin/env python3
"""Offline tests for development scripts and the GV100 firmware extractor."""
from __future__ import annotations

import fcntl
import importlib.util
import os
import re
from pathlib import Path
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

REPO = Path(__file__).resolve().parents[2]
STOCK_OBJ = Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary")


def tool(name):
    """The resolved path of the command name, quoted for shell source."""
    return shlex.quote(shutil.which(name) or name)


def paths_under(source, root, names, files=()):
    """The shell source with its absolute paths in the top directories names, and the top-level files
    files, moved under root. Each path moves once, so /sys/dev/char/... ends up under root/sys and not
    with root inserted again before dev, and a root inserted is not moved again."""
    pattern = (r"(?<![\w.-])(/(?:" + "|".join(names) + r")/"
               + "".join(f"|/{re.escape(name)}(?![\\w.-])" for name in files) + ")")
    return re.sub(pattern, lambda m: f"{root}{m.group(1)}", source)


def sandboxed_bind_script(root):
    """tools/bind_dev_nodes.sh with its /dev, /sys, /proc and /run paths and the /.dockerenv marker under
    root, so --bind sees the fixture's container markers rather than those of the host running the
    tests."""
    return paths_under((REPO / "tools/bind_dev_nodes.sh").read_text(), root, ("dev", "sys", "proc", "run"),
                       (".dockerenv",))


def mount_fixture_dir():
    """A temporary directory for a fixture that writes its path into shell source, or into a synthetic
    /proc/self/mountinfo the script reads unescaped: its path has none of the characters mountinfo
    escapes, nor spaces the logs split on, nor any the shell would expand in that source. The
    fixtures run command stubs from it, so it is on a filesystem that runs programs; the test is
    skipped when neither the default temporary directory nor /tmp is."""
    base = tempfile.gettempdir()
    for candidate in dict.fromkeys(([base] if re.fullmatch(r"[\w./+-]*", base, re.ASCII) else []) + ["/tmp"]):
        directory = tempfile.TemporaryDirectory(dir=candidate)
        probe = Path(directory.name) / "probe"
        probe.write_text("#!/bin/sh\n")
        probe.chmod(0o755)
        try:
            subprocess.run([str(probe)], check=True, timeout=10)
        except (OSError, subprocess.SubprocessError):
            directory.cleanup()
            continue
        probe.unlink()
        return directory
    raise unittest.SkipTest("no temporary directory that can run the fixture's command stubs (mounted noexec?)")


def bind_dev_nodes_env(**settings):
    """The environment to run tools/bind_dev_nodes.sh in: this process's, without the variables the
    script reads its settings from, which the shell running the tests may have set, and with settings."""
    env = {name: value for name, value in os.environ.items()
           if name not in ("NV_RS_UNBIND_KEEP_CAPS", "NV_RS_BIND_ALLOW_NONHOST_NS", "NV_RS_BIND_LOCK_WAIT",
                           "NV_RS_BIND_CLAIM", "NV_RS_UNBIND_DROP_CAPS", "NV_RS_UNBIND_CLOSE_NODES")}
    env.update(settings)
    return env


def bind_units_gate_into(root):
    """Writes tools/bind_units_gate.sh to root/tools with its /run/ path under root, so it asks
    systemctl only where root/run/systemd/system exists, and returns its path."""
    gate = root / "tools/bind_units_gate.sh"
    gate.parent.mkdir(parents=True, exist_ok=True)
    gate.write_text(paths_under((REPO / "tools/bind_units_gate.sh").read_text(), root, ("run",)))
    return gate


# How a systemctl stub answers tools/bind_units_gate.sh: an nvdriver-bind@ instance's LoadState is
# $TEST_UNITS_STATE and the query exits with $TEST_UNITS_QUERY_STATUS. The query is logged to
# $TEST_ROOT/services.log as "probe:ARGS".
UNITS_PROBE_STUB = (
    'if [ "$*" = "show -p LoadState --value nvdriver-bind@probe.service" ]; then\n'
    '  printf "probe:%s\\n" "$*" >> "$TEST_ROOT/services.log"\n'
    '  echo "$TEST_UNITS_STATE"; exit "$TEST_UNITS_QUERY_STATUS"; fi\n')


class TestDevLoopScripts(unittest.TestCase):
    def test_shell_syntax_valid(self):
        for rel in ("tools/dev_mode.sh", "tools/dev_health.sh", "tools/dev_reload.sh",
                    "tools/bind_units_gate.sh"):
            proc = subprocess.run(["sh", "-n", str(REPO / rel)], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, f"{rel} syntax error: {proc.stderr}")

    def test_dev_mode_and_health_reject_bad_args(self):
        for cmd in (
            ["sh", str(REPO / "tools/dev_mode.sh"), "bogus"],
            ["sh", str(REPO / "tools/dev_mode.sh"), "status", "extra"],
            ["sh", str(REPO / "tools/dev_health.sh"), "bogus"],
            ["sh", str(REPO / "tools/dev_health.sh"), "pre", "extra"],
        ):
            proc = subprocess.run(cmd, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 2, f"expected exit 2 for {cmd}, got {proc.returncode}")

    def test_dev_reload_rejects_malformed_and_missing_bdf(self):
        for bad_bdf in ("", "0000:01:00.0/../../x", "ZZZZ:01:00.0", "0000:ff:1f.7"):
            env = os.environ.copy()
            env["NV_RS_DEV_RELOAD_BDF"] = bad_bdf
            proc = subprocess.run(
                ["sh", str(REPO / "tools/dev_reload.sh")],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 2, f"expected exit 2 for BDF={bad_bdf!r}")

    def exercise_reload(self, aliases="nvidia-uvm", snapshot_status=0, unbind_status=0,
                        display_failure=None, persisted=False, bind_status=0, health_status=0,
                        start_status=0, verify_status=0, insmod_status=0,
                        fresh=False, display_status=None, restore_health_status=0,
                        start_timeout=False, settle_status=0, restore_state="live",
                        load_state="loaded", activity=None, stop_status=0, units_state="not-found",
                        units_query_status=0, systemd_running=True, caller=None, handoff=None):
        # Under a running systemd (run/systemd/system, there unless systemd_running is false) the
        # LoadState of an nvdriver-bind@ instance (the NixOS module's units) is units_state, and its
        # query, logged as "probe:ARGS", exits with units_query_status. caller is the command line the
        # script reads for its parent, and handoff its NV_RS_BIND_UNITS_GATE ("caller" for the parent's PID).
        with mount_fixture_dir() as td:
            root = Path(td)
            tools = root / "tools"
            tools.mkdir()
            bin_dir = root / "bin"
            bin_dir.mkdir()
            (root / "dev").mkdir()
            if systemd_running:
                (root / "run/systemd/system").mkdir(parents=True)
            bdf = "0000:01:00.0"
            (root / "sys/bus/pci/devices" / bdf).mkdir(parents=True)
            params = root / "sys/module/nvidia_rs/parameters"
            if not fresh:
                params.mkdir(parents=True)
                (params / "uvm_sysfs_compat").write_text("Y\n")
                (params.parent / "initstate").write_text("live\n")
            if display_status is not None:
                (root / "sys/module/nvidia_rs_modeset").mkdir(parents=True)
                (root / "nvidia_rs_modeset.ko").touch()
            if display_failure:
                module, status = display_failure
                (root / "sys/module" / module).mkdir()
                (root / f"{module}.ko").touch()
            (root / "driver.ko").touch()
            (tools / "dev_health.sh").write_text(
                'printf "health:%s\\n" "$1" >> "$TEST_ROOT/services.log"\n'
                'if [ "$1" = pre ]; then\n'
                '  if [ -e "$TEST_ROOT/pre_seen" ]; then\n'
                '    module="$TEST_ROOT/sys/module/nvidia_rs"\n'
                '    if [ "$TEST_RESTORE_STATE" = missing ]; then rm -r "$module";\n'
                '    elif [ -d "$module" ]; then printf "%s\\n" "$TEST_RESTORE_STATE" > "$module/initstate"; fi\n'
                '    exit "$TEST_RESTORE_HEALTH_STATUS"\n'
                '  fi\n'
                '  touch "$TEST_ROOT/pre_seen"\n'
                'fi\n'
                '[ "$1" != post ] || exit "$TEST_HEALTH_STATUS"\n')
            bind_units_gate_into(root)
            source = paths_under((REPO / "tools/dev_reload.sh").read_text(), root, ("sys", "proc", "dev"))
            if display_failure:
                # Inject a wait result without unloading modules or delaying the test.
                source = source.replace("SAVED_ALIASES=\n",
                    'rmmod_wait() { echo "fixture-rmmod:$1" >&2; return "$TEST_DISPLAY_RC"; }\n'
                    'SAVED_ALIASES=\n', 1)
            script = tools / "dev_reload.sh"
            script.write_text(source)
            commands = {
                "sudo": 'printf "sudo:%s\\n" "$*" >&2\n'
                # the environment the pre-teardown unbind sets, shown in the line above
                'while case "$1" in NV_RS_*=*) true ;; *) false ;; esac; do shift; done\ncase "$1" in\n'
                'rmmod) rm -r "$TEST_ROOT/sys/module/$2" ;;\n'
                'insmod) printf "%s\\n" "$*"; case "$2" in\n'
                '*nvidia_rs_modeset.ko) exit "$TEST_DISPLAY_STATUS" ;; esac\n'
                '[ "$TEST_INSMOD_STATUS" -eq 0 ] || exit "$TEST_INSMOD_STATUS"\n'
                'mkdir -p "$TEST_ROOT/sys/module/nvidia_rs" && touch "$TEST_ROOT/inserted" ;;\n'
                'bash) case "$3" in\n'
                '--list-bound) printf "%s\\n" $TEST_ALIASES; exit "$TEST_SNAPSHOT_STATUS" ;;\n'
                '--unbind) printf "%s\\n" "$*"; exit "$TEST_UNBIND_STATUS" ;;\n'
                '--bind) printf "%s\\n" "$*"; exit "$TEST_BIND_STATUS" ;;\n'
                '*) exit 97 ;; esac ;;\n'
                'systemctl|timeout) exec "$@" ;;\n'
                'udevadm) exit "$TEST_SETTLE_STATUS" ;;\n'
                'esac\n',
                "mountpoint": '[ "$2" = "$TEST_ROOT/dev/nvidia-uvm" ]\n',
                "systemctl": UNITS_PROBE_STUB +
                'printf "service:%s\\n" "$*" >> "$TEST_ROOT/services.log"\n'
                'case "$1" in\n'
                'show) case "$3" in\n'
                '  LoadState) echo "$TEST_LOAD_STATE" ;; ActiveState) echo "$TEST_ACTIVITY" ;;\n'
                '  *) exit 97 ;; esac ;;\n'
                'is-active) if [ -e "$TEST_ROOT/restarted" ]; then exit "$TEST_VERIFY_STATUS"; fi\n'
                '  [ "$TEST_PERSISTED" = 1 ] ;;\n'
                'start) touch "$TEST_ROOT/restarted"; exit "$TEST_START_STATUS" ;;\n'
                'stop) exit "$TEST_STOP_STATUS" ;;\nesac\n',
                "timeout": 'printf "timeout:%s %s\\n" "$1" "$2" >> "$TEST_ROOT/services.log"\n'
                'if [ "$*" = "--kill-after=5s 30s systemctl stop nvidia-persistenced" ]; then shift 2; exec "$@"; fi\n'
                '[ "$*" = "--kill-after=5s 30s systemctl start nvidia-persistenced" ] || exit 2\n'
                'shift 2\n'
                'if [ "$TEST_START_TIMEOUT" = 1 ]; then exit 124; fi\n'
                'exec "$@"\n',
                "ls": "exit 0\n",
            }
            for name, body in commands.items():
                command = bin_dir / name
                command.write_text("#!/bin/sh\n" + body)
                command.chmod(0o755)
            env = dict(os.environ, PATH=f"{bin_dir}:{os.environ.get('PATH') or os.defpath}", TEST_ROOT=td,
                       NV_RS_DEV_RELOAD_BDF=bdf, TEST_PERSISTED=str(int(persisted)),
                       TEST_BIND_STATUS=str(bind_status), TEST_HEALTH_STATUS=str(health_status),
                       TEST_START_STATUS=str(start_status), TEST_VERIFY_STATUS=str(verify_status),
                       TEST_INSMOD_STATUS=str(insmod_status),
                       TEST_ALIASES=aliases, TEST_SNAPSHOT_STATUS=str(snapshot_status),
                       TEST_UNBIND_STATUS=str(unbind_status),
                       TEST_DISPLAY_RC=str(display_failure[1]) if display_failure else "",
                       TEST_DISPLAY_STATUS=str(display_status or 0),
                       TEST_RESTORE_HEALTH_STATUS=str(restore_health_status),
                       TEST_RESTORE_STATE=restore_state, TEST_LOAD_STATE=load_state,
                       TEST_ACTIVITY=activity or ("active" if persisted else "inactive"),
                       TEST_STOP_STATUS=str(stop_status),
                       TEST_START_TIMEOUT=str(int(start_timeout)), TEST_SETTLE_STATUS=str(settle_status),
                       TEST_UNITS_STATE=units_state, TEST_UNITS_QUERY_STATUS=str(units_query_status))
            env.pop("NV_RS_BIND_UNITS_GATE", None)
            if caller is not None:
                (root / f"proc/{os.getpid()}").mkdir(parents=True, exist_ok=True)
                (root / f"proc/{os.getpid()}/cmdline").write_text("".join(f"{arg}\0" for arg in caller.split()))
            if handoff is not None:
                env["NV_RS_BIND_UNITS_GATE"] = str(os.getpid()) if handoff == "caller" else handoff
            proc = subprocess.run(
                ["sh", str(script), "driver.ko", "uvm_sysfs_compat=0"],
                env=env, capture_output=True, text=True, timeout=5,
            )
            # a run refused before the health check has logged nothing
            log = root / "services.log"
            return proc, log.read_text() if log.exists() else ""

    def test_dev_reload_keeps_builtin_uvm_discovery(self):
        proc, calls = self.exercise_reload()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("start nvidia-persistenced", calls)
        insmod = next(line for line in proc.stdout.splitlines() if line.startswith("insmod "))
        self.assertEqual([arg for arg in insmod.split() if arg.startswith("uvm_sysfs_compat=")],
                         ["uvm_sysfs_compat=1", "uvm_sysfs_compat=0"])
        self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)
        self.assertIn("health:post", calls)

    def test_persistence_must_be_stoppable_before_teardown(self):
        for options in ({"load_state": "masked"}, {"load_state": "not-found"}, {"load_state": "error"},
                        {"activity": "activating"}, {"activity": "deactivating"},
                        {"stop_status": 1}, {"stop_status": 124}, {"stop_status": 137}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia-persistenced", proc.stderr)
                self.assertEqual(calls.count("service:stop nvidia-persistenced"), int("stop_status" in options))
                if "stop_status" in options:
                    self.assertIn("nvidia-persistenced was active", proc.stderr)
                    self.assertIn("Wait for the stop job to finish", proc.stderr)
                    self.assertIn("restore and verify the service before retrying", proc.stderr)
                else:
                    self.assertNotIn("was active", proc.stderr)
                for action in ("--unbind", "sudo:rmmod", "sudo:insmod", "service:start", "health:post"):
                    self.assertNotIn(action, proc.stdout + proc.stderr + calls)

    def test_absent_or_inactive_persistence_needs_no_service_change(self):
        for options in ({"load_state": "not-found"}, {"load_state": "masked"}, {}, {"activity": "failed"}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(**options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertNotIn("service:stop", calls)
                self.assertNotIn("service:start", calls)

    def test_restores_original_persistence_after_core_load(self):
        for options, expected in (
            ({}, 0), ({"bind_status": 1}, 1), ({"display_status": 1}, 1),
            ({"health_status": 7}, 7),
            ({"start_status": 1}, 1), ({"verify_status": 1}, 1),
            ({"bind_status": 1, "start_status": 1}, 1),
        ):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, **options)
                self.assertEqual(proc.returncode, expected, proc.stderr)
                self.assertEqual(calls.count("start nvidia-persistenced"), 1, calls)
                if not options.get("start_status"):
                    self.assertEqual(calls.count("is-active --quiet nvidia-persistenced"), 1)
                if not any(options.get(key) for key in ("bind_status", "display_status", "start_status", "verify_status")):
                    self.assertLess(calls.index("start nvidia-persistenced"), calls.index("health:post"))
                else:
                    self.assertNotIn("health:post", calls)
                if options.get("start_status") or options.get("verify_status"):
                    self.assertIn("failed to restore nvidia-persistenced", proc.stderr)

    def test_unsafe_replacement_does_not_restart_persistence(self):
        for options in ({}, {"bind_status": 1}, {"display_status": 1}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, restore_health_status=1, **options)
                self.assertNotEqual(proc.returncode, 0)
                self.assertEqual(calls.count("health:pre"), 2, calls)
                self.assertNotIn("start nvidia-persistenced", calls)
                self.assertNotIn("health:post", calls)

    def test_persistence_needs_live_core_after_passive_check(self):
        for state, options in (("missing", {}), ("going", {"bind_status": 1}),
                               ("missing", {"display_status": 1}), ("coming", {"settle_status": 1})):
            with self.subTest(state=state, options=options):
                proc, calls = self.exercise_reload(persisted=True, restore_state=state, **options)
                self.assertNotIn("start nvidia-persistenced", calls)
                self.assertNotIn("health:post", calls)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia_rs is not live", proc.stderr)

    def test_persistence_start_timeout_stops_reload_without_gpu_probe(self):
        for options in ({}, {"bind_status": 1}, {"display_status": 1}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, start_timeout=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)
                self.assertEqual(calls.count("is-active --quiet nvidia-persistenced"), 0, calls)
                self.assertNotIn("health:post", calls)
                self.assertIn("systemd job may still be running", proc.stderr)

    def test_settle_failure_restores_persistence_before_reporting_exit_three(self):
        for options, expected in (({}, 3), ({"start_status": 1}, 1),
                                  ({"start_timeout": True}, 1), ({"bind_status": 1}, 1)):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload(persisted=True, settle_status=1, **options)
                self.assertEqual(proc.returncode, expected, proc.stderr)
                self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)
                if not options.get("start_timeout"):
                    self.assertIn("start nvidia-persistenced", calls)
                self.assertNotIn("health:post", calls)

    def test_fresh_load_does_not_restart_persistence(self):
        proc, calls = self.exercise_reload(fresh=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("start nvidia-persistenced", calls)

    def test_does_not_start_persistence_when_new_core_insertion_fails(self):
        proc, calls = self.exercise_reload(persisted=True, insmod_status=1)
        self.assertNotEqual(proc.returncode, 0)
        self.assertNotIn("start nvidia-persistenced", calls)


    def test_dev_reload_reports_settle_failure_after_alias_restore(self):
        for status in (1, 124):
            with self.subTest(status=status):
                proc, calls = self.exercise_reload(settle_status=status)
                self.assertEqual(proc.returncode, 3)
                self.assertIn("udev settle failed", proc.stderr)
                self.assertIn("bash tools/bind_dev_nodes.sh --bind", proc.stdout)
                self.assertNotIn("health:post", calls)

    def test_capture_run_library_path_survives_sudo(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = root / "tools/ioctl_capture"
            tools.mkdir(parents=True)
            for name in ("capture_stock.sh", "nv_ioctl_capture.c"):
                shutil.copyfile(REPO / "tools/ioctl_capture" / name, tools / name)
            fake_sudo = root / "fake-sudo"
            # Model sudo's environment filtering without gaining privileges.
            fake_sudo.write_text('#!/bin/sh\nunset LD_LIBRARY_PATH\nexec "$@"\n')
            fake_sudo.chmod(0o755)
            env = dict(os.environ, CAPTURE_SUDO=str(fake_sudo),
                       CAPTURE_TIMEOUT="10", LD_LIBRARY_PATH="/inherited")
            env.pop("LD_PRELOAD", None)
            env.pop("NV_CAPTURE_ALLOW_WORKLOAD_FAIL", None)
            env.pop("NV_CAPTURE_ROOT", None)
            env.pop("NV_CAPTURE_BUILD_DIR", None)
            explicit = str(root / "versioned libs") + ":/another"
            for value, sudo, expected, status in (
                (None, True, "", 0),
                ("", True, "", 0),
                (explicit, True, explicit, 0),
                (explicit, False, explicit, 0),
                (explicit, True, explicit, 7),
                (None, False, "/inherited", 0),
            ):
                with self.subTest(value=value, sudo=sudo, status=status):
                    run_env = env.copy()
                    run_env.pop("NV_CAPTURE_LIBRARY_PATH", None)
                    if value is not None:
                        run_env["NV_CAPTURE_LIBRARY_PATH"] = value
                    if not sudo:
                        run_env.pop("CAPTURE_SUDO")
                    proc = subprocess.run(
                        ["sh", str(tools / "capture_stock.sh"), "run", "library-path", "--",
                         "sh", "-c", 'printf "%s\\n%s\\n" "${LD_LIBRARY_PATH:-}" "$1"; exit "$2"',
                         "_", "argument with spaces", str(status)],
                        env=run_env, capture_output=True, text=True, timeout=20,
                    )
                    self.assertEqual(proc.returncode, status, proc.stdout + proc.stderr)
                    self.assertEqual((root / "captures/library-path.stdout").read_text(),
                                     expected + "\nargument with spaces\n")

    def test_capture_run_library_path_preserves_equals_in_executable(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tools = root / "tools/ioctl_capture"
            tools.mkdir(parents=True)
            for name in ("capture_stock.sh", "nv_ioctl_capture.c"):
                shutil.copyfile(REPO / "tools/ioctl_capture" / name, tools / name)
            fake_sudo = root / "fake-sudo"
            fake_sudo.write_text('#!/bin/sh\nunset LD_LIBRARY_PATH\nexec "$@"\n')
            fake_sudo.chmod(0o755)
            workload = root / "work=load"
            workload.write_text('#!/bin/sh\nprintf "%s\\n" "$LD_LIBRARY_PATH"\nprintf "<%s>\\n" "$@"\n')
            workload.chmod(0o755)
            explicit = str(root / "versioned libs")
            env = {"PATH": os.environ["PATH"], "LC_ALL": "C",
                   "CAPTURE_SUDO": str(fake_sudo), "CAPTURE_TIMEOUT": "10",
                   "NV_CAPTURE_LIBRARY_PATH": explicit}
            for args in ([], ["key=value", "argument with spaces"]):
                with self.subTest(args=args):
                    proc = subprocess.run(
                        ["sh", str(tools / "capture_stock.sh"), "run", "equals", "--",
                         str(workload), *args], env=env, capture_output=True, text=True,
                        timeout=20,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                    expected = explicit + "\n" + ("".join(f"<{arg}>\n" for arg in args) or "<>\n")
                    self.assertEqual((root / "captures/equals.stdout").read_text(), expected)

    def test_capture_restore_finalizes_live_core_without_hiding_reload_failure(self):
        for reload_rc, state, trigger_rc, health_rc in (
            (0, "live", 0, 0), (3, "live", 0, 0), (3, "live", 9, 0),
            (0, "live", 9, 0), (2, None, 0, 0), (1, "live", 0, 0),
            (7, "live", 0, 0), (3, None, 0, 0), (3, "coming", 0, 0), (3, "going", 0, 0),
            (3, "live", 0, 1),
        ):
            with self.subTest(reload=reload_rc, state=state, trigger=trigger_rc, health=health_rc):
                with mount_fixture_dir() as td:
                    root = Path(td)
                    (root / "tools/ioctl_capture").mkdir(parents=True)
                    (root / "bin").mkdir()
                    (root / "dev").mkdir()
                    (root / "dev/nvidia0").touch()
                    if state is not None:
                        (root / "sys/module/nvidia").mkdir(parents=True)
                        module = root / "sys/module/nvidia_rs"
                        module.mkdir(parents=True)
                        (module / "initstate").write_text(state + "\n")
                    source = paths_under((REPO / "tools/ioctl_capture/capture_stock.sh").read_text(), root,
                                         ("sys", "proc", "dev"))
                    script = root / "tools/ioctl_capture/capture_stock.sh"
                    script.write_text(source)
                    # no root/run/systemd/system: the gate lets the restore go on without a query
                    bind_units_gate_into(root)
                    (root / "tools/dev_reload.sh").write_text(f"exit {reload_rc}\n")
                    (root / "tools/dev_health.sh").write_text(
                        f'printf "health:%s\\n" "$1"\nexit {health_rc}\n')
                    for name, body in {
                        "sync": "exit 0\n",
                        "sudo": 'case "$1" in\n'
                        'udevadm) printf "misc-replay\\n"; exit "$TRIGGER_STATUS" ;;\n'
                        'sh) printf "prepare-memory\\n"; exit 0 ;;\n'
                        'rm|rmmod) echo "cleanup:$*" ;;\n'
                        '*) exit 97 ;;\nesac\n',
                    }.items():
                        path = root / "bin" / name
                        path.write_text("#!/bin/sh\n" + body)
                        path.chmod(0o755)
                    env = dict(os.environ, PATH=f"{root / 'bin'}:{os.environ.get('PATH') or os.defpath}",
                               NV_RS_CAPTURE_BDF="0000:01:00.0",
                               TRIGGER_STATUS=str(trigger_rc))
                    proc = subprocess.run(["sh", str(script), "restore"], env=env,
                                          capture_output=True, text=True, timeout=5)
                    self.assertEqual(proc.returncode, reload_rc or trigger_rc, proc.stderr)
                    self.assertIn("prepare-memory", proc.stdout)
                    if state is None:
                        self.assertIn("cleanup:rm", proc.stdout)
                        self.assertIn(str(root / "dev/nvidia0"), proc.stdout)
                    else:
                        self.assertNotIn("cleanup:", proc.stdout)
                    self.assertEqual("misc-replay" in proc.stdout,
                                     reload_rc == 0 or (reload_rc == 3 and state == "live" and health_rc == 0))
                    self.assertEqual("health:pre" in proc.stdout, reload_rc == 3 and state == "live")
                    self.assertNotIn("health:post", proc.stdout)

    def test_snapshot_failure_stops_reload_before_teardown(self):
        for status in (1, 126):
            with self.subTest(status=status):
                proc, calls = self.exercise_reload("nvidia12", snapshot_status=status, persisted=True)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("cannot snapshot device aliases; no reload attempted", proc.stderr)
                self.assertIn("sudo:bash tools/bind_dev_nodes.sh --list-bound", proc.stderr)
                self.assertNotIn("service:", calls)
                for action in ("sudo:rmmod", "sudo:insmod", "--unbind"):
                    self.assertNotIn(action, proc.stdout + proc.stderr)

    def test_failed_unbind_restores_saved_aliases_without_unloading(self):
        proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", unbind_status=1)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("bash tools/bind_dev_nodes.sh --bind --only nvidiactl nvidia-uvm", proc.stdout)
        self.assertNotIn("sudo:rmmod", proc.stderr)
        self.assertNotIn("sudo:insmod", proc.stderr)

    def test_failed_unbind_restores_persistence_without_unloading(self):
        for options in ({}, {"bind_status": 1}, {"start_status": 1},
                        {"verify_status": 1}, {"start_timeout": True}):
            with self.subTest(options=options):
                proc, calls = self.exercise_reload("nvidiactl nvidia-uvm",
                    unbind_status=1, persisted=True, **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("failed to unbind", proc.stderr)
                self.assertIn("bash tools/bind_dev_nodes.sh --bind --only", proc.stdout)
                self.assertNotIn("sudo:rmmod", proc.stderr)
                self.assertNotIn("sudo:insmod", proc.stderr)
                self.assertNotIn("health:post", calls)
                self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)
                self.assertEqual(calls.count("health:pre"), 2, calls)
                if options.get("start_timeout"):
                    self.assertIn("systemd job may still be running", proc.stderr)
                    self.assertNotIn("is-active --quiet", calls)
                else:
                    self.assertEqual(calls.count("start nvidia-persistenced"), 1, calls)

    def test_display_timeout_does_not_restore_aliases_or_persistence(self):
        for module in ("nvidia_rs_modeset", "nvidia_rs_drm"):
            for status in (124, 1):
                with self.subTest(module=module, status=status):
                    proc, calls = self.exercise_reload("nvidia-modeset", persisted=True,
                                                       display_failure=(module, status))
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn(f"fixture-rmmod:{module}", proc.stderr)
                    self.assertIn("service:stop nvidia-persistenced", calls)
                    self.assertNotIn("sudo:insmod", proc.stderr)
                    output = proc.stdout + proc.stderr + calls
                    for action in ("--bind --only", "service:start nvidia-persistenced"):
                        if status == 124:
                            self.assertNotIn(action, output)
                        else:
                            self.assertIn(action, output)
                    if status == 1:
                        self.assertEqual(calls.count("health:pre"), 2, calls)
                        self.assertEqual(calls.count("timeout:--kill-after=5s 30s"), 2, calls)

    def test_display_rmmod_failure_refuses_persistence_restore_when_unhealthy_or_non_live(self):
        for module in ("nvidia_rs_modeset", "nvidia_rs_drm"):
            for options in ({"restore_health_status": 1}, {"restore_state": "going"},
                            {"restore_state": "missing"}):
                with self.subTest(module=module, options=options):
                    proc, calls = self.exercise_reload("nvidia-modeset", persisted=True,
                                                       display_failure=(module, 1), **options)
                    self.assertEqual(proc.returncode, 1, proc.stderr)
                    self.assertIn("bash tools/bind_dev_nodes.sh --bind --only", proc.stdout)
                    self.assertNotIn("service:start nvidia-persistenced", calls)

    def test_reload_restores_only_saved_mounts_including_gpu_only(self):
        for aliases in ("", "nvidia12", "nvidia-uvm nvidia12 nvidia-modeset"):
            with self.subTest(aliases=aliases):
                proc, calls = self.exercise_reload(aliases)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                calls = [line for line in proc.stdout.splitlines()
                         if line.startswith("bash tools/bind_dev_nodes.sh")]
                expected = ["bash tools/bind_dev_nodes.sh --unbind --only".split() + aliases.split()]
                if aliases:
                    expected.append(["bash", "tools/bind_dev_nodes.sh", "--bind", "--only"] + aliases.split())
                self.assertEqual([line.split() for line in calls], expected)

    PROBE = "probe:show -p LoadState --value nvdriver-bind@probe.service\n"

    def test_a_host_with_the_nixos_bind_template_refuses_the_reload(self):
        # Under a running systemd, where systemctl reports the NixOS module's nvdriver-bind@ template
        # installed (an instance loaded, or masked), or cannot say, the reload refuses before it
        # changes anything: after the query, no health check, snapshot, sudo, rmmod or insmod.
        # not-found (the harness default) lets it go on.
        refused = "refusing: the NixOS module's nvdriver-bind@ units own the"
        unknown = "cannot tell whether the NixOS module's nvdriver-bind@ units are installed; no reload attempted"
        for options, message in (({"units_state": "loaded"}, refused), ({"units_state": "masked"}, refused),
                                 ({"units_query_status": 1}, unknown)):
            for persisted in (False, True):
                with self.subTest(persisted=persisted, **options):
                    proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", persisted=persisted, **options)
                    self.assertEqual(proc.returncode, 1, proc.stderr)
                    self.assertIn(message, proc.stderr)
                    if message == refused:
                        self.assertIn("Load the new build by hand as docs/NIX.md describes", proc.stderr)
                        self.assertIn("modprobe -c | grep '^options nvidia_rs'", proc.stderr)
                    self.assertNotIn("sudo:", proc.stderr)
                    self.assertEqual(proc.stdout, "")
                    self.assertEqual(calls, self.PROBE)
        proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", units_state="not-found")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(calls.startswith(self.PROBE), calls)
        self.assertIn("sudo:insmod", proc.stderr)
        self.assertIn("health:post", calls)

    def test_a_reload_from_the_capture_restore_takes_its_check(self):
        # capture_stock.sh restore asked before it unloaded the stock modules, and passes its PID: the
        # reload asks no second time. The value counts only from that caller.
        restore = "sh /repo/tools/ioctl_capture/capture_stock.sh restore"
        proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", units_state="loaded", caller=restore,
                                           handoff="caller")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("probe:", calls)
        self.assertIn("sudo:insmod", proc.stderr)
        for options in ({"caller": restore, "handoff": "passed"}, {"caller": "bash", "handoff": "caller"},
                        {"caller": "sh /repo/tools/ioctl_capture/capture_stock.sh swap", "handoff": "caller"},
                        {"caller": "sh /tmp/notcapture_stock.sh restore", "handoff": "caller"},
                        {"handoff": "caller"}):
            with self.subTest(**options):
                proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", units_state="loaded", **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("refusing: the NixOS module's nvdriver-bind@ units own the", proc.stderr)
                self.assertEqual(calls, self.PROBE)

    def test_a_host_without_a_running_systemd_reloads_without_asking_it(self):
        # Without /run/systemd/system no unit can hold the aliases: the reload asks systemctl nothing
        # and goes on, whatever the query would have said.
        for options in ({"units_state": "loaded"}, {"units_query_status": 1}):
            with self.subTest(**options):
                proc, calls = self.exercise_reload("nvidiactl nvidia-uvm", systemd_running=False, **options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertNotIn("probe:", calls)
                self.assertIn("sudo:insmod", proc.stderr)
                self.assertIn("health:post", calls)

    def run_bind_units_gate(self, *args, systemd_running=True, units_state="not-found",
                            units_query_status=0, extra_env=()):
        # tools/bind_units_gate.sh ARGS under a root that has run/systemd/system unless
        # systemd_running is false, with UNITS_PROBE_STUB as systemctl; returns its result and log.
        with mount_fixture_dir() as td:
            root = Path(td)
            gate = bind_units_gate_into(root)
            if systemd_running:
                (root / "run/systemd/system").mkdir(parents=True)
            (root / "bin").mkdir()
            systemctl = root / "bin/systemctl"
            systemctl.write_text("#!/bin/sh\n" + UNITS_PROBE_STUB + "exit 97\n")
            systemctl.chmod(0o755)
            env = dict(os.environ, PATH=f"{root / 'bin'}:{os.environ.get('PATH') or os.defpath}", TEST_ROOT=td,
                       TEST_UNITS_STATE=units_state, TEST_UNITS_QUERY_STATUS=str(units_query_status))
            env.pop("NV_RS_BIND_UNITS_GATE", None)
            env.update(extra_env)
            proc = subprocess.run(["sh", str(gate), *args], env=env, capture_output=True, text=True,
                                  timeout=5)
            log = root / "services.log"
            return proc, log.read_text() if log.exists() else ""

    def test_the_bind_units_gate_asks_systemd_only_where_it_runs_and_fails_closed(self):
        # Without run/systemd/system it passes without a query. Under systemd, not-found passes;
        # any other state refuses with CONCLUSION and the hints; a failed query refuses with
        # CONCLUSION alone. No arguments is a usage error, before any query.
        args = ("no change attempted", "first hint", "second hint")
        refused = ("refusing: the NixOS module's nvdriver-bind@ units own the /dev/nvidia* aliases"
                   " here; no change attempted\nfirst hint\nsecond hint\n")
        unknown = ("cannot tell whether the NixOS module's nvdriver-bind@ units are installed;"
                   " no change attempted\n")
        for options, rc, stderr, calls in (
            ({"systemd_running": False, "units_state": "loaded"}, 0, "", ""),
            ({"systemd_running": False, "units_query_status": 1}, 0, "", ""),
            ({}, 0, "", self.PROBE),
            ({"units_state": "loaded"}, 1, refused, self.PROBE),
            ({"units_state": "masked"}, 1, refused, self.PROBE),
            ({"units_query_status": 1}, 1, unknown, self.PROBE),
            # what sh reports when systemctl is not on PATH
            ({"units_state": "", "units_query_status": 127}, 1, unknown, self.PROBE),
            # dev_reload.sh alone takes the capture restore's check, and only from that caller
            ({"units_state": "loaded", "extra_env": {"NV_RS_BIND_UNITS_GATE": "passed"}}, 1, refused, self.PROBE),
        ):
            with self.subTest(**options):
                proc, log = self.run_bind_units_gate(*args, **options)
                self.assertEqual((proc.returncode, proc.stderr, log), (rc, stderr, calls))
                self.assertEqual(proc.stdout, "")
        proc, log = self.run_bind_units_gate(units_state="loaded")
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("usage:", proc.stderr)
        self.assertEqual(log, "")

    def exercise_capture_gate(self, subcommand, units_state, units_query_status=0):
        # capture_stock.sh SUBCOMMAND under a running systemd, with UNITS_PROBE_STUB as systemctl;
        # sudo, sync, tools/dev_health.sh and tools/dev_reload.sh only log their calls. The stock
        # modules are missing, so a swap the gate lets through stops after its health check.
        with mount_fixture_dir() as td:
            root = Path(td)
            (root / "tools/ioctl_capture").mkdir(parents=True)
            (root / "run/systemd/system").mkdir(parents=True)
            bdf = "0000:01:00.0"
            (root / "sys/bus/pci/devices" / bdf).mkdir(parents=True)
            source = paths_under((REPO / "tools/ioctl_capture/capture_stock.sh").read_text(), root,
                                 ("sys", "proc", "dev"))
            script = root / "tools/ioctl_capture/capture_stock.sh"
            script.write_text(source)
            bind_units_gate_into(root)
            for name in ("dev_health", "dev_reload"):
                (root / f"tools/{name}.sh").write_text(
                    f'printf "{name}:%s\\n" "$*" >> "$TEST_ROOT/services.log"\n'
                    # whether NV_RS_BIND_UNITS_GATE names the caller
                    'gate=${NV_RS_BIND_UNITS_GATE:-}\n'
                    '[ "$gate" != "$PPID" ] || gate=caller\n'
                    'printf "gate:%s\\n" "$gate" >> "$TEST_ROOT/services.log"\n')
            (root / "bin").mkdir()
            for name, body in {
                "systemctl": UNITS_PROBE_STUB +
                'printf "systemctl:%s\\n" "$*" >> "$TEST_ROOT/services.log"\n',
                "sudo": 'printf "sudo:%s\\n" "$*" >> "$TEST_ROOT/services.log"\n',
                "sync": 'printf "sync\\n" >> "$TEST_ROOT/services.log"\n',
            }.items():
                path = root / "bin" / name
                path.write_text("#!/bin/sh\n" + body)
                path.chmod(0o755)
            env = dict(os.environ, PATH=f"{root / 'bin'}:{os.environ.get('PATH') or os.defpath}", TEST_ROOT=td,
                       NV_RS_CAPTURE_BDF=bdf, STOCK_SRC=str(root / "stock"),
                       TEST_UNITS_STATE=units_state, TEST_UNITS_QUERY_STATUS=str(units_query_status))
            env.pop("NV_RS_BIND_UNITS_GATE", None)
            proc = subprocess.run(["sh", str(script), subcommand], env=env, capture_output=True,
                                  text=True, timeout=10)
            log = root / "services.log"
            return proc, log.read_text() if log.exists() else "", root

    def test_the_stock_capture_swap_and_restore_refuse_before_any_change_under_the_bind_units(self):
        # Where the NixOS module's units are installed, or systemctl cannot say, swap and restore
        # stop after the query: no health check, sync, sudo (so no unbind, rmmod, insmod or
        # modprobe), and no tools/dev_reload.sh.
        not_supported = "A stock capture round trip is not supported where the NixOS nvdriver-bind@ units"
        for subcommand in ("swap", "restore"):
            for options, message in (
                ({"units_state": "loaded"}, "refusing: the NixOS module's nvdriver-bind@ units own the"),
                ({"units_state": "not-found", "units_query_status": 1}, "cannot tell whether"),
            ):
                with self.subTest(subcommand=subcommand, **options):
                    proc, log, _ = self.exercise_capture_gate(subcommand, **options)
                    self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                    self.assertIn(message, proc.stderr)
                    self.assertIn(f"; no {subcommand} attempted", proc.stderr)
                    self.assertEqual(not_supported in proc.stderr, "units_query_status" not in options)
                    self.assertEqual(log, self.PROBE)
                    self.assertEqual(proc.stdout, "")

    def test_the_stock_capture_goes_on_where_the_bind_units_are_not_installed(self):
        proc, log, root = self.exercise_capture_gate("swap", "not-found")
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertEqual(log, self.PROBE + "dev_health:pre\ngate:\n")
        self.assertIn(f"missing {root}/stock/nvidia.ko", proc.stdout)
        proc, log, _ = self.exercise_capture_gate("restore", "not-found")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertTrue(log.startswith(self.PROBE + "sync\nsudo:sh -c "), log)
        # dev_reload takes the restore's check as its own, so a second query cannot fail it halfway
        self.assertIn("dev_reload:\ngate:caller\n", log)
        self.assertEqual(log.count("probe:"), 1, log)
        self.assertIn("sudo:udevadm trigger", log)

    def test_the_unbind_before_the_teardown_drops_the_capability_nodes(self):
        # The alias unbind before the teardown passes NV_RS_UNBIND_DROP_CAPS=1 to the helper; the
        # rebind after the reload, or after an unbind that failed, does not.
        drop = ("sudo:NV_RS_UNBIND_DROP_CAPS=1 NV_RS_BIND_LOCK_WAIT=60 bash tools/bind_dev_nodes.sh --unbind --only "
                "nvidiactl nvidia-uvm")
        rebind = "sudo:bash tools/bind_dev_nodes.sh --bind --only nvidiactl nvidia-uvm"
        for unbind_status, rc in ((0, 0), (1, 1)):
            with self.subTest(unbind_status=unbind_status):
                proc, _ = self.exercise_reload("nvidiactl nvidia-uvm", unbind_status=unbind_status)
                self.assertEqual(proc.returncode, rc, proc.stderr)
                self.assertEqual([line for line in proc.stderr.splitlines()
                                  if line.startswith("sudo:") and "bind_dev_nodes.sh --" in line
                                  and "--list-bound" not in line],
                                 [drop, rebind])


class TestBindDevNodesArguments(unittest.TestCase):
    def run_script(self, args, uvm_entry=None, node_names=(), unbind_success=False,
                   foreign_mount_ns=False, extra_env=None, container_marker=False):
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("bash not available")
        with mount_fixture_dir() as td:
            root = Path(td)
            for name in ("dev", "sys", "proc", "bin"):
                (root / name).mkdir()
            (root / "run/nvdriver").mkdir(parents=True)
            modules = root / "sys/module"
            (modules / "nvidia_rs").mkdir(parents=True)
            if uvm_entry == "stock":
                (modules / "nvidia_uvm").mkdir()
            elif uvm_entry:
                (modules / uvm_entry).mkdir(exist_ok=True)
                (modules / "nvidia_uvm").symlink_to(uvm_entry)
            # Redirect fixed device paths and trap commands so regressions cannot
            # touch host devices. The stub makes an accidental --unbind observable.
            source = sandboxed_bind_script(root)
            script = root / "bind_dev_nodes.sh"
            script.write_text(source)
            for name in ("nvidiactl", *node_names):
                (root / "dev" / name).touch()
            if container_marker:
                (root / ".dockerenv").touch()
            if foreign_mount_ns:
                for pid in ("1", "self"):
                    (root / "proc" / pid / "ns").mkdir(parents=True)
                    (root / "proc" / pid / "ns" / "mnt").touch()
            log = root / "commands.log"
            # With unbind_success, awk (the mountinfo reader) lists no mounts and rm succeeds.
            for name in ("mount", "umount", "mknod", "mv", "chmod", "rm", "rmdir",
                         "mkdir", "touch", "stat", "grep", "awk", "cat"):
                command = root / "bin" / name
                status = {"awk": 0, "rm": 0}.get(name, 97) if unbind_success else 97
                command.write_text(
                    '#!/bin/sh\n'
                    'printf "%s\\n" "${0##*/} $*" >> "$NODE_COMMAND_LOG"\n'
                    f'exit {status}\n'
                )
                command.chmod(0o755)
            # the run's lock is free at once
            (root / "bin/flock").write_text("#!/bin/sh\nexit 0\n")
            (root / "bin/flock").chmod(0o755)
            env = bind_dev_nodes_env(PATH=str(root / "bin"), NODE_COMMAND_LOG=str(log), **(extra_env or {}))
            proc = subprocess.run(
                [bash, str(script), *args],
                env=env, capture_output=True, text=True, timeout=5,
            )
            return proc, log.read_text() if log.exists() else ""

    def test_unbind_ignores_noncanonical_gpu_names(self):
        valid = ("nvidia0", "nvidia12", "nvidia-uvm", "nvidia-modeset")
        foreign = ("nvidia0-backup", "nvidia1old", "nvidia01", "nvidia00", "nvidia12.bak")
        proc, calls = self.run_script(["--unbind"], node_names=valid + foreign,
                                      unbind_success=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        removals = [Path(line.split()[-1]).name for line in calls.splitlines()
                    if line.startswith("rm ")]
        self.assertCountEqual(removals, ("nvidiactl", *valid))
        for name in foreign:
            self.assertNotIn(f"/{name}", calls)

    def test_rejects_invalid_arguments_before_device_operations(self):
        for args in (
            ["--bind", "extra"], ["--unbind", "--help"], ["--unbind", "extra"],
            ["--help", "extra"], ["-h", "extra"], ["--bogus"], [""],
            ["--bind", "--only", "../nvidia0"], ["--unbind", "--only", "nvidia01"],
            ["--bind", "--only", "nvidia0", "nvidia0"], ["--list-bound", "--only"],
        ):
            with self.subTest(args=args):
                proc, calls = self.run_script(args)
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("Usage:", proc.stderr)
                self.assertEqual(calls, "")

    def test_help_exits_before_device_checks(self):
        for args in (["--help"], ["-h"]):
            with self.subTest(args=args):
                proc, calls = self.run_script(args)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("Usage:", proc.stdout)
                self.assertEqual(proc.stderr, "")
                self.assertEqual(calls, "")

    def test_default_mode_remains_bind(self):
        for args in ([], ["--bind"]):
            with self.subTest(args=args):
                proc, calls = self.run_script(args)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia-rs-rmapi-ctl not found", proc.stderr)
                self.assertEqual(calls, "")

    def test_bind_refuses_a_foreign_mount_namespace(self):
        proc, calls = self.run_script(["--bind"], foreign_mount_ns=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("not in the host mount namespace", proc.stderr)
        self.assertEqual(calls, "")
        proc, _ = self.run_script(["--bind"], foreign_mount_ns=True,
                                  extra_env={"NV_RS_BIND_ALLOW_NONHOST_NS": "1"})
        self.assertNotIn("not in the host mount namespace", proc.stderr)

    def test_bind_refuses_a_container_marker(self):
        proc, calls = self.run_script(["--bind"], container_marker=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("not in the host mount namespace", proc.stderr)
        self.assertEqual(calls, "")

    def test_builtin_uvm_sysfs_alias_allows_binding(self):
        proc, calls = self.run_script(["--bind"], uvm_entry="nvidia_rs")
        self.assertIn("nvidia-rs-rmapi-ctl not found", proc.stderr)
        self.assertEqual(calls, "")

    def test_stock_or_foreign_uvm_entry_blocks_binding(self):
        for entry in ("stock", "other_module"):
            with self.subTest(entry=entry):
                proc, calls = self.run_script(["--bind"], uvm_entry=entry)
                self.assertIn("stock NVIDIA kernel module", proc.stderr)
                self.assertEqual(calls, "")

    LEFT = "dev/.nvdriver.Left01"

    def bind_with_major_nodes(self, failing=(), existing=False, kernel_devices=False, records="made", covered=(),
                              bound=(), earlier_record=None, left=None, left_link=False, record_extra=(),
                              foreign=False, record_blocked=False, renumbered=False,
                              source_changes=None, closed=False, claim=False, interrupting=(),
                              left_identity=None, udev_deadline=False, record_unreadable=False,
                              left_parent=None, symlinked_source=False, record_readonly=False,
                              left_record=False):
        """--bind while nvidia_rs owns major 195: (process, logged commands, temporary root).

        The commands named in failing are logged and then fail, and those in interrupting do what
        they do here and then kill the run. A node the stubbed mknod makes has the
        identity 0:NAME (see new_record), and with record_blocked a directory stands where the record of
        the one made for /dev/nvidiactl is written. With existing, /dev/nvidiactl and
        /dev/nvidia3 are already there with their device numbers: regular files stand in for the
        nodes, and stat reports 644 root:root for nvidiactl and its source's 660 root:26 for nvidia3,
        or with renumbered stat gives /dev/nvidiactl another device number. With closed, an --unbind
        closed /dev/nvidiactl: its record (with records "made") says so, and stat gives it mode 0 and
        the group 26 until the stubbed udevadm succeeds, and then 640, or 0 again with closed "stays"
        (rules that give it mode 0); with closed "pending" its record says a run changing its mode was
        cut short, and its mode is still 640. With source_changes "once",
        the first stat of /dev/nvidia-rs-rmapi-ctl's mode and owner gives 666 root:root and later ones
        its usual 660 root:26, and with "always" the two alternate; with "matching" the first gives
        nvidiactl's own 644 root:root. records says whether the
        script made them: "made" records their identities, "none" records nothing, and "replaced"
        records other ones; earlier_record names one more record. With kernel_devices, nvidia_rs
        registered both numbers as devices (compat_chardev_major=1). /dev is a mount of its own, the
        names in covered (sources, or a staging directory) have someone else's mount on them, and the
        stock paths in bound have a bind of their source. With left, the staging record names LEFT, a directory a run cut short
        left with those entries in it (a name ending in "/" is a directory), or with left_link a
        symlink to one; the record gives its identity, or left_identity; record_extra adds lines to
        that record, with {root} for root, and with record_unreadable it is a directory; the record
        gives the identity of root/dev as LEFT's parent, or left_parent. With symlinked_source the
        control node is a symlink to a file. With left_record, the first entry left in LEFT has a pending
        record (self.left_record names it). With record_readonly no file can be made in
        root/run/nvdriver (its lock is there already). With
        udev_deadline, udevadm runs out of time. With foreign, a
        /dev/.nvdriver and a /dev/.nvdriver.Other1 the record does not name hold nodes. mktemp is the
        real one; mknod and the rest only log. rm, rmdir and mv log too: rm removes files in
        root/run/nvdriver and root/dev/.nvdriver.*, rmdir records the mode of a directory
        root/dev/.nvdriver.* in self.removed (its path under root to its mode) and removes it, and mv
        logs the records there are as it renames a node onto a path, and renames a file onto the
        staging record or a node's record. mknod logs the last directory the staging record names. With claim, the run
        has NV_RS_BIND_CLAIM (in a missing directory with claim "missing"), and self.claimed says
        whether it created it.
        self.after maps what is left under root/dev/.nvdriver*, root/run/nvdriver and root/elsewhere to
        (mode, a file's text), and self.identities maps each node there with existing to its identity."""
        bash = shutil.which("bash")
        if bash is None or not Path("/dev/null").is_char_device():
            self.skipTest("bash or /dev/null char device not available")
        with mount_fixture_dir() as td:
            root = Path(td)
            for name in ("dev", "sys/module/nvidia_rs", "proc", "bin"):
                (root / name).mkdir(parents=True)
            sources = {"nvidiactl": "nvidia-rs-rmapi-ctl", "nvidia3": "nvidia-rs-rmapi-gpu3"}
            for src in sources.values():
                (root / "dev" / src).write_text("source")
            if symlinked_source:
                (root / "dev/nvidia-rs-rmapi-ctl").rename(root / "dev/nvidia-rs-rmapi-ctl.real")
                (root / "dev/nvidia-rs-rmapi-ctl").symlink_to("nvidia-rs-rmapi-ctl.real")
            # mkdir is stubbed below
            (root / "run/nvdriver/major").mkdir(parents=True)
            if record_blocked:
                Path(self.new_record(root, "nvidiactl")).mkdir()
            staging_record = root / "run/nvdriver/staging"
            if left is not None:
                made = root / ("elsewhere" if left_link else self.LEFT)
                made.mkdir()
                if left_link:
                    (root / self.LEFT).symlink_to(made)
                for entry in left:
                    if entry.endswith("/"):
                        (made / entry).mkdir()
                    else:
                        (made / entry).write_text("node")
                if left_record:
                    staged = (made / left[0]).stat()
                    self.left_record = f"{staged.st_dev}:{staged.st_ino}"
                    (root / "run/nvdriver/major").mkdir(parents=True, exist_ok=True)
                    (root / "run/nvdriver/major" / self.left_record).write_text("pending\n")
                made_at, dev_at = made.stat(), (root / "dev").stat()
                self.left_identity = left_identity or f"{made_at.st_dev}:{made_at.st_ino}"
                self.left_parent = left_parent or f"{dev_at.st_dev}:{dev_at.st_ino}"
                staging_record.write_text(f"{root}/{self.LEFT} {self.left_identity} {self.left_parent}\n")
            if record_unreadable:
                staging_record.mkdir()
            if record_extra:
                with staging_record.open("a") as record:
                    record.write("".join(f"{line.format(root=root)}\n" for line in record_extra))
            if foreign:
                for name, node in ((".nvdriver", "nvidiactl"), (".nvdriver.Other1", "nvidia3")):
                    (root / "dev" / name).mkdir()
                    (root / "dev" / name / node).write_text("node")
            if earlier_record is not None:
                (root / "run/nvdriver/major" / earlier_record).write_text("")
            self.identities = {}
            if existing:
                for dst in ("nvidiactl", "nvidia3"):
                    (root / "dev" / dst).write_text("node")
                    made = (root / "dev" / dst).stat()
                    self.identities[dst] = f"{made.st_dev}:{made.st_ino}"
                    identity = {"made": self.identities[dst], "replaced": f"{made.st_dev}:0"}
                    if records in identity:
                        (root / "run/nvdriver/major" / identity[records]).write_text(
                            f"{'pending' if closed == 'pending' else 'closed'}\n" if closed and dst == "nvidiactl" else "")
            if kernel_devices:
                (root / "sys/dev/char").mkdir(parents=True)
                for minor in (255, 3):
                    (root / f"sys/dev/char/195:{minor}").mkdir()
            (root / "proc/devices").write_text(
                "Character devices:\n195 nvidia-ctl\n195 nvidia-gpu\n235 nvidia-caps\n"
                "Block devices:\n"
            )
            (root / "proc/self").mkdir()
            (root / "proc/self/mountinfo").write_text(
                f"22 1 0:5 / {root}/dev rw,nosuid shared:2 - devtmpfs udev rw\n"
                + "".join(f"{mount_id} 22 0:5 /null {root}/dev/{src} rw,nosuid shared:2 - devtmpfs udev rw\n"
                          for mount_id, src in enumerate(covered, 30))
                + "".join(f"{mount_id} 22 0:5 /{sources[dst]} {root}/dev/{dst} rw,nosuid shared:2 - devtmpfs udev rw\n"
                          for mount_id, dst in enumerate(bound, 50)))
            # regular files stand in for the nodes
            source = sandboxed_bind_script(root).replace(" -c ", " -f ")
            script = root / "bind_dev_nodes.sh"
            script.write_text(source)
            log = root / "commands.log"
            real_rm, real_rmdir, real_stat = tool("rm"), tool("rmdir"), tool("stat")
            run_dir, staging, removed = root / "run/nvdriver", root / "dev/.nvdriver", root / "removed"
            if closed and closed != "pending":
                (root / "closed").write_text("")
            for name in ("mknod", "chmod", "chown", "mount", "umount", "rm", "rmdir", "mkdir", "mv", "udevadm"):
                cmd = root / "bin" / name
                status = 1 if name in failing else 0
                cmd.write_text(
                    '#!/bin/sh\n'
                    'printf "%s\\n" "${0##*/} $*" >> "$NODE_COMMAND_LOG"\n'
                    # the records there are as a node is renamed onto its path
                    + ('for path do :; done\n'
                       f'records=$(cd "{run_dir}/major" 2>/dev/null || exit 0; LC_ALL=C; for r in *; do [ ! -e "$r" ] || printf " %s" "$r"; done)\n'
                       'printf "record %s%s\\n" "$path" "$records" >> "$NODE_COMMAND_LOG"\n'
                       f'case "$path" in "{staging_record}"|"{run_dir}/major/"*) exec {tool("mv")} "$@" ;; esac\n'
                       if name == "mv" else "")
                    # the mode and owner a node the stubs "made" has, as stat gives them
                    + (f'[ "$1" != -m ] || {{ echo "$2" > "{root}/mode.${{3##*/}}"; echo 0:0 > "{root}/owner.${{3##*/}}"; }}\n'
                       if name == "mknod" and status == 0 else "")
                    + (f'for path do :; done\n[ -e "$path" ] || echo "$1" > "{root}/{"mode" if name == "chmod" else "owner"}.${{path##*/}}"\n'
                       if name in ("chmod", "chown") and status == 0 else "")
                    # the staging directory recorded last when a node is made
                    + (f'if [ -f "{staging_record}" ]; then\n'
                       f'  while read -r line _; do staged=$line; done < "{staging_record}"\n'
                       '  printf "staging %s\\n" "$staged" >> "$NODE_COMMAND_LOG"\n'
                       'fi\n'
                       if name == "mknod" else "")
                    # files in root/run/nvdriver and the staging directories, and none a path with .. names
                    + (f'for path do case "$path" in */../*|*/..) ;; "{run_dir}"/*|"{staging}".*/*) {real_rm} -f "$path" 2>/dev/null || :; esac; done\n'
                       if name == "rm" and status == 0 else "")
                    # a staging directory's mode as it is removed
                    + (f'for path do case "$path" in */../*|*/..|"{staging}".*/*) ;; "{staging}".*) {real_stat} -c "%a $path" "$path" >> "{removed}"; '
                       f'{real_rmdir} "$path" || exit 1; esac; done\n'
                       if name == "rmdir" and status == 0 else "")
                    # udev applying the rules for the stock name
                    + (f'{real_rm} -f "{root}/closed"\n'
                       if name == "udevadm" and status == 0 and closed != "stays" else "")
                    + ("kill -KILL $PPID\n" if name in interrupting else "")
                    + f'exit {status}\n'
                )
                cmd.chmod(0o755)
            for name in ("grep", "awk", "stat", "flock", "mktemp", "cat"):
                real = shutil.which(name)
                if real is None:
                    self.skipTest(f"{name} not available")
                (root / "bin" / name).symlink_to(os.path.abspath(real))
            # runs the command, so that a stub killing its parent kills the run, or runs out of time
            (root / "bin/timeout").write_text(
                '#!/bin/sh\n'
                + ('printf "%s\\n" "timeout $*" >> "$NODE_COMMAND_LOG"\nexit 124\n' if udev_deadline
                   else 'shift\nexec "$@"\n'))
            (root / "bin/timeout").chmod(0o755)
            # The source nodes' mode and owner, as a udev rule limiting the nvidia_rs nodes would set them.
            (root / "bin/stat").unlink()
            (root / "bin/stat").write_text(
                '#!/bin/sh\n'
                '# a node the stubbed mknod "made" is not there: it has the mode and owner the stubs gave it\n'
                'if [ "$2" = "%a %u %g" ] && [ ! -e "$3" ]; then\n'
                '  mode=0 uid=0 gid=0\n'
                f'  [ ! -f "{root}/mode.${{3##*/}}" ] || read -r mode < "{root}/mode.${{3##*/}}"\n'
                f'  [ ! -f "{root}/owner.${{3##*/}}" ] || IFS=: read -r uid gid < "{root}/owner.${{3##*/}}"\n'
                '  echo "$mode $uid $gid"; exit 0\n'
                'fi\n'
                'if [ "$2" = "%d:%i" ] && [ ! -e "$3" ]; then echo "0:${3##*/}"; exit 0; fi\n'
                'case "$2:$3" in\n'
                + (f'  %a:*/nvidiactl) if [ -e "{root}/closed" ]; then echo 0; else echo 640; fi ;;\n'
                   f'  "%a %u %g":*/nvidiactl) if [ -e "{root}/closed" ]; then echo "0 0 26"; else echo "640 0 26"; fi ;;\n'
                   if closed else "")
                + '  %a:*) echo 660 ;;\n'
                + (f'  "%a %u %g":*/nvidia-rs-rmapi-ctl) if [ -e "{root}/changed" ]; then '
                   + (f'{real_rm} "{root}/changed"; ' if source_changes == "always" else "")
                   + f'echo "660 0 26"; else : > "{root}/changed"; '
                   + f'echo "{"644 0 0" if source_changes == "matching" else "666 0 0"}"; fi ;;\n'
                   if source_changes else "")
                + '  "%a %u %g":*/nvidia-rs-*|"%a %u %g":*/nvidia3) echo "660 0 26" ;;\n'
                '  "%a %u %g":*) echo "644 0 0" ;;\n'
                f'  %t:%T:*/nvidiactl) echo {"c3:0" if renumbered else "c3:ff"} ;;\n'
                '  %t:%T:*/nvidia3) echo c3:3 ;;\n'
                f'  *) exec {tool("stat")} "$@" ;;\n'
                'esac\n'
            )
            (root / "bin/stat").chmod(0o755)
            env = bind_dev_nodes_env(PATH=str(root / "bin"), NODE_COMMAND_LOG=str(log),
                                     **({"NV_RS_BIND_CLAIM": str(root / ("missing/claim" if claim == "missing" else "claim"))}
                                        if claim else {}))
            if record_readonly:
                (run_dir / "bind_dev_nodes.lock").touch()
                run_dir.chmod(0o555)
            try:
                proc = subprocess.run(
                    [bash, str(script), "--bind"],
                    env=env, capture_output=True, text=True, timeout=5,
                )
            finally:
                run_dir.chmod(0o755)
            self.claimed = (root / "claim").exists()
            self.removed = {}
            for line in removed.read_text().splitlines() if removed.exists() else []:
                mode, path = line.split(" ", 1)
                self.removed[str(Path(path).relative_to(root))] = int(mode, 8)
            self.after = {}
            for path in root.rglob("*"):
                where = str(path.relative_to(root))
                if where.startswith(("dev/.nvdriver", "run/nvdriver", "elsewhere")):
                    info = path.lstat()
                    self.after[where] = (stat.S_IMODE(info.st_mode),
                                         path.read_text() if stat.S_ISREG(info.st_mode) else None)
            return proc, log.read_text().splitlines() if log.exists() else [], root

    def test_bind_enforces_nvidia_caps_modes(self):
        proc, lines, root = self.bind_with_major_nodes()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        caps = f"{root}/dev/nvidia-caps"
        self.assertIn(f"mknod -m 400 {caps}/nvidia-cap1 c 235 1", lines)
        self.assertIn(f"chmod 400 {caps}/nvidia-cap1", lines)
        self.assertIn(f"mknod -m 444 {caps}/nvidia-cap2 c 235 2", lines)
        self.assertIn(f"chmod 444 {caps}/nvidia-cap2", lines)
        self.assertIn(f"mknod -m 400 {caps}/nvidia-cap4323 c 235 4323", lines)
        self.assertIn(f"chmod 400 {caps}/nvidia-cap4323", lines)

    @staticmethod
    def new_record(root, dst):
        """Where a run records the node the stubbed mknod makes for /dev/dst: its identity is 0:dst."""
        return f"{root}/run/nvdriver/major/0:{dst}"

    @classmethod
    def node_lines(cls, lines, root, dst):
        """The logged commands that name the major-195 path dst, the node made for it or its record,
        with the records the mv stub found as it renamed a node onto dst: (those lines, the path, the
        new node's path or None)."""
        path = f"{root}/dev/{dst}"
        new = next((line.split()[3] for line in lines
                    if line.startswith("mknod -m 0 ") and line.split()[3].endswith(f"/{dst}")), None)
        named = {path, new, cls.new_record(root, dst)}
        return [line for line in lines if named & set(line.split())], path, new

    def test_major_nodes_get_their_record_before_their_path_and_their_settings_after(self):
        # A node made with its source's mode would give its group and owner bits to root:root until the
        # chown. It is made with no access in the run's staging directory, and its record is written
        # before the node is renamed onto the path, the one step that publishes both. Only then does
        # it take its source's owner and mode, as they are by then.
        proc, lines, root = self.bind_with_major_nodes()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for src, dst, minor, records in (("nvidia-rs-rmapi-ctl", "nvidiactl", 255, "0:nvidiactl"),
                                         ("nvidia-rs-rmapi-gpu3", "nvidia3", 3, "0:nvidia3 0:nvidiactl")):
            with self.subTest(dst=dst):
                node, path, new = self.node_lines(lines, root, dst)
                self.assertEqual(node, [f"mknod -m 0 {new} c 195 {minor}",
                                        f"mv -fT {new} {path}", f"record {path} {records}",
                                        f"chown 0:26 {path}", f"chmod 660 {path}"])
                self.assertEqual(self.after[f"run/nvdriver/major/0:{dst}"][1], "")
        self.assertEqual(sorted(where for where in self.after if where.startswith("run/nvdriver/major/")),
                         ["run/nvdriver/major/0:nvidia3", "run/nvdriver/major/0:nvidiactl"])

    def test_a_replaced_node_loses_its_record(self):
        # The node a new one replaces is gone once the rename is done, and so is its record; a record
        # of another node stays.
        proc, lines, root = self.bind_with_major_nodes(existing=True, renumbered=True, earlier_record="7:7")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        replaced = self.identities["nvidiactl"]
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        self.assertIn(f"mv -fT {new} {path}", node)
        at_rename = node[node.index(f"mv -fT {new} {path}") + 1].split()
        self.assertIn(replaced, at_rename)
        self.assertIn("0:nvidiactl", at_rename)
        self.assertIn(f"rm -f {root}/run/nvdriver/major/{replaced}", lines)
        self.assertNotIn(f"run/nvdriver/major/{replaced}", self.after)
        self.assertIn("run/nvdriver/major/0:nvidiactl", self.after)
        self.assertIn("run/nvdriver/major/7:7", self.after)

    def test_nodes_are_made_in_a_directory_of_the_run(self):
        # The new node is made where only root may reach it: mktemp makes the directory 0700 once, for the run's first node; it is recorded
        # before a node is made in it, and goes with its record as the run exits. A /dev/.nvdriver*
        # that is not in the record is not the script's, whatever is in it.
        proc, lines, root = self.bind_with_major_nodes(foreign=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        _, _, ctl = self.node_lines(lines, root, "nvidiactl")
        _, _, gpu = self.node_lines(lines, root, "nvidia3")
        staged = ctl.rsplit("/", 1)[0]
        self.assertRegex(staged, rf"^{re.escape(str(root))}/dev/\.nvdriver\.[A-Za-z0-9]{{6}}$")
        self.assertEqual(gpu, f"{staged}/nvidia3")
        self.assertEqual(self.removed, {str(Path(staged).relative_to(root)): 0o700})
        self.assertNotIn(str(Path(staged).relative_to(root)), self.after)
        made = lines.index(f"mknod -m 0 {ctl} c 195 255")
        self.assertEqual(lines[made + 1], f"staging {staged}")
        self.assertEqual(lines[-2:], [f"rmdir {staged}", f"rm -f {root}/run/nvdriver/staging"])
        self.assertNotIn("run/nvdriver/staging", self.after)
        self.assertEqual(self.after["dev/.nvdriver/nvidiactl"][1], "node")
        self.assertEqual(self.after["dev/.nvdriver.Other1/nvidia3"][1], "node")
        self.assertFalse(any("/.nvdriver/" in line or "/.nvdriver.Other1" in line for line in lines), lines)
        # a run that makes no node makes no directory
        proc, lines, root = self.bind_with_major_nodes(existing=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertFalse(any(where.startswith("dev/.nvdriver") for where in self.after), self.after)

    def test_a_node_that_cannot_be_set_up_leaves_the_path_as_it_was(self):
        # The binds of the source come off the path only once the node that replaces them is ready: a
        # node that cannot be made or have its record written goes, with its record, and leaves the
        # bind on the path and the earlier records as they were.
        for options in ({"failing": ("mknod",)}, {"record_blocked": True}):
            with self.subTest(**options):
                proc, lines, root = self.bind_with_major_nodes(bound=("nvidiactl",), earlier_record="7:7",
                                                               **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertFalse(any(line.startswith(("umount ", "mv ")) and line.endswith("/dev/nvidiactl")
                                     for line in lines), lines)
                node, path, new = self.node_lines(lines, root, "nvidiactl")
                record = self.new_record(root, "nvidiactl")
                if options.get("failing") == ("mknod",):
                    self.assertEqual(node[-1], f"mknod -m 0 {new} c 195 255")
                else:
                    self.assertEqual(node, [f"mknod -m 0 {new} c 195 255", f"rm -f {new} {record}"])
                self.assertIn("run/nvdriver/major/7:7", self.after)
        # a bind that cannot come off fails the node, which goes with its record, and leaves the
        # earlier records as they were
        proc, lines, root = self.bind_with_major_nodes(failing=("umount",), bound=("nvidiactl",),
                                                       earlier_record="7:7")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        record = self.new_record(root, "nvidiactl")
        self.assertEqual(node, [f"mknod -m 0 {new} c 195 255", f"umount {path}", f"rm -f {new} {record}"])
        self.assertIn("run/nvdriver/major/7:7", self.after)
        self.assertNotIn("run/nvdriver/major/0:nvidiactl", self.after)

    def test_existing_major_nodes_follow_their_source(self):
        # A node left from earlier (another GPU at that minor, an older policy) gets its source's mode
        # and owner: narrowed to what both allow (644 & 660 = 640), new owner, then the source's mode.
        proc, lines, root = self.bind_with_major_nodes(existing=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        dev = f"{root}/dev"
        aligned = [f"chmod 640 {dev}/nvidiactl",
                   f"chown 0:26 {dev}/nvidiactl",
                   f"chmod 660 {dev}/nvidiactl"]
        self.assertEqual([line for line in lines if line.endswith(f" {dev}/nvidiactl")], aligned)
        # one that already matches its source is left alone, and neither is created again
        self.assertFalse(any(line.endswith(f" {dev}/nvidia3") or " c 195 " in line for line in lines), lines)

    def test_major_nodes_the_script_did_not_make_keep_their_policy(self):
        # A matching node someone else made at the path, or one put there since the script made its
        # own, is not the script's to change: its mode and owner apply wherever its inode is reached.
        for records in ("none", "replaced"):
            with self.subTest(records=records):
                proc, lines, root = self.bind_with_major_nodes(existing=True, records=records)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                dev = f"{root}/dev"
                self.assertFalse(any(line.endswith((f" {dev}/nvidiactl", f" {dev}/nvidia3")) or " c 195 " in line
                                     for line in lines), lines)

    def test_a_staging_record_that_cannot_be_rewritten_stays(self):
        # A directory a later run is to try again stays in the record, which cannot be rewritten: the
        # record stays as it was, no node is made, and aligning the nodes already there goes on.
        if os.geteuid() == 0:
            self.skipTest("root writes to a read-only directory")
        proc, lines, root = self.bind_with_major_nodes(existing=True, left=("nvidiactl",), covered=(self.LEFT[4:],),
                                                       record_readonly=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn(f"keeping {root}/run/nvdriver/staging as it is: it cannot be rewritten", proc.stderr)
        self.assertTrue(any(line.endswith(f" {root}/dev/nvidiactl") for line in lines), lines)
        self.assertEqual(self.after["run/nvdriver/staging"][1],
                         f"{root}/{self.LEFT} {self.left_identity} {self.left_parent}\n")

    def test_a_symlinked_source_makes_no_major_node(self):
        # the node would take the mode and owner of whatever the link leads to
        proc, lines, root = self.bind_with_major_nodes(symlinked_source=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn(f"cannot use {root}/dev/nvidia-rs-rmapi-ctl: it is a symlink", proc.stderr)
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        self.assertEqual(node, [], lines)

    def test_a_mount_that_shows_a_major_node_keeps_its_policy(self):
        # Someone else's mount on the stock path that shows a node with the stock numbers is theirs:
        # it keeps its mode and owner, whatever the record of the node it shows says.
        proc, lines, root = self.bind_with_major_nodes(existing=True, covered=("nvidiactl",))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        dev = f"{root}/dev"
        self.assertIn(f"leaving the mount at {dev}/nvidiactl (0:5 /null) as it is", proc.stderr)
        self.assertFalse(any(line.endswith(f" {dev}/nvidiactl") for line in lines), lines)

    def test_a_staging_record_that_cannot_be_read_stays(self):
        # The directories it names cannot be told: it stays, and no node is made, which fails the
        # aliases that need one. Aligning the nodes already there goes on.
        for existing in (False, True):
            with self.subTest(existing=existing):
                proc, lines, root = self.bind_with_major_nodes(record_unreadable=True, existing=existing)
                self.assertEqual(proc.returncode, 0 if existing else 1, proc.stderr)
                self.assertIn(f"keeping {root}/run/nvdriver/staging: it cannot be read", proc.stderr)
                self.assertFalse(any(" c 195 " in line or line.startswith(("mv ", "rm ", "umount ")) for line in lines),
                                 lines)
                self.assertEqual(any(line.endswith(f" {root}/dev/nvidiactl") for line in lines), existing, lines)
                self.assertIn("run/nvdriver/staging", self.after)

    def test_kernel_registered_major_nodes_keep_their_udev_policy(self):
        # With compat_chardev_major=1 the kernel made the nodes, and udev sets their mode and owner
        # from the rules for their own names: a rule of the host's for /dev/nvidiactl stays in force.
        proc, lines, root = self.bind_with_major_nodes(existing=True, kernel_devices=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        dev = f"{root}/dev"
        self.assertFalse(any(line.endswith((f" {dev}/nvidiactl", f" {dev}/nvidia3")) for line in lines),
                         lines)

    def test_a_closed_major_node_the_script_made_has_udev_set_it_again_where_the_kernel_has_its_number(self):
        # udev set the mode and owner from the rules for the stock name as the device appeared; an
        # --unbind that closed the node since leaves it with no access until udev applies them again,
        # and its record then says it is open, whatever mode the rules give (0 included). The
        # nvidia_rs node's mode and owner do not count, and a node the script did not make stays as
        # it is.
        for records, closed in (("made", True), ("none", True), ("made", "stays"), ("made", "pending")):
            with self.subTest(records=records, closed=closed):
                proc, lines, root = self.bind_with_major_nodes(existing=True, kernel_devices=True,
                                                               closed=closed, records=records)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                dev = f"{root}/dev"
                self.assertEqual([line for line in lines if line.startswith("udevadm ")],
                                 [f"udevadm trigger --action=add --settle {root}/sys/dev/char/195:255"]
                                 if records == "made" else [])
                self.assertFalse(any(line.endswith((f" {dev}/nvidiactl", f" {dev}/nvidia3")) for line in lines),
                                 lines)
                if records == "made":
                    self.assertEqual(self.after[f"run/nvdriver/major/{self.identities['nvidiactl']}"][1], "")
        # a failed udevadm fails the bind, and a run cut short once udev has applied the rules leaves the
        # record pending: the node counts as open, and the next bind tries again
        for kind in ("failing", "interrupting"):
            with self.subTest(kind=kind):
                proc, lines, root = self.bind_with_major_nodes(existing=True, kernel_devices=True, closed=True,
                                                               **{kind: ("udevadm",)})
                self.assertEqual(proc.returncode, 1 if kind == "failing" else -signal.SIGKILL, proc.stderr)
                if kind == "failing":
                    self.assertIn("udev did not give", proc.stderr)
                self.assertEqual(self.after[f"run/nvdriver/major/{self.identities['nvidiactl']}"][1], "pending\n")

    def test_major_node_that_cannot_be_completed_stays_closed_or_goes(self):
        # A node that cannot be renamed onto its path goes, with its record. One on its path that
        # cannot take its source's owner keeps no access and a pending record, so the next bind sets
        # it. The earlier records stay.
        proc, lines, root = self.bind_with_major_nodes(failing=("mv",), earlier_record="7:7")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        record = self.new_record(root, "nvidiactl")
        self.assertEqual(node, [f"mknod -m 0 {new} c 195 255", f"mv -fT {new} {path}",
                                f"record {path} 0:nvidiactl 7:7", f"rm -f {new} {record}"])
        self.assertIn("run/nvdriver/major/7:7", self.after)
        self.assertNotIn("run/nvdriver/major/0:nvidiactl", self.after)
        proc, lines, root = self.bind_with_major_nodes(failing=("chown",), earlier_record="7:7")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        self.assertEqual(node[-1], f"chown 0:26 {path}")
        self.assertFalse(any(line.startswith(("rm ", "chmod ")) for line in node), node)
        self.assertIn("run/nvdriver/major/7:7", self.after)
        self.assertEqual(self.after["run/nvdriver/major/0:nvidiactl"][1], "pending\n")

    def test_major_node_follows_a_source_that_changes_meanwhile(self):
        # The mode and owner come from one stat of the source. When the source has others by the time
        # they are set, the node takes those; when they keep changing, its record stays pending.
        proc, lines, root = self.bind_with_major_nodes(source_changes="once")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        # a new node has mode 0, so it needs no narrowing first; on the second pass it has 666
        self.assertEqual(node[3:], [f"chown 0:0 {path}", f"chmod 666 {path}",
                                    f"chmod 660 {path}", f"chown 0:26 {path}", f"chmod 660 {path}"])
        self.assertEqual(self.after["run/nvdriver/major/0:nvidiactl"][1], "")
        proc, lines, root = self.bind_with_major_nodes(source_changes="always")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("they keep changing", proc.stderr)
        node, path, new = self.node_lines(lines, root, "nvidiactl")
        self.assertEqual([line for line in node if line.startswith("chown ")],
                         [f"chown 0:0 {path}", f"chown 0:26 {path}", f"chown 0:0 {path}"])
        self.assertFalse(any(line.startswith("rm ") for line in node), node)
        self.assertEqual(self.after["run/nvdriver/major/0:nvidiactl"][1], "pending\n")

    def test_an_aligned_major_node_checks_the_source_again_when_it_matches(self):
        # A node that has the mode and owner of the source's first stat is not left so once the
        # source has others: it takes those.
        proc, lines, root = self.bind_with_major_nodes(existing=True, source_changes="matching")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        dev = f"{root}/dev"
        self.assertEqual([line for line in lines if line.endswith(f" {dev}/nvidiactl")],
                         [f"chmod 640 {dev}/nvidiactl", f"chown 0:26 {dev}/nvidiactl", f"chmod 660 {dev}/nvidiactl"])

    def test_a_new_major_node_takes_udevs_policy_where_the_kernel_has_its_number(self):
        # With compat_chardev_major=1, a node the script makes in place of a missing one goes in with
        # no access and a pending record, and udev gives it the mode and owner of the stock name; the
        # nvidia_rs node's do not count. If udev does not, the node keeps no access and its record.
        for failing in ((), ("udevadm",)):
            with self.subTest(failing=failing):
                proc, lines, root = self.bind_with_major_nodes(kernel_devices=True, failing=failing)
                self.assertEqual(proc.returncode, 1 if failing else 0, proc.stderr)
                node, path, new = self.node_lines(lines, root, "nvidiactl")
                self.assertEqual(node[0], f"mknod -m 0 {new} c 195 255")
                self.assertFalse(any(line.startswith(("chmod ", "chown ")) for line in node), node)
                self.assertIn(f"mv -fT {new} {path}", node)
                self.assertIn(f"udevadm trigger --action=add --settle {root}/sys/dev/char/195:255", lines)
                self.assertEqual(self.after["run/nvdriver/major/0:nvidiactl"][1], "pending\n" if failing else "")
        # udev has a deadline: the run holds its lock while it waits
        proc, lines, root = self.bind_with_major_nodes(kernel_devices=True, udev_deadline=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn(f"timeout 30 udevadm trigger --action=add --settle {root}/sys/dev/char/195:255", lines)
        self.assertIn("udev did not give", proc.stderr)
        self.assertEqual(self.after["run/nvdriver/major/0:nvidiactl"][1], "pending\n")

    def test_a_new_major_node_claims_the_path_only_as_it_changes_it(self):
        # Making and recording the new node leaves the stock path as it is: a failure there claims
        # nothing. Taking the binds off and the rename change it, and a failure after that (setting
        # the node up included) keeps the claim, so the unit's unbind cleans up.
        for failing, claimed in ((("mknod",), False), (("mv",), True), (("chown",), True), ((), True)):
            with self.subTest(failing=failing):
                proc, lines, root = self.bind_with_major_nodes(failing=failing, claim=True)
                self.assertEqual(proc.returncode, 1 if failing else 0, proc.stderr)
                self.assertEqual(self.claimed, claimed)
        # a claim that cannot be created fails the bind there: the new node and its record go
        proc, lines, root = self.bind_with_major_nodes(claim="missing")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("cannot create NV_RS_BIND_CLAIM", proc.stderr)
        self.assertFalse(any(where.startswith("run/nvdriver/major/") for where in self.after), self.after)
        self.assertFalse(any(line.startswith(("umount ", "mv ")) for line in lines), lines)

    def test_major_node_does_not_follow_a_covered_source(self):
        # A mount on the source makes its path show another file, whose mode and owner are not the
        # node's: no node is made for it, and one made earlier keeps what it has.
        for existing in (False, True):
            with self.subTest(existing=existing):
                proc, lines, root = self.bind_with_major_nodes(existing=existing, covered=("nvidia-rs-rmapi-ctl",))
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("nvidia-rs-rmapi-ctl: the mount 0:5 /null covers it", proc.stderr)
                node, path, new = self.node_lines(lines, root, "nvidiactl")
                self.assertEqual(node, [], lines)

    def test_a_staging_directory_a_run_left_goes_at_the_next_run(self):
        # A run cut short after the node took its source's mode leaves the node and its directory; the
        # next run removes them and the record first, also one that only aligns the nodes already on
        # their paths.
        for existing in (False, True):
            with self.subTest(existing=existing):
                proc, lines, root = self.bind_with_major_nodes(existing=existing, left=("nvidiactl",))
                self.assertEqual(proc.returncode, 0, proc.stderr)
                left = f"{root}/{self.LEFT}"
                self.assertEqual(lines[:3], [f"rm -f {left}/nvidiactl", f"rmdir {left}",
                                             f"rm -f {root}/run/nvdriver/staging"])
                self.assertIn(self.LEFT, self.removed)
                self.assertFalse(any(where.startswith(self.LEFT) for where in self.after), self.after)
        # the pending record of a node left there goes with the node, and other records stay
        proc, lines, root = self.bind_with_major_nodes(existing=True, left=("nvidiactl",), left_record=True,
                                                       earlier_record="7:7")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn(f"rm -f {root}/run/nvdriver/major/{self.left_record}", lines)
        self.assertNotIn(f"run/nvdriver/major/{self.left_record}", self.after)
        self.assertIn("run/nvdriver/major/7:7", self.after)
        # A directory in it, which only root can have put there, stays and so does the directory; so
        # does a staging directory that is now a symlink. Neither fails the run, and the record goes.
        for options, message in (({"left": ("nvidiactl", "keep/")}, "it holds the directory {left}/keep"),
                                 ({"left": ("nvidiactl",), "left_link": True}, "it is not a directory")):
            with self.subTest(**options):
                proc, lines, root = self.bind_with_major_nodes(**options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                left = f"{root}/{self.LEFT}"
                self.assertIn(f"leaving {left}: {message.format(left=left)}", proc.stderr)
                self.assertFalse(any(line.startswith(f"rmdir {left}") for line in lines), lines)
                self.assertIn(f"rm -f {root}/run/nvdriver/staging", lines)
                self.assertNotIn("run/nvdriver/staging", self.after)
                if "keep/" in options["left"]:
                    self.assertEqual(lines[0], f"rm -f {left}/nvidiactl")
                else:
                    self.assertFalse(any(line.startswith(f"rm -f {left}/") for line in lines), lines)
                    self.assertEqual(self.after["elsewhere/nvidiactl"][1], "node")
        # While a node in it or its record cannot be removed, both stay, and so does the line for a
        # later run, a directory in it or not; the record goes first. Without the failure, the run
        # before removes them (above).
        proc, lines, root = self.bind_with_major_nodes(existing=True, left=("nvidiactl", "keep/"), left_record=True,
                                                       failing=("rm",))
        self.assertIn(f"rm -f {root}/run/nvdriver/major/{self.left_record}", lines)
        self.assertNotIn(f"rm -f {root}/{self.LEFT}/nvidiactl", lines)
        self.assertEqual(self.after[f"{self.LEFT}/nvidiactl"][1], "node")
        self.assertIn(f"run/nvdriver/major/{self.left_record}", self.after)
        self.assertEqual(self.after["run/nvdriver/staging"][1],
                         f"{root}/{self.LEFT} {self.left_identity} {self.left_parent}\n")
        # A mount on a node in it shows the mounted file's identity, which can be another node's
        # record: while a node has a mount on it, or its mounts cannot be told, the node, its record
        # and the line all stay.
        for covered, message in (((f"{self.LEFT[4:]}/nvidiactl",), "leaving {left}/nvidiactl for now: something is mounted on it"),
                                 ((f"{self.LEFT[4:]}/nvidiactl",) * 2, "cannot tell which mount at {left}/nvidiactl is visible")):
            with self.subTest(covered=len(covered)):
                proc, lines, root = self.bind_with_major_nodes(existing=True, left=("nvidiactl",), left_record=True,
                                                               covered=covered)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                left = f"{root}/{self.LEFT}"
                self.assertIn(message.format(left=left), proc.stderr)
                self.assertFalse(any(line.startswith((f"rmdir {left}", f"rm -f {left}/",
                                                      f"rm -f {root}/run/nvdriver/major/{self.left_record}"))
                                     for line in lines), lines)
                self.assertEqual(self.after[f"{self.LEFT}/nvidiactl"][1], "node")
                self.assertIn(f"run/nvdriver/major/{self.left_record}", self.after)
                self.assertEqual(self.after["run/nvdriver/staging"][1],
                                 f"{left} {self.left_identity} {self.left_parent}\n")
        # One with something mounted on it, or whose mounts cannot be told, stays with its node, and
        # stays in the record for a later run to try again, whether or not the run makes a node.
        # A mount shows another directory's identity, so the mounts count first.
        for options, message in (({"covered": (self.LEFT[4:],)}, "leaving {left} for now: something is mounted on it"),
                                 ({"covered": (self.LEFT[4:],), "left_identity": "1:1"},
                                  "leaving {left} for now: something is mounted on it"),
                                 ({"covered": (self.LEFT[4:], self.LEFT[4:])},
                                  "cannot tell which mount at {left} is visible")):
            for existing in (False, True):
                with self.subTest(existing=existing, **{name: str(value) for name, value in options.items()}):
                    proc, lines, root = self.bind_with_major_nodes(left=("nvidiactl",), existing=existing, **options)
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    left = f"{root}/{self.LEFT}"
                    self.assertIn(message.format(left=left), proc.stderr)
                    self.assertFalse(any(line.startswith((f"rmdir {left}", f"rm -f {left}/")) for line in lines), lines)
                    self.assertEqual(self.after[f"{self.LEFT}/nvidiactl"][1], "node")
                    self.assertEqual(self.after["run/nvdriver/staging"][1],
                                     f"{left} {self.left_identity} {self.left_parent}\n")
        # a directory put at a recorded path since is not the one a run made there: it stays, and the
        # record goes
        proc, lines, root = self.bind_with_major_nodes(left=("nvidiactl",), left_identity="1:1")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        left = f"{root}/{self.LEFT}"
        self.assertIn(f"leaving {left}: it is not the directory a run made there", proc.stderr)
        self.assertFalse(any(line.startswith((f"rmdir {left}", f"rm -f {left}/")) for line in lines), lines)
        self.assertEqual(self.after[f"{self.LEFT}/nvidiactl"][1], "node")
        self.assertNotIn("run/nvdriver/staging", self.after)
        # A mount over /dev would hide the directory: while /dev is not the directory it was made in,
        # it stays in the record.
        proc, lines, root = self.bind_with_major_nodes(left=("nvidiactl",), left_parent="1:1")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        left = f"{root}/{self.LEFT}"
        self.assertIn(f"leaving {left} for now: {root}/dev is not the directory it was made in", proc.stderr)
        self.assertFalse(any(line.startswith((f"rmdir {left}", f"rm -f {left}/")) for line in lines), lines)
        self.assertIn(f"{left} {self.left_identity} 1:1\n", self.after["run/nvdriver/staging"][1])
        # a line in the record that is not a staging directory's name is not followed
        proc, lines, root = self.bind_with_major_nodes(record_extra=("/etc", "{root}/dev/.nvdriver./../.."))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for line in ("/etc", f"{root}/dev/.nvdriver./../.."):
            self.assertIn(f'ignoring "{line}"', proc.stderr)
        self.assertFalse(any(line.startswith(("rm -f /etc", "rmdir /etc", f"rm -f {root}/dev/.nvdriver./",
                                              f"rmdir {root}/dev/.nvdriver./")) for line in lines), lines)


class TestSelectedDeviceAliases(unittest.TestCase):
    def exercise(self, args, mounted=(), missing=(), mounts=None, unsettled=(), top_first=False,
                 dev_overmounted=False, caps=False, caps_nodes=False, symlink_sources=(),
                 unreadable_after=None, unmount_error=False, vanish_after_ctl=False, modeset_entry=None,
                 extra_env=(), dev_on_root=False, rdev=None, mount_on_error="", lock_held_for=0,
                 lock_busy=False, lock_error=False, staged=False, modes=None, absent=(), stock_nvidia=False,
                 made=(), closed=(), pending=(), major=False, failing=(), interrupting=(),
                 stock_while_waiting=False, records_readonly=False, registered=(), symlink_aliases=()):
        """Runs the script on a temporary /dev, /sys and /proc: (process, logged commands).

        Each alias has a file at its stock path (one standing in for a device), except those in absent.
        With stock_nvidia, stock nvidia.ko is loaded (a /sys/module/nvidia directory).
        /proc/self/mountinfo is the one record of what is mounted. It has the root filesystem (0:30) at
        "/" and the filesystem /dev is on (0:5) at root/dev, or with dev_on_root at root, where /dev is
        one of its directories. Each name in mounted has a bind of its node on it, as the kernel shows
        it (the file a symlinked source resolves to; //deleted when the source is missing), and the path
        opens the node. mounts gives the mounts on any name in /dev (a source's included), bottom first,
        each record "ROOT" on 0:5 or "MAJ:MIN ROOT"; such a path opens another file, as with someone
        else's mount or a deleted node. Each mount is on the one before it (its parent ID), the bottom
        one on /dev's mount, except that the names in unsettled have theirs side by side on /dev's
        mount, in no stack. mountinfo lists each stack bottom first, or with top_first top first, as it
        does a mount propagated under one already there. dev_overmounted puts another mount of 0:6 on
        /dev, over the one the stacks sit on. umount takes the visible mount (the one no other at the
        path is on) off, and after unreadable_after of them (0: from the start) mountinfo cannot be
        read. With unmount_error a plain umount fails, and with mount_on_error it first puts a mount of
        that root on 0:5 over the visible one, as another program could in between. mount only logs.
        The run's lock is held elsewhere for lock_held_for seconds (with stock_while_waiting, stock
        nvidia.ko is loaded just before it is let go), or with lock_busy flock gives up
        at once, or with lock_error it fails otherwise. With staged, a staging directory a run cut
        short left, named in the staging record, holds a node. modes gives the files of names in /dev
        their modes; chmod and chown only log. The names in made are recorded as nodes the script
        made, those in closed as ones an --unbind closed, and those in pending as ones a run cut short
        was changing the mode of, and self.records gives the records' text after the run (and
        self.dev_after the names in /dev); with records_readonly no record can be written. nvidia_rs
        has registered a device for each major-195 minor in registered. Each stock path in
        symlink_aliases is a symlink to its source. With major, nvidia_rs has the control
        and GPU nodes' major-195 numbers. The commands named in failing log and then fail, and those in
        interrupting log and then kill the run."""
        real_stat = tool("stat")
        mounts = {name: (records,) if isinstance(records, str) else records
                  for name, records in (mounts or {}).items()}
        with mount_fixture_dir() as td:
            root = Path(td)
            for name in ("dev", "sys", "proc/self", "bin"):
                (root / name).mkdir(parents=True)
            if caps_nodes:
                (root / "dev/nvidia-caps").mkdir()
                for minor in (1, 2, 4323):
                    (root / f"dev/nvidia-caps/nvidia-cap{minor}").write_text("cap")
            if stock_nvidia:
                (root / "sys/module/nvidia").mkdir(parents=True)
            if modeset_entry is not None:
                modules = root / "sys/module"
                (modules / "nvidia_rs_modeset").mkdir(parents=True)
                if modeset_entry == "stock":
                    (modules / "nvidia_modeset").mkdir()
                else:
                    (modules / modeset_entry).mkdir(exist_ok=True)
                    (modules / "nvidia_modeset").symlink_to(modeset_entry)
            devices = ("195 nvidia-ctl\n195 nvidia-gpu\n" if major else "") + ("246 nvidia-caps\n" if caps else "")
            (root / "proc/devices").write_text(f"Character devices:\n{devices}" if devices else "")
            sources = {"nvidiactl": "nvidia-rs-rmapi-ctl", "nvidia12": "nvidia-rs-rmapi-gpu12",
                       "nvidia-uvm": "nvidia-rs-uvm", "nvidia-modeset": "nvidia-rs-modeset"}
            for alias, src in sources.items():
                if alias not in missing:
                    (root / "dev" / src).write_text("source")
                dest = root / "dev" / alias
                if alias in symlink_aliases:
                    dest.symlink_to(src)
                elif alias in mounted and alias not in missing and alias not in mounts:
                    dest.hardlink_to(root / "dev" / src)
                elif alias not in absent:
                    dest.write_text("unrelated")
                if alias in symlink_sources:
                    source_path = root / "dev" / src
                    actual = source_path.with_name(src + ".real")
                    source_path.rename(actual)
                    source_path.symlink_to(actual.name)
            (root / "dev/nvidia0-backup").write_text("unrelated")
            for name, mode in (modes or {}).items():
                os.chmod(root / "dev" / name, mode)
            for minor in registered:
                (root / "sys/dev/char" / f"195:{minor}").mkdir(parents=True)
            for name in made:
                node = (root / "dev" / name).stat()
                (root / "run/nvdriver/major").mkdir(parents=True, exist_ok=True)
                (root / "run/nvdriver/major" / f"{node.st_dev}:{node.st_ino}").write_text(
                    "closed\n" if name in closed else "pending\n" if name in pending else "")
            stacks = {name: (f"/{sources.get(name, 'bound')}{'.real' if name in symlink_sources else ''}"
                             f"{'//deleted' if name in missing else ''}",) for name in mounted}
            stacks.update(mounts)
            devfs = root if dev_on_root else root / "dev"
            lines = ["20 1 0:30 / / rw,relatime shared:1 - ext4 /dev/vda rw",
                     f"22 20 0:5 / {devfs} rw,nosuid shared:2 - devtmpfs udev rw"]
            if dev_overmounted:
                lines.append(f"23 22 0:6 / {devfs} rw,nosuid shared:3 - devtmpfs udev rw")
            mount_id = 30
            for name, records in stacks.items():
                ids = list(range(mount_id, mount_id + len(records)))
                mount_id += len(records)
                if top_first:
                    ids.reverse()
                entries = []
                for k, record in enumerate(records):
                    fs, mount_root = record.split(" ", 1) if " " in record else ("0:5", record)
                    parent = 22 if k == 0 or name in unsettled else ids[k - 1]
                    entries.append(f"{ids[k]} {parent} {fs} {mount_root} {root}/dev/{name} "
                                   "rw,nosuid shared:2 - devtmpfs udev rw")
                lines += reversed(entries) if top_first else entries
            if unreadable_after != 0:
                (root / "proc/self/mountinfo").write_text("\n".join(lines) + "\n")
            if staged:
                (root / "dev/.nvdriver.Left01").mkdir()
                (root / "dev/.nvdriver.Left01/nvidiactl").write_text("node")
                (root / "run/nvdriver").mkdir(parents=True, exist_ok=True)
                left, dev = (root / "dev/.nvdriver.Left01").stat(), (root / "dev").stat()
                (root / "run/nvdriver/staging").write_text(
                    f"{root}/dev/.nvdriver.Left01 {left.st_dev}:{left.st_ino} {dev.st_dev}:{dev.st_ino}\n")
            source = sandboxed_bind_script(root)
            # Regular files stand in for devices; actual inode comparisons remain unchanged.
            source = source.replace(" -c ", " -f ")
            script = root / "bind.sh"
            script.write_text(source)
            # With caps_nodes, rm is logged rather than run, so removing the capability nodes shows in the
            # calls; only a node in a staging directory is removed.
            for name in ("mount", "umount", "mknod", "chmod", "chown", *(("rm",) if caps_nodes else ())):
                command = root / "bin" / name
                command.write_text(
                    "#!/bin/sh\n"
                    'printf "%s\\n" "${0##*/} $*" >> "$TEST_ROOT/calls"\n'
                    + ("exit 1\n" if name in failing else "")
                    + ("kill -KILL $PPID; exit 1\n" if name in interrupting else "")
                    + 'for path do :; done\n'
                    'info="$TEST_ROOT/proc/self/mountinfo"\n'
                    'if [ "${0##*/}" = umount ]; then\n'
                    '  add=\n'
                    '  if [ "$TEST_UNMOUNT_ERROR" = 1 ] && [ "$1" != -l ]; then\n'
                    '    [ -n "$TEST_MOUNT_ON_ERROR" ] || exit 1\n'
                    '    add=$TEST_MOUNT_ON_ERROR\n'
                    '  fi\n'
                    '  # takes the visible mount off, or with add puts a mount on it\n'
                    '  awk -v p="$path" -v add="$add" \'{ line[NR] = $0; id[NR] = $1; on[NR] = $2; at[NR] = $5 }\n'
                    '    END { for (i = 1; i <= NR; i++) if (at[i] == p) { top = i; for (j = 1; j <= NR; j++)\n'
                    '            if (at[j] == p && on[j] == id[i]) top = 0; if (top) visible = top }\n'
                    '          if (!visible) exit 1\n'
                    '          for (i = 1; i <= NR; i++) if (add != "" || i != visible) print line[i]\n'
                    '          if (add != "") print 99, id[visible], "0:5", add, p, "rw,nosuid shared:2 - devtmpfs udev rw" }\' \\\n'
                    '    "$info" > "$info.new" || exit 1\n'
                    '  mv "$info.new" "$info"\n'
                    '  [ -z "$add" ] || exit 1\n'
                    '  echo >> "$TEST_ROOT/unmounted"\n'
                    '  [ "$(wc -l < "$TEST_ROOT/unmounted")" -lt "$TEST_UNREADABLE_AFTER" ] || mv "$info" "$info.gone"\n'
                    'fi\n'
                    'if [ "$TEST_VANISH" = 1 ] && [ "$0" = "$TEST_ROOT/bin/mount" ]; then\n'
                    '  case "$*" in */dev/nvidiactl) rm -f "$TEST_ROOT/dev/nvidia-rs-rmapi-gpu12" "$TEST_ROOT/dev/nvidia-rs-modeset";; esac\n'
                    'fi\n'
                    # a node in a staging directory goes, so the directory can go too
                    + (f'[ "${{0##*/}}" != rm ] || for p do case "$p" in "{root}"/dev/.nvdriver.*/*) '
                       f'{tool("rm")} -f "$p" ;; esac; done\n')
                )
                command.chmod(0o755)
            if rdev:
                # Regular files all report device 0:0; rdev gives an alias another "%t:%T" for stat.
                cases = "".join(f'  {alias}) echo {value}; exit 0;;\n' for alias, value in rdev.items())
                (root / "bin/stat").write_text("#!/bin/sh\nfor path do :; done\n"
                                               "[ \"$2\" != %t:%T ] || case \"${path##*/}\" in\n"
                                               f"{cases}esac\nexec {real_stat} \"$@\"\n")
                (root / "bin/stat").chmod(0o755)
            if lock_busy or lock_error:
                # flock's status for a lock it could not have is the one -E gives it
                (root / "bin/flock").write_text(f'#!/bin/sh\necho "flock $*" >&2\nexit {1 if lock_error else 75}\n')
                (root / "bin/flock").chmod(0o755)
            if lock_held_for:
                (root / "run/nvdriver").mkdir(parents=True, exist_ok=True)
                holder = open(root / "run/nvdriver/bind_dev_nodes.lock", "w")
                fcntl.flock(holder, fcntl.LOCK_EX)
                def release():
                    if stock_while_waiting:
                        (root / "sys/module/nvidia").mkdir(parents=True, exist_ok=True)
                    holder.close()
                release = threading.Timer(lock_held_for, release)
                release.daemon = True
                release.start()
            env = bind_dev_nodes_env(PATH=f"{root}/bin:{os.environ.get('PATH') or os.defpath}", TEST_ROOT=td,
                                     TEST_UNREADABLE_AFTER=str(1000 if unreadable_after is None else unreadable_after),
                                     TEST_UNMOUNT_ERROR=str(int(unmount_error)), TEST_MOUNT_ON_ERROR=mount_on_error,
                                     TEST_VANISH=str(int(vanish_after_ctl)), **dict(extra_env))
            records = root / "run/nvdriver/major"
            if records_readonly:
                records.chmod(0o555)
            try:
                proc = subprocess.run(["bash", str(script), *args], env=env,
                                      capture_output=True, text=True, timeout=5)
            finally:
                if records.is_dir():
                    records.chmod(0o755)
            self.records = {r.name: r.read_text() for r in records.iterdir()} if records.is_dir() else {}
            self.dev_after = {path.name for path in (root / "dev").iterdir()}
            log = root / "calls"
            return proc, log.read_text().splitlines() if log.exists() else []

    def test_snapshot_ignores_unmounted_and_noncanonical_names(self):
        proc, calls = self.exercise(["--list-bound"], mounted=("nvidia12", "nvidia-modeset", "nvidia0-backup"))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(set(proc.stdout.split()), {"nvidia12", "nvidia-modeset"})
        self.assertEqual(calls, [])

    def test_live_says_whether_each_stock_path_opens_its_node(self):
        # --live changes nothing: 0 when every alias given is live, 1 otherwise, 2 without one
        for options, status in (({}, 0), ({"rdev": {"nvidia-uvm": "1:3"}}, 1), ({"missing": ("nvidia-uvm",)}, 1),
                                ({"absent": ("nvidia-uvm",)}, 1),
                                ({"mounts": {"nvidia-uvm": "/null", "nvidia-rs-uvm": "/null"}}, 1)):
            with self.subTest(**{name: str(value) for name, value in options.items()}):
                proc, calls = self.exercise(["--live", "--only", "nvidiactl", "nvidia-uvm"], **options)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertEqual(calls, [])
        proc, calls = self.exercise(["--live", "--only"])
        self.assertEqual(proc.returncode, 2, proc.stderr)
        # a major-195 node is stock nvidia.ko's while that is loaded, under the same names
        proc, calls = self.exercise(["--live", "--only", "nvidia12"], rdev={"nvidia12": "c3:c"}, major=True,
                                    stock_nvidia=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        # a source that is a symlink is not live: no bind is of it
        proc, calls = self.exercise(["--live", "--only", "nvidia-uvm"], mounted=("nvidia-uvm",),
                                    symlink_sources=("nvidia-uvm",))
        self.assertEqual(proc.returncode, 1, proc.stderr)
        # a GPU's major-195 node is live while nvidia_rs has that number
        for major, status in ((True, 0), (False, 1)):
            with self.subTest(major=major):
                proc, calls = self.exercise(["--live", "--only", "nvidia12"], rdev={"nvidia12": "c3:c"},
                                            major=major)
                self.assertEqual(proc.returncode, status, proc.stderr)

    def test_bind_refuses_a_symlinked_source(self):
        # the bind would follow the link, and --unbind could not tell that mount from someone else's
        proc, calls = self.exercise(["--bind", "--only", "nvidia12"], symlink_sources=("nvidia12",))
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("nvidia-rs-rmapi-gpu12: it is a symlink", proc.stderr)
        self.assertFalse(any(call.startswith("mount ") for call in calls), calls)

    def test_a_bind_is_refused_when_stock_nvidia_loads_while_it_waits_for_the_lock(self):
        # the lock keeps out other runs, not a module load: the refusal comes again under it, before
        # the staging cleanup and any alias
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], lock_held_for=1, stock_while_waiting=True,
                                    staged=True, caps_nodes=True, absent=("nvidia-uvm",))
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("ABORT: stock NVIDIA kernel module", proc.stderr)
        self.assertEqual(calls, [])

    def test_snapshot_refuses_foreign_mount_before_mutation(self):
        proc, calls = self.exercise(["--list-bound"], mounts={"nvidia12": "/null"})
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("refusing unrelated mount", proc.stderr)
        self.assertEqual(calls, [])

    def test_snapshot_refuses_symlinked_source_even_with_matching_inode(self):
        proc, calls = self.exercise(["--list-bound"], mounted=("nvidia12",), symlink_sources=("nvidia12",))
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("refusing unrelated mount", proc.stderr)
        self.assertEqual(calls, [])

    def test_snapshot_lists_alias_whose_own_source_was_deleted(self):
        # A raw rmmod deletes /dev/nvidia-rs-uvm but leaves the bind mount; after a reload udev makes a new node.
        for missing in (("nvidia-uvm",), ()):
            with self.subTest(source_missing=bool(missing)):
                proc, calls = self.exercise(["--list-bound"], missing=missing,
                                            mounts={"nvidia-uvm": "/nvidia-rs-uvm//deleted"})
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.split(), ["nvidia-uvm"])
                self.assertEqual(calls, [])

    def test_snapshot_still_refuses_other_deleted_or_live_sources(self):
        # The live one: mountinfo shows a bind of the node, but the path opens another file.
        for record in ("/nvidia-rs-rmapi-gpu12//deleted", "/nvidia-uvm//deleted", "/nvidia-rs-uvm",
                       "0:99 /nvidia-rs-uvm//deleted"):
            with self.subTest(record=record):
                proc, calls = self.exercise(["--list-bound"], mounts={"nvidia-uvm": record})
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("refusing unrelated mount", proc.stderr)
                self.assertEqual(calls, [])

    def test_snapshot_refuses_stale_record_hidden_by_another_mount(self):
        # Two records at the alias: an unrelated mount over or under our deleted node's bind is refused
        # in either listing order, and so are records side by side, whose order mountinfo does not settle.
        stacks = (("/nvidia-rs-uvm//deleted", "/nvidia-uvm"), ("/nvidia-uvm", "/nvidia-rs-uvm//deleted"))
        for roots, unsettled, top_first in (*((r, (), False) for r in stacks), *((r, (), True) for r in stacks),
                                            *((r, ("nvidia-uvm",), False) for r in stacks),
                                            (("/nvidia-rs-uvm//deleted", "/nvidia-rs-uvm//deleted"),
                                             ("nvidia-uvm",), False)):
            with self.subTest(roots=roots, unsettled=bool(unsettled), top_first=top_first):
                proc, calls = self.exercise(["--list-bound"], mounts={"nvidia-uvm": roots}, unsettled=unsettled,
                                            top_first=top_first)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("refusing unrelated mount", proc.stderr)
                self.assertEqual(proc.stdout, "")
                self.assertEqual(calls, [])

    def test_snapshot_lists_a_stack_of_its_own_binds(self):
        # The parent IDs settle the order, so a deleted node's bind over another is still only ours.
        for top_first in (False, True):
            with self.subTest(top_first=top_first):
                proc, calls = self.exercise(["--list-bound"], top_first=top_first,
                                            mounts={"nvidia-uvm": ("/nvidia-rs-uvm//deleted",) * 2})
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.split(), ["nvidia-uvm"])
                self.assertEqual(calls, [])

    def test_stale_alias_with_the_live_device_number_is_kept_on_bind(self):
        # The stale mount still opens the live device: --bind leaves it, so a failed rebind cannot drop the
        # alias. It shows the deleted node's inode, which nothing can be mounted over, so it takes the
        # live node's mode and owner, the mode narrowed first, when they differ; when they match nothing
        # runs.
        stale = {"nvidia-uvm": "/nvidia-rs-uvm//deleted"}
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounts=stale)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(calls, [])
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounts=stale,
                                    modes={"nvidia-rs-uvm": 0o660, "nvidia-uvm": 0o604})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(len(calls), 3, calls)
        root = calls[0].rsplit(" ", 1)[1][:-len("/dev/nvidia-uvm")]
        self.assertEqual([line.replace(root, "") for line in calls],
                         ["chmod 600 /dev/nvidia-uvm", f"chown {os.getuid()}:{os.getgid()} /dev/nvidia-uvm",
                          "chmod 660 /dev/nvidia-uvm"])
        # A visible bind of the live node has its settings already, and someone else's mount with the
        # live number stays as it is: nothing runs for either, though the file the harness stands in
        # for the path has other settings.
        for options in ({"mounted": ("nvidia-uvm",)},
                        {"mounts": {"nvidia-uvm": "/nvidia-rs-uvm"}, "modes": {"nvidia-rs-uvm": 0o660, "nvidia-uvm": 0o604}},
                        {"mounts": {"nvidia-uvm": "/null"}, "modes": {"nvidia-rs-uvm": 0o660, "nvidia-uvm": 0o604}}):
            with self.subTest(options=options):
                proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], **options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(calls, [])

    def test_stale_alias_is_replaced_on_bind_and_dropped_on_unbind(self):
        stale = {"nvidia-uvm": "/nvidia-rs-uvm//deleted"}
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounts=stale, rdev={"nvidia-uvm": "c3:1"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(len(calls), 2, calls)
        self.assertTrue(calls[0].startswith("umount ") and calls[0].endswith("/dev/nvidia-uvm"), calls)
        command, src, dst = calls[1].rsplit(" ", 2)
        self.assertEqual(command, "mount --bind", calls)
        self.assertTrue(src.endswith("/dev/nvidia-rs-uvm") and dst.endswith("/dev/nvidia-uvm"), calls)
        # A deleted node of the same name on another filesystem is not ours: --bind keeps today's handling.
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"],
                                    mounts={"nvidia-uvm": "0:99 /nvidia-rs-uvm//deleted"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(calls, [])
        proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], mounts=stale)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(any(line.startswith("umount ") and line.endswith("/dev/nvidia-uvm") for line in calls),
                        calls)

    def test_snapshot_reports_unreadable_mountinfo_without_mutation(self):
        # Without /proc/self/mountinfo nothing is known to be unmounted: the snapshot fails.
        for mounted in ((), ("nvidia12",)):
            with self.subTest(mounted=mounted):
                proc, calls = self.exercise(["--list-bound"], mounted=mounted, unreadable_after=0)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("cannot read", proc.stderr)
                self.assertEqual(proc.stdout, "")
                self.assertEqual(calls, [])

    def test_selection_limits_bind_and_unbind(self):
        for mode in ("--bind", "--unbind"):
            with self.subTest(mode=mode):
                mounted = ("nvidia12", "nvidia-uvm") if mode == "--unbind" else ()
                proc, calls = self.exercise([mode, "--only", "nvidia12"], mounted=mounted)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(len(calls), 1, calls)
                self.assertTrue(calls[0].endswith("/dev/nvidia12"), calls)
                self.assertNotIn("/dev/nvidia-uvm", "\n".join(calls))

    def test_selective_unbind_stops_at_first_failure(self):
        proc, calls = self.exercise(["--unbind", "--only", "nvidiactl", "nvidia-uvm"],
                                    mounted=("nvidiactl", "nvidia-uvm"), unmount_error=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertTrue(any(line.startswith("umount ") and line.endswith("/dev/nvidiactl") for line in calls))
        self.assertNotIn("/dev/nvidia-uvm", "\n".join(calls))

    def test_busy_bind_is_detached_only_once_its_node_is_gone(self):
        # A GPU's node can go while a program holds its stock path open. Its bind is detached lazily
        # then, also once a new node of that name has come; a busy bind of the node that is there still
        # fails the unbind.
        gone = {"nvidia12": "/nvidia-rs-rmapi-gpu12//deleted"}
        for missing, mounts, status, unmounts in (((), None, 1, [["umount"]]),
                                                  (("nvidia12",), None, 0, [["umount"], ["umount", "-l"]]),
                                                  ((), gone, 0, [["umount"], ["umount", "-l"]])):
            with self.subTest(missing=missing, mounts=mounts):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], mounted=("nvidia12",),
                                            missing=missing, mounts=mounts, unmount_error=True)
                self.assertEqual(proc.returncode, status, proc.stderr)
                umount_calls = [line.split() for line in calls if line.startswith("umount ")]
                self.assertEqual([call[:-1] for call in umount_calls], unmounts, calls)
                self.assertTrue(all(call[-1].endswith("/dev/nvidia12") for call in umount_calls), calls)

    def test_lazy_detach_leaves_a_mount_that_came_after_the_failed_unmount(self):
        # umount takes whatever is visible at the path. A mount another program makes there after the
        # plain unmount failed is not detached in place of the bind: neither someone else's, nor a mount
        # of the same deleted node that has another ID, as one made since would.
        for cover in ("/null", "/nvidia-rs-rmapi-gpu12//deleted"):
            with self.subTest(cover=cover):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], mounted=("nvidia12",),
                                            missing=("nvidia12",), unmount_error=True, mount_on_error=cover)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("not detaching the mount at", proc.stderr)
                self.assertEqual([line.split()[:-1] for line in calls], [["umount"]], calls)

    def test_a_run_waits_for_another_one(self):
        # Two runs at once would both read the mounts and records and then both change them: the
        # second waits for the first one's lock and then goes on.
        start = time.monotonic()
        proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], mounted=("nvidia12",), lock_held_for=1)
        self.assertGreaterEqual(time.monotonic() - start, 1)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(any(line.startswith("umount ") for line in calls), calls)

    def test_a_run_that_cannot_have_the_lock_changes_nothing(self):
        # flock gives up after its wait: nothing is unmounted, bound or cleared, and the status (75)
        # tells the caller so. A bind waits 60 seconds unless NV_RS_BIND_LOCK_WAIT says otherwise, and
        # an unbind, which a stop runs once, as long as it takes. A snapshot takes no lock.
        for args, wait, flock in ((["--unbind", "--only", "nvidia12"], "5", "flock -E 75 -w 5 8"),
                                  (["--bind", "--only", "nvidia12"], "5", "flock -E 75 -w 5 8"),
                                  (["--bind", "--only", "nvidia12"], None, "flock -E 75 -w 60 8")):
            with self.subTest(args=args, wait=wait):
                proc, calls = self.exercise(args, mounted=("nvidia12",), rdev={"nvidia12": "c3:1"}, lock_busy=True,
                                            staged=True, caps_nodes=True,
                                            extra_env=(("NV_RS_BIND_LOCK_WAIT", wait),) if wait else ())
                self.assertEqual(proc.returncode, 75, proc.stderr)
                self.assertIn(flock, proc.stderr.splitlines())
                self.assertIn(f"bind_dev_nodes.lock within {wait or 60} seconds", proc.stderr)
                self.assertEqual(calls, [])
        proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], lock_error=True)
        self.assertIn("flock -E 75 8", proc.stderr.splitlines())
        proc, calls = self.exercise(["--list-bound"], mounted=("nvidia12",), lock_busy=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.split(), ["nvidia12"])
        # flock failing for another reason is no busy lock: status 1, and still no change
        proc, calls = self.exercise(["--bind", "--only", "nvidia12"], lock_error=True, staged=True, caps_nodes=True)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("flock failed with status 1", proc.stderr)
        self.assertEqual(calls, [])

    def test_a_bind_claims_a_stock_path_before_it_keeps_or_changes_it(self):
        # A --bind creates NV_RS_BIND_CLAIM once it has the lock and has checked the node, before it
        # keeps or changes the stock path; a run that cannot have the lock creates none, and neither
        # does an --unbind or a bind whose node is covered. A claim that cannot be created fails the
        # run with the stock paths as they are.
        changes = ("mount", "umount", "mknod", "chmod", "chown")
        covered = {"mounted": ("nvidia12",), "mounts": {"nvidia-rs-rmapi-gpu12": "/null"}}
        with tempfile.TemporaryDirectory() as td:
            claim = Path(td) / "claim"
            for args, options, status in ((["--bind", "--only", "nvidia12"], {}, 0),
                                          (["--bind", "--only", "nvidia12"], {"lock_busy": True}, 75),
                                          (["--unbind", "--only", "nvidia12"], {}, 0),
                                          (["--bind", "--only", "nvidia12"], covered, 1)):
                with self.subTest(args=args, **options):
                    claim.unlink(missing_ok=True)
                    proc, calls = self.exercise(args, staged=True, caps_nodes=True,
                                                extra_env=(("NV_RS_BIND_CLAIM", str(claim)),), **options)
                    self.assertEqual(proc.returncode, status, proc.stderr)
                    self.assertEqual(claim.exists(), args[0] == "--bind" and status == 0)
                    self.assertEqual(calls == [], status == 75, calls)
                    if status:
                        self.assertFalse(any(line.split()[0] in changes for line in calls), calls)
            proc, calls = self.exercise(["--bind", "--only", "nvidia12"], staged=True, caps_nodes=True,
                                        extra_env=(("NV_RS_BIND_CLAIM", f"{td}/missing/claim"),))
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertIn(f"cannot create NV_RS_BIND_CLAIM ({td}/missing/claim); leaving the stock paths as they are",
                          proc.stderr)
            self.assertFalse(any(line.split()[0] in changes for line in calls), calls)

    def test_a_failed_unmount_that_changed_nothing_leaves_no_claim(self):
        # The claim goes with a bind whose first unmount fails: the path is as it was, and the stop
        # must not take off a bind the start neither kept nor changed.
        with tempfile.TemporaryDirectory() as td:
            claim = Path(td) / "claim"
            proc, calls = self.exercise(["--bind", "--only", "nvidia12"], mounted=("nvidia12",),
                                        rdev={"nvidia12": "c3:1"}, unmount_error=True,
                                        extra_env=(("NV_RS_BIND_CLAIM", str(claim)),))
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertEqual([line.split()[0] for line in calls], ["umount"])
            self.assertFalse(claim.exists())

    def test_a_major_195_alias_needs_its_source(self):
        # a source gone since the run looked keeps no alias, even over a node with the stock numbers
        proc, calls = self.exercise(["--bind", "--only", "nvidiactl"], missing=("nvidiactl",), major=True,
                                    rdev={"nvidiactl": "c3:ff"})
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertEqual(calls, [])

    def test_a_symlink_at_the_stock_path_is_not_live(self):
        # nvidia-ctk cdi generate skips it, so no CDI link is published for it
        proc, calls = self.exercise(["--live", "--only", "nvidia-uvm"], symlink_aliases=("nvidia-uvm",))
        self.assertEqual(proc.returncode, 1, proc.stderr)

    def test_the_wait_for_the_lock_can_be_shortened(self):
        # NV_RS_BIND_LOCK_WAIT replaces the 60 seconds: with 0, a lock another run holds fails the run
        # at once. A value that is not a number of seconds is refused before anything else.
        start = time.monotonic()
        proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], mounted=("nvidia12",), lock_held_for=5,
                                    staged=True, caps_nodes=True, extra_env=(("NV_RS_BIND_LOCK_WAIT", "0"),))
        self.assertLess(time.monotonic() - start, 4)
        self.assertEqual(proc.returncode, 75, proc.stderr)
        self.assertIn("bind_dev_nodes.lock within 0 seconds", proc.stderr)
        self.assertEqual(calls, [])
        for value in ("x", "-1", "1.5"):
            with self.subTest(value=value):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], mounted=("nvidia12",), staged=True,
                                            caps_nodes=True, extra_env=(("NV_RS_BIND_LOCK_WAIT", value),))
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("NV_RS_BIND_LOCK_WAIT is not a number of seconds", proc.stderr)
                self.assertEqual(calls, [])

    def test_unbind_removes_a_staging_directory_a_run_left(self):
        proc, calls = self.exercise(["--unbind", "--only", "nvidia12"], staged=True, caps_nodes=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(calls[0].startswith("rm -f ") and calls[0].endswith("/dev/.nvdriver.Left01/nvidiactl"), calls)
        self.assertTrue(calls[1].startswith("rm -f ") and calls[1].endswith("/run/nvdriver/staging"), calls)

    def test_missing_selected_source_does_not_skip_healthy_alias(self):
        proc, calls = self.exercise(["--bind", "--only", "nvidiactl", "nvidia12"], missing=("nvidiactl",))
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("cannot restore selected alias nvidiactl", proc.stderr)
        self.assertTrue(any(line.startswith("mount --bind ") and line.endswith("/dev/nvidia12")
                            for line in calls), calls)

    def test_selected_source_disappearing_after_preflight_is_failure(self):
        for alias in ("nvidia12", "nvidia-modeset"):
            with self.subTest(alias=alias):
                proc, calls = self.exercise(["--bind", "--only", "nvidiactl", alias],
                                            vanish_after_ctl=True)
                self.assertNotEqual(proc.returncode, 0, calls)
                self.assertTrue(any(line.startswith("mount --bind ") and
                                    line.endswith("/dev/nvidiactl") for line in calls), calls)
                self.assertFalse(any(line.startswith("mount --bind ") and
                                     line.endswith("/dev/" + alias) for line in calls), calls)

    def test_selection_preserves_legacy_capability_provisioning(self):
        for aliases, count in (([], 0), (["nvidia12"], 0), (["nvidia-modeset"], 0),
                               (["nvidiactl"], 3), (["nvidia-uvm"], 3)):
            with self.subTest(aliases=aliases):
                proc, calls = self.exercise(["--bind", "--only", *aliases], caps=True)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                created = [line for line in calls if line.startswith("mknod ")]
                self.assertEqual(len(created), count, calls)
                self.assertTrue(all("/dev/nvidia-caps/nvidia-cap" in line for line in created), calls)

    def removed_capability_nodes(self, args, extra_env=(), absent=("nvidiactl", "nvidia-uvm"), **options):
        """The removals of capability nodes in a run, by default with nothing at the control and UVM
        aliases' stock paths."""
        proc, calls = self.exercise(args, caps=True, caps_nodes=True, extra_env=extra_env, absent=absent,
                                    **options)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return [line for line in calls if line.startswith("rm ") and "/dev/nvidia-caps/" in line]

    def test_selection_limits_capability_removal_like_provisioning(self):
        for args, count in ((["--unbind"], 3), (["--unbind", "--only"], 0),
                            (["--unbind", "--only", "nvidia12"], 0),
                            (["--unbind", "--only", "nvidia-modeset"], 0),
                            (["--unbind", "--only", "nvidiactl"], 3),
                            (["--unbind", "--only", "nvidia-uvm"], 3),
                            (["--unbind", "--only", "nvidiactl", "nvidia-uvm"], 3)):
            with self.subTest(args=args):
                removed = self.removed_capability_nodes(args)
                self.assertEqual(len(removed), count, removed)

    def test_capability_nodes_stay_while_a_selected_alias_is_still_live(self):
        # A /dev/nvidiactl the kernel made stays live after the control alias's own unbind, and keeps
        # the capability nodes; one the unbind closed does not.
        # (chmod only logs here, so the closed node has mode 0 already)
        for options, count in (({}, 0), ({"made": ("nvidiactl",), "modes": {"nvidiactl": 0},
                                          "extra_env": (("NV_RS_UNBIND_CLOSE_NODES", "1"),)}, 3)):
            with self.subTest(**options):
                removed = self.removed_capability_nodes(["--unbind", "--only", "nvidiactl"], absent=("nvidia-uvm",),
                                                        major=True, rdev={"nvidiactl": "c3:ff"}, **options)
                self.assertEqual(len(removed), count, removed)

    def test_a_visible_bind_of_an_earlier_uvm_node_counts_only_with_its_number(self):
        # it opens the number the deleted node had: only the current node's keeps the capability nodes
        for rdev, count in (({}, 0), ({"nvidia-uvm": "c3:7"}, 3)):
            with self.subTest(rdev=rdev):
                removed = self.removed_capability_nodes(["--unbind", "--only", "nvidiactl"], absent=("nvidiactl",),
                                                        mounts={"nvidia-uvm": "/nvidia-rs-uvm//deleted"}, rdev=rdev)
                self.assertEqual(len(removed), count, removed)

    def test_a_covered_control_alias_keeps_the_capability_nodes_only_over_a_bind_of_its_node(self):
        # A mount over both the control node and its stock path shows its own device at each: that
        # alias counts as live only with a bind of the node under the mount on the stock path.
        for stock, count in ((("/null",), 3), (("/nvidia-rs-rmapi-ctl", "/null"), 0)):
            with self.subTest(stock=stock):
                removed = self.removed_capability_nodes(["--unbind", "--only", "nvidia-uvm"], absent=("nvidia-uvm",),
                                                        mounts={"nvidiactl": stock, "nvidia-rs-rmapi-ctl": "/null"})
                self.assertEqual(len(removed), count, removed)
        # a bind of the node under someone else's mount keeps them whatever device the path shows
        removed = self.removed_capability_nodes(["--unbind", "--only", "nvidia-uvm"], absent=("nvidia-uvm",),
                                                mounts={"nvidiactl": ("/nvidia-rs-rmapi-ctl", "/null")},
                                                rdev={"nvidiactl": "1:3"})
        self.assertEqual(removed, [])
        # mounts that cannot be told count as live, so the nodes stay
        for mounts in ({"nvidiactl": "/null", "nvidia-rs-rmapi-ctl": ("/null", "/null")},
                       {"nvidiactl": ("/null", "/null"), "nvidia-rs-rmapi-ctl": "/null"}):
            with self.subTest(mounts=mounts):
                removed = self.removed_capability_nodes(["--unbind", "--only", "nvidia-uvm"], absent=("nvidia-uvm",),
                                                        mounts=mounts, unsettled=tuple(mounts))
                self.assertEqual(removed, [])

    def test_unbind_leaves_a_mount_that_is_not_a_bind_of_the_source(self):
        # A cleanup after a failed or refused bind can meet someone else's mount: it stays, and the
        # capability nodes are still removed. That includes a mount of another file of the source's name
        # (/tmp's, or one on another filesystem). A bind of the source is unmounted, also once the source
        # is gone (//deleted) or where /dev is not a mount of its own.
        for record, dev_on_root, unmounted in (("/null", False, False), ("/tmp/nvidia-rs-uvm", False, False),
                                               ("0:9 /nvidia-rs-uvm", False, False),
                                               ("/nvidia-rs-uvm", True, False),
                                               ("/nvidia-rs-uvm", False, True),
                                               ("/nvidia-rs-uvm//deleted", False, True),
                                               ("/dev/nvidia-rs-uvm", True, True)):
            with self.subTest(record=record, dev_on_root=dev_on_root):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], mounts={"nvidia-uvm": record},
                                            caps=True, caps_nodes=True, dev_on_root=dev_on_root,
                                            absent=("nvidiactl",))
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(any(line.startswith("umount ") and line.endswith("/dev/nvidia-uvm")
                                     for line in calls), unmounted, calls)
                self.assertEqual("leaving the mount" in proc.stderr, not unmounted, proc.stderr)
                removed = [line for line in calls if line.startswith("rm ") and "/dev/nvidia-caps/" in line]
                self.assertEqual(len(removed), 3, calls)

    def test_unbind_fails_on_a_bind_another_mount_covers(self):
        # A bind of the source under someone else's mount cannot be removed until that mount goes; an
        # unbind that reported it gone would let the caller drop its record of it.
        for records in (("/nvidia-rs-uvm", "/null"), ("/nvidia-rs-uvm//deleted", "/null")):
            with self.subTest(records=records):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], mounts={"nvidia-uvm": records},
                                            caps=True, caps_nodes=True)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("covers it", proc.stderr)
                self.assertFalse(any(line.startswith(("umount ", "rm ")) for line in calls), calls)

    def test_unbind_removes_every_bind_of_the_source_down_to_another_mount(self):
        # A bind made over an older one (its node gone and back since) would show the older one again;
        # each goes, and one under someone else's mount is still a failure.
        for records, status, unmounts in ((("/nvidia-rs-uvm//deleted", "/nvidia-rs-uvm"), 0, 2),
                                          (("/null", "/nvidia-rs-uvm", "/nvidia-rs-uvm"), 0, 2),
                                          (("/nvidia-rs-uvm", "/null", "/nvidia-rs-uvm"), 1, 1)):
            with self.subTest(records=records):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], mounts={"nvidia-uvm": records},
                                            caps=True, caps_nodes=True)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertEqual(sum(line.startswith("umount ") for line in calls), unmounts, calls)
                self.assertEqual("covers it" in proc.stderr, status == 1, proc.stderr)

    def test_unbind_unmounts_nothing_it_cannot_identify(self):
        # Without the list of mounts at the path, the next one could be someone else's under a bind
        # of ours: the unbind stops there, whether mountinfo cannot be read at once or after removing
        # that bind.
        for records, unreadable_after, unmounts in (("/nvidia-rs-uvm", 0, 0), (("/null", "/nvidia-rs-uvm"), 1, 1)):
            with self.subTest(records=records, unreadable_after=unreadable_after):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], mounts={"nvidia-uvm": records},
                                            caps=True, caps_nodes=True, unreadable_after=unreadable_after)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("cannot read", proc.stderr)
                self.assertEqual(sum(line.startswith("umount ") for line in calls), unmounts, calls)
                self.assertFalse(any(line.startswith("rm ") for line in calls), calls)

    def test_bind_replaces_only_binds_of_its_source(self):
        # A mount with the source's device number opens the live device and is kept, whatever it is. Of
        # the others, an older bind of the source (its node gone since) is replaced, and someone else's
        # mount, one of another file of that name included, stays and the alias fails, with the binds
        # of the source over it left in place.
        for record, rdev, status, unmounted, mounted_again in (
                ("/null", None, 0, False, False),
                ("/nvidia-rs-uvm//deleted", {"nvidia-uvm": "c3:1"}, 0, True, True),
                ("/null", {"nvidia-uvm": "1:3"}, 1, False, False),
                ("0:9 /nvidia-rs-uvm", {"nvidia-uvm": "c3:1"}, 1, False, False),
                (("/null", "/nvidia-rs-uvm//deleted"), {"nvidia-uvm": "c3:1"}, 1, False, False)):
            with self.subTest(record=record, rdev=rdev):
                proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounts={"nvidia-uvm": record},
                                            rdev=rdev)
                self.assertEqual(proc.returncode, status, proc.stderr)
                self.assertEqual(any(line.startswith("umount ") for line in calls), unmounted, calls)
                self.assertEqual(any(line.startswith("mount --bind ") for line in calls), mounted_again, calls)
                self.assertEqual("refusing to replace the mount" in proc.stderr, status == 1, proc.stderr)
        # a refused stack claims nothing, so the unit's unbind does not take the bind over it off
        with tempfile.TemporaryDirectory() as td:
            claim = Path(td) / "claim"
            proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"],
                                        mounts={"nvidia-uvm": ("/null", "/nvidia-rs-uvm")}, rdev={"nvidia-uvm": "c3:1"},
                                        extra_env=(("NV_RS_BIND_CLAIM", str(claim)),))
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertFalse(claim.exists())

    def test_the_visible_mount_is_the_top_of_the_parent_chain_not_the_last_listed(self):
        # A mount propagated to the path under one already there is listed after it. Read in listing
        # order, the bind of ours under someone else's mount would look visible, and unmounting the path
        # would take their mount off; read by parent IDs, it is covered.
        for top_first in (False, True):
            with self.subTest(top_first=top_first):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], top_first=top_first,
                                            mounts={"nvidia-uvm": ("/nvidia-rs-uvm", "/null")})
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("the mount 0:5 /null covers it", proc.stderr)
                self.assertEqual(calls, [])
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], top_first=top_first,
                                            mounts={"nvidia-uvm": ("/null", "/nvidia-rs-uvm", "/nvidia-rs-uvm")})
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(sum(line.startswith("umount ") for line in calls), 2, calls)
                self.assertIn("leaving the mount at", proc.stderr)
                proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], top_first=top_first,
                                            mounts={"nvidia-uvm": ("/nvidia-rs-uvm//deleted", "/null")},
                                            rdev={"nvidia-uvm": "1:3"})
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("refusing to replace the mount", proc.stderr)
                self.assertEqual(calls, [])

    def test_mounts_in_no_stack_are_left_as_they_are(self):
        # Mounts side by side on /dev's mount, or on a mount of /dev another one hides, do not tell which
        # is visible: nothing is unmounted, and a bind fails unless the visible one opens the live device.
        for unsettled, dev_overmounted in ((("nvidia-uvm",), False), ((), True)):
            records = ("/nvidia-rs-uvm//deleted", "/nvidia-rs-uvm//deleted") if unsettled else "/nvidia-rs-uvm"
            options = dict(mounts={"nvidia-uvm": records}, unsettled=unsettled, dev_overmounted=dev_overmounted)
            with self.subTest(unsettled=bool(unsettled), dev_overmounted=dev_overmounted):
                proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("cannot tell which mount at", proc.stderr)
                self.assertEqual(calls, [])
                proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], rdev={"nvidia-uvm": "c3:1"},
                                            **options)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("cannot tell which mount at", proc.stderr)
                self.assertEqual(calls, [])
                proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], **options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(calls, [])

    def test_bind_fails_while_its_node_is_covered(self):
        # A mount over a bind of the node propagates onto the node where /dev is shared, and the node's
        # path then shows that mount's file: its device number matching the stock path's does not make
        # the stock path the live device. An earlier node's bind on the path hides the node as well.
        for cover in ("/null", "/nvidia-rs-uvm//deleted"):
            with self.subTest(cover=cover):
                proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"],
                                            mounts={"nvidia-uvm": ("/nvidia-rs-uvm", cover), "nvidia-rs-uvm": cover},
                                            rdev={"nvidia-uvm": "1:3", "nvidia-rs-uvm": "1:3"})
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn(f"nvidia-rs-uvm: the mount 0:5 {cover} covers it", proc.stderr)
                self.assertEqual(calls, [])
        # a bind of the node on itself is still the node
        proc, calls = self.exercise(["--bind", "--only", "nvidia-uvm"], mounts={"nvidia-rs-uvm": "/nvidia-rs-uvm"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(any(line.startswith("mount --bind ") for line in calls), calls)

    def test_a_caller_tracking_the_capability_nodes_keeps_them(self):
        # The NixOS units track which of them still use the nodes and pass NV_RS_UNBIND_KEEP_CAPS=1
        # until the last one unbinds.
        for args in (["--unbind"], ["--unbind", "--only", "nvidiactl"], ["--unbind", "--only", "nvidia-uvm"]):
            for value, count in (("1", 0), ("0", 3)):
                with self.subTest(args=args, value=value):
                    removed = self.removed_capability_nodes(args, extra_env={"NV_RS_UNBIND_KEEP_CAPS": value})
                    self.assertEqual(len(removed), count, removed)

    def test_a_selective_unbind_keeps_the_capability_nodes_the_other_alias_may_use(self):
        # While the control or UVM alias it did not select is live, its stock path opening the device
        # of its nvidia_rs node, which is there (a bind of the node or of an earlier one of its number,
        # whose file here has the same number, or for the control alias a major-195 node while
        # nvidia_rs has that number), a selective unbind leaves the nodes, whatever
        # NV_RS_UNBIND_KEEP_CAPS says.
        major_ctl = {"rdev": {"nvidiactl": "c3:ff"}, "major": True}
        for selected, options in (("nvidia-uvm", major_ctl), ("nvidia-uvm", {"mounted": ("nvidiactl",)}),
                                  ("nvidiactl", {"mounted": ("nvidia-uvm",)}),
                                  ("nvidiactl", {"mounts": {"nvidia-uvm": "/nvidia-rs-uvm//deleted"}})):
            with self.subTest(selected=selected, **options):
                removed = self.removed_capability_nodes(["--unbind", "--only", selected], absent=(),
                                                        extra_env={"NV_RS_UNBIND_KEEP_CAPS": "0"}, **options)
                self.assertEqual(removed, [])
        # Another device at the path does not keep them: one with another number, or at the control
        # alias's path 195:255 while nvidia_rs lacks it.
        for selected, options in (("nvidia-uvm", {"rdev": {"nvidiactl": "1:3"}}),
                                  ("nvidiactl", {"rdev": {"nvidia-uvm": "1:3"}}),
                                  ("nvidia-uvm", {"rdev": {"nvidiactl": "c3:0"}, "major": True}),
                                  ("nvidia-uvm", {"rdev": {"nvidiactl": "c3:ff"}})):
            with self.subTest(selected=selected, **options):
                removed = self.removed_capability_nodes(["--unbind", "--only", selected], absent=(), **options)
                self.assertEqual(len(removed), 3, removed)
        # Once its nvidia_rs node has gone (rmmod), neither a major-195 /dev/nvidiactl left on the path
        # nor a stale bind keeps them; nor does anything when the run selects both, or all.
        for selected, options in (("nvidia-uvm", {"missing": ("nvidiactl",)}),
                                  ("nvidia-uvm", {"mounted": ("nvidiactl",), "missing": ("nvidiactl",)}),
                                  ("nvidiactl", {"mounted": ("nvidia-uvm",), "missing": ("nvidia-uvm",)})):
            with self.subTest(selected=selected, **options):
                removed = self.removed_capability_nodes(["--unbind", "--only", selected], absent=(), **options)
                self.assertEqual(len(removed), 3, removed)
        for args in (["--unbind"], ["--unbind", "--only", "nvidiactl", "nvidia-uvm"]):
            with self.subTest(args=args):
                self.assertEqual(len(self.removed_capability_nodes(args, absent=())), 3)

    def test_a_unit_unbind_closes_the_major_nodes_the_script_made(self):
        # With NV_RS_UNBIND_CLOSE_NODES=1 an unbind leaves a major-195 node the script made with no
        # access, so a GPU that takes its minor later is not opened with an earlier one's settings. A
        # node someone else made keeps its mode, and so does every node without the setting.
        args = ["--unbind", "--only", "nvidiactl", "nvidia12"]
        for made, value, closed in ((("nvidiactl", "nvidia12"), "1", ["nvidiactl", "nvidia12"]),
                                    (("nvidia12",), "1", ["nvidia12"]),
                                    ((), "1", []), (("nvidiactl", "nvidia12"), "0", [])):
            with self.subTest(made=made, value=value):
                proc, calls = self.exercise(args, made=made, extra_env=(("NV_RS_UNBIND_CLOSE_NODES", value),))
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual([line.rsplit("/", 1)[1] for line in calls if line.startswith("chmod 0 ")], closed)
                self.assertEqual(sorted(self.records.values()), sorted(["closed\n"] * len(closed) + [""] * (len(made) - len(closed))))
        # a run cut short at the chmod leaves the record pending: the node still counts as open, and
        # the next bind opens it again
        proc, calls = self.exercise(args, made=("nvidiactl",), extra_env=(("NV_RS_UNBIND_CLOSE_NODES", "1"),),
                                    interrupting=("chmod",))
        self.assertEqual(proc.returncode, -signal.SIGKILL, proc.stderr)
        self.assertEqual([line.rsplit("/", 1)[1] for line in calls if line.startswith("chmod 0 ")], ["nvidiactl"])
        self.assertEqual(list(self.records.values()), ["pending\n"])
        # a node it cannot close, or whose record it cannot write, goes: its old mode cannot outlast
        # the stop, whatever becomes of the records
        cases = [({"failing": ("chmod",)}, [])]
        if os.geteuid() != 0:
            cases.append(({"records_readonly": True}, [""]))
        for options, left in cases:
            with self.subTest(**options):
                proc, calls = self.exercise(args, made=("nvidiactl",), extra_env=(("NV_RS_UNBIND_CLOSE_NODES", "1"),),
                                            **options)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn("/dev/nvidiactl: it cannot be closed and recorded so in ", proc.stderr)
                self.assertEqual(list(self.records.values()), left)
                self.assertNotIn("nvidiactl", self.dev_after)
        # at a number nvidia_rs registered a device for, a udev event for it, queued or replayed, would
        # give a closed node a mode again: that node goes instead
        proc, calls = self.exercise(args, made=("nvidiactl", "nvidia12"), registered=(255,),
                                    extra_env=(("NV_RS_UNBIND_CLOSE_NODES", "1"),))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("/dev/nvidiactl: a udev event for 195:255 would give it a mode again", proc.stderr)
        self.assertEqual([line.rsplit("/", 1)[1] for line in calls if line.startswith("chmod 0 ")], ["nvidia12"])
        self.assertNotIn("nvidiactl", self.dev_after)
        self.assertIn("nvidia12", self.dev_after)
        self.assertEqual(list(self.records.values()), ["closed\n"])
        # a mount someone else left on the path keeps the node it shows as it is
        proc, calls = self.exercise(["--unbind", "--only", "nvidia-uvm"], made=("nvidia-uvm",),
                                    mounts={"nvidia-uvm": "/nvidia-rs-rmapi-gpu12"},
                                    extra_env=(("NV_RS_UNBIND_CLOSE_NODES", "1"),))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("leaving the mount", proc.stderr)
        self.assertFalse(any(line.startswith("chmod 0 ") for line in calls), calls)
        self.assertEqual(list(self.records.values()), [""])
        # a node it closed is not live: the UVM alias's unbind after the control one's removes the
        # capability nodes, though /dev/nvidiactl and its nvidia_rs node are still there. Its record
        # says so, not its mode alone, which can be 0 by policy. A pending one still counts as live,
        # and so does a closed one udev has given a mode again since.
        for closed, pending, mode, count in ((("nvidiactl",), (), 0, 3), (("nvidiactl",), (), 0o640, 0),
                                             ((), ("nvidiactl",), 0, 0), ((), (), 0, 0)):
            with self.subTest(closed=closed, pending=pending, mode=oct(mode)):
                removed = self.removed_capability_nodes(["--unbind", "--only", "nvidia-uvm"], absent=(),
                                                        made=("nvidiactl",), closed=closed, pending=pending,
                                                        modes={"nvidiactl": mode}, rdev={"nvidiactl": "c3:ff"},
                                                        major=True)
                self.assertEqual(len(removed), count, removed)

    def test_an_unbind_before_an_unload_drops_the_capability_nodes(self):
        # With NV_RS_UNBIND_DROP_CAPS=1 an unbind removes the nodes whatever it selects (an empty
        # selection and a GPU's alias alone included) and though the other alias is live, as every
        # --unbind did before the selection and live-alias rules; none goes while stock nvidia.ko is
        # loaded.
        for args in (["--unbind", "--only", "nvidia-uvm"], ["--unbind", "--only", "nvidiactl"], ["--unbind"],
                     ["--unbind", "--only"], ["--unbind", "--only", "nvidia12"]):
            count = 3
            with self.subTest(args=args):
                removed = self.removed_capability_nodes(args, absent=(), mounted=("nvidiactl", "nvidia-uvm"),
                                                        extra_env={"NV_RS_UNBIND_DROP_CAPS": "1"})
                self.assertEqual(len(removed), count, removed)
        removed = self.removed_capability_nodes(["--unbind", "--only", "nvidia-uvm"], stock_nvidia=True,
                                                extra_env={"NV_RS_UNBIND_DROP_CAPS": "1"})
        self.assertEqual(removed, [])
        # with NV_RS_UNBIND_KEEP_CAPS=1 as well it is a usage error, before the lock or any change
        for args in (["--unbind", "--only", "nvidiactl"], ["--bind"]):
            with self.subTest(args=args):
                proc, calls = self.exercise(args, caps=True, caps_nodes=True, staged=True,
                                            extra_env={"NV_RS_UNBIND_DROP_CAPS": "1", "NV_RS_UNBIND_KEEP_CAPS": "1"})
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("NV_RS_UNBIND_DROP_CAPS=1 and NV_RS_UNBIND_KEEP_CAPS=1 cannot both be set", proc.stderr)
                self.assertIn("Usage:", proc.stderr)
                self.assertEqual(calls, [])

    def test_empty_selection_leaves_standard_aliases_untouched(self):
        for mode in ("--bind", "--unbind"):
            proc, calls = self.exercise([mode, "--only"])
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(calls, [])

    def test_modeset_sysfs_compat_allows_bind_while_stock_blocks(self):
        for args in (["--bind", "--only", "nvidia-modeset"], ["--bind"]):
            with self.subTest(args=args, modeset_entry="nvidia_rs_modeset"):
                proc, calls = self.exercise(args, modeset_entry="nvidia_rs_modeset")
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertTrue(any(line.startswith("mount --bind ") and
                                    line.endswith("/dev/nvidia-modeset") for line in calls), calls)
        proc, calls = self.exercise(["--bind", "--only", "nvidia-modeset"], modeset_entry="stock")
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("cannot restore selected alias nvidia-modeset", proc.stderr)
        self.assertFalse(any(line.endswith("/dev/nvidia-modeset") for line in calls), calls)

        proc, calls = self.exercise(["--bind"], modeset_entry="stock")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertFalse(any(line.endswith("/dev/nvidia-modeset") for line in calls), calls)


class TestExtractGv100Firmware(unittest.TestCase):
    def test_all_rejects_conflicting_pack_and_manifest_paths_before_writing(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for out, manifest in (("gp104-runtime.fw", "gv100.json"),
                                  ("custom.fw", "gp100.fw"), ("custom.fw", "custom.fw")):
                with self.subTest(out=out, manifest=manifest):
                    pack = root / out
                    pack.write_bytes(b"existing pack")
                    proc = subprocess.run(
                        [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                         "--family", "all", "--out", str(pack), "--manifest", str(root / manifest),
                         "--rm-object", str(root / "missing-object")],
                        capture_output=True, text=True,
                    )
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("output path conflict", proc.stderr)
                    self.assertEqual(pack.read_bytes(), b"existing pack")
                    self.assertEqual(list(root.iterdir()), [pack])
                    pack.unlink()

    def test_all_rejects_implied_output_alias_of_rm_source(self):
        for alias in ("direct", "symlink", "hardlink", "directory-symlink"):
            with self.subTest(alias=alias), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                implied = root / "gp104-runtime.fw"
                source = implied if alias == "direct" else root / "rm-object"
                source.write_bytes(b"source")
                if alias == "symlink":
                    implied.symlink_to(source)
                if alias == "hardlink":
                    implied.hardlink_to(source)
                if alias == "directory-symlink":
                    directory = root / "inputs"
                    directory.mkdir()
                    implied.symlink_to(directory, target_is_directory=True)
                    (directory / "rm").symlink_to(source)
                    source = implied / "rm"
                before = set(root.iterdir())
                proc = subprocess.run(
                    [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                     "--family", "all", "--out", str(root / "gv100.fw"),
                     "--manifest", str(root / "manifest.json"), "--rm-object", str(source)],
                    capture_output=True, text=True,
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("output path conflict", proc.stderr)
                self.assertEqual(set(root.iterdir()), before)
                self.assertEqual(source.read_bytes(), b"source")

    def test_atomic_write_sets_readable_mode_and_preserves_existing_metadata(self):
        spec = importlib.util.spec_from_file_location(
            "extract_gv100_firmware", REPO / "tools/extract_gv100_firmware.py"
        )
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "manifest.json"
            mod._atomic_write_bytes(p, b"first\n")
            self.assertEqual(p.read_bytes(), b"first\n")
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o644)

            p.chmod(0o640)
            st_before = p.stat()
            with mock.patch.object(mod.os, "chown", wraps=mod.os.chown) as chown_mock:
                mod._atomic_write_bytes(p, b"second\n")
            self.assertEqual(p.read_bytes(), b"second\n")
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o640)
            chown_mock.assert_called_once()
            self.assertEqual(chown_mock.call_args.args[1:], (st_before.st_uid, st_before.st_gid))

    def test_missing_rm_object_gives_clean_error(self):
        proc = subprocess.run(
            [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
             "--rm-object", "/nonexistent/nv-kernel.o_binary"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("kernel object not found", proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)

    def test_legacy_family_check_mode_does_not_write_and_detects_staleness(self):
        if not STOCK_OBJ.is_file():
            self.skipTest("580.178.04 nv-kernel.o_binary not present on host")
        with tempfile.TemporaryDirectory() as td:
            out_gv = Path(td) / "gv100.fw"
            out_gm = Path(td) / "gm20x.fw"
            manifest = Path(td) / "gv100.json"

            # --check on missing gm20x.fw must fail and NOT create gm20x.fw
            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest), "--check"],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertFalse(out_gm.exists(), "--check must never write gm20x.fw")

            # Extract gm20x.fw, then --check must pass
            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(out_gm.is_file())

            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest), "--check"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            # Corrupt one byte -> --check must fail
            data = bytearray(out_gm.read_bytes())
            data[-1] ^= 0xff
            out_gm.write_bytes(bytes(data))
            proc = subprocess.run(
                [sys.executable, str(REPO / "tools/extract_gv100_firmware.py"),
                 "--rm-object", str(STOCK_OBJ), "--family", "gm20x",
                 "--out", str(out_gv), "--manifest", str(manifest), "--check"],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)


if __name__ == "__main__":
    unittest.main()
