#!/usr/bin/env python3
"""Offline tests for safe VFIO guest preparation in tools/vm/run_vfio_guest.py.

Nothing here touches PCI, loads a driver or starts QEMU: every host write goes through
`sh()` or `subprocess.run()`, and both are mocked wherever a code path could reach them."""
import fcntl
import gzip
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]

spec = importlib.util.spec_from_file_location("vfio_runner", ROOT / "tools/vm/run_vfio_guest.py")
runner = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = runner
spec.loader.exec_module(runner)

HEALTHY = {"taint": 0, "problems": []}
OOPS = {"taint": 128, "problems": ["host kernel has oops taint bit set (128)"]}


class Patching(unittest.TestCase):
    def start_patch(self, patcher):
        value = patcher.start()
        self.addCleanup(patcher.stop)
        return value

    def tempdir(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return Path(tmp.name)

    def set_umask(self, mask):
        self.addCleanup(os.umask, os.umask(mask))


class BdfValidationTests(unittest.TestCase):
    def test_accepts_standard_and_extended_domains(self):
        self.assertEqual(
            runner.normalize_bdfs(["0000:b3:00.0", "10000:E1:00.0", "0001:00:1f.7"]),
            ["0000:b3:00.0", "10000:e1:00.0", "0001:00:1f.7"],
        )

    def test_rejects_malformed_addresses(self):
        for bdf in ("invalid", "0000:01:20.0", "0000:01:00.8", "000:01:00.0", "123456789:00:00.0",
                    "../test", "0000:01:00.0; reboot", "0000:01:00"):
            with self.subTest(bdf=bdf):
                with self.assertRaisesRegex(ValueError, "Invalid PCI BDF"):
                    runner.normalize_bdfs([bdf])

    def test_rejects_non_canonical_domain_aliases(self):
        # The kernel prints the domain with %04x: longer domains never start with 0, and an
        # alias would get its own lock and artifact directory for the same device.
        for bdf in ("00000:01:00.0", "000010000:e1:00.0", "010000:e1:00.0"):
            with self.subTest(bdf=bdf):
                with self.assertRaisesRegex(ValueError, "Invalid PCI BDF"):
                    runner.normalize_bdfs([bdf])

    def test_rejects_repeated_address(self):
        with self.assertRaisesRegex(ValueError, "more than once"):
            runner.normalize_bdfs(["0000:01:00.0", "0000:01:00.0".upper()])


class MainFlowTests(Patching):
    """main() ordering, prepare-only and the health/lock gates, with every host action mocked."""

    def setUp(self):
        root = self.tempdir()
        (root / "reports").mkdir()
        self.root = root
        self.start_patch(patch.object(runner, "ROOT", root))
        self.start_patch(patch.object(runner, "OUT", root / "out"))
        self.start_patch(patch.object(runner, "VMLINUZ", root / "vmlinuz"))
        self.start_patch(patch.object(sys, "argv", ["run_vfio_guest.py", "--bdf", "0000:01:00.0"]))
        self.health = self.start_patch(patch.object(runner, "host_health", return_value=HEALTHY))
        self.build = self.start_patch(patch.object(runner, "build_initramfs"))
        self.snapshot = self.start_patch(patch.object(runner, "snapshot_kernel_image"))
        self.qemu = self.start_patch(patch.object(runner, "build_qemu_cmd", return_value=["qemu"]))
        self.handoff = self.start_patch(patch.object(runner, "hand_off_to_vfio"))
        self.run = self.start_patch(patch.object(runner.subprocess, "run"))
        self.stdout = self.start_patch(patch.object(sys, "stdout", io.StringIO()))
        self.stderr = self.start_patch(patch.object(sys, "stderr", io.StringIO()))

    def test_preparation_happens_before_handoff_and_qemu(self):
        order = []
        self.build.side_effect = lambda *a, **k: order.append("initramfs")
        self.snapshot.side_effect = lambda *a, **k: order.append("kernel")
        self.qemu.side_effect = lambda *a, **k: order.append("qemu_cmd") or ["qemu"]
        self.handoff.side_effect = lambda *a, **k: order.append("handoff")
        self.run.side_effect = lambda *a, **k: order.append("qemu") or subprocess.CompletedProcess([], 0, "", "")

        runner.main()

        self.assertEqual(order, ["initramfs", "kernel", "qemu_cmd", "handoff", "qemu"])
        # QEMU boots the run's own copy, not the shared image.
        source, copy = self.snapshot.call_args.args
        self.assertEqual(source, self.root / "vmlinuz")
        self.assertEqual(copy.parent.parent, self.root / "out")
        self.assertEqual(self.qemu.call_args.kwargs["vmlinuz"], copy)

    def test_preparation_failure_never_hands_off(self):
        for target in ("build", "snapshot", "qemu"):
            with self.subTest(failing=target):
                getattr(self, target).side_effect = RuntimeError(f"{target} failed")

                with self.assertRaisesRegex(RuntimeError, f"{target} failed"):
                    runner.main()

                getattr(self, target).side_effect = None
                self.handoff.assert_not_called()
                self.run.assert_not_called()

    def test_prepare_only_stops_before_any_host_change(self):
        sys.argv.append("--prepare-only")

        self.assertEqual(runner.main(), 0)

        self.build.assert_called_once()
        self.handoff.assert_not_called()
        self.run.assert_not_called()
        prepared = json.loads(self.stdout.getvalue())
        self.assertTrue(prepared["prepared"])
        self.assertEqual(prepared["bdfs"], ["0000:01:00.0"])
        self.assertEqual(prepared["qemu_cmd"], ["qemu"])

    def test_invalid_bdf_stops_before_anything(self):
        sys.argv[:] = ["run_vfio_guest.py", "--bdf", "0000:01:00.0;id", "--prepare-only"]

        with self.assertRaises(SystemExit) as exc:
            runner.main()

        self.assertEqual(exc.exception.code, 2)
        self.health.assert_not_called()
        self.build.assert_not_called()

    def test_extended_domain_bdf_is_accepted(self):
        sys.argv[:] = ["run_vfio_guest.py", "--bdf", "10000:E1:00.0", "--prepare-only"]

        self.assertEqual(runner.main(), 0)

        self.assertEqual(self.qemu.call_args.args[0], ["10000:e1:00.0"])

    def test_unhealthy_or_unverifiable_host_stops_before_preparation(self):
        for health in (OOPS, {"taint": None, "problems": ["cannot read kernel taint"]}):
            with self.subTest(health=health["problems"][0]):
                self.health.return_value = health

                self.assertEqual(runner.main(), 1)

                self.assertIn(f"ABORT: {health['problems'][0]}", self.stdout.getvalue())
                self.build.assert_not_called()
                self.handoff.assert_not_called()

    def test_busy_gpu_lock_stops_before_preparation(self):
        held = runner.acquire_bdf_locks(["0000:01:00.0"], runner.OUT / ".locks")
        self.addCleanup(lambda: [os.close(fd) for fd in held])

        self.assertEqual(runner.main(), 1)

        self.assertIn("already using 0000:01:00.0", self.stdout.getvalue())
        self.build.assert_not_called()
        self.handoff.assert_not_called()

    def test_gpu_locks_are_released_when_main_returns_or_raises(self):
        sys.argv.append("--prepare-only")
        self.assertEqual(runner.main(), 0)
        self.build.side_effect = RuntimeError("initramfs failed")
        with self.assertRaises(RuntimeError):
            runner.main()

        fds = runner.acquire_bdf_locks(["0000:01:00.0"], runner.OUT / ".locks")
        runner.release_bdf_locks(fds)

    def test_unhealthy_handoff_returns_failure_without_qemu(self):
        self.handoff.side_effect = runner.HostUnhealthyError(OOPS)

        self.assertEqual(runner.main(), 1)

        self.assertIn("ABORT: host kernel has oops taint", self.stderr.getvalue())
        self.run.assert_not_called()

    def test_handoff_error_propagates_without_qemu(self):
        error = subprocess.CalledProcessError(1, "tee")
        self.handoff.side_effect = error

        with self.assertRaises(subprocess.CalledProcessError) as raised:
            runner.main()

        self.assertIs(raised.exception, error)
        self.run.assert_not_called()


class HandoffTests(Patching):
    """hand_off_to_vfio(): health rechecks and the minimal partial-handoff diagnostics."""

    def setUp(self):
        self.bind = self.start_patch(patch.object(runner, "ensure_vfio_bound"))
        self.health = self.start_patch(patch.object(runner, "host_health", return_value=HEALTHY))
        self.driver = self.start_patch(patch.object(runner, "bound_driver", return_value="nvidia"))
        self.clients = self.start_patch(patch.object(runner, "check_no_active_gpu_clients"))
        self.stderr = self.start_patch(patch.object(sys, "stderr", io.StringIO()))

    def bind_members(self, failing=None, error=None):
        """ensure_vfio_bound() stand-in: one write-requiring member per group."""

        def bind(bdf, *, before_member_writes, **kwargs):
            if failing == (bdf, "before"):
                raise error
            before_member_writes(bdf, runner.bound_driver(bdf))
            if failing == (bdf, "after"):
                raise error
            return [bdf]

        self.bind.side_effect = bind

    def test_all_groups_then_final_recheck(self):
        self.bind_members()

        runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        self.assertEqual(self.bind.call_count, 2)
        # Two rechecks per nvidia-bound member (around its client check), plus the one
        # before QEMU.
        self.assertEqual(self.health.call_count, 5)
        self.assertEqual(self.stderr.getvalue(), "")

    def test_unhealthy_before_first_write_reports_nothing(self):
        self.bind_members()
        self.health.return_value = OOPS

        with self.assertRaises(runner.HostUnhealthyError):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        self.bind.assert_called_once()
        self.assertEqual(self.stderr.getvalue(), "")

    def test_unhealthy_before_second_group_reports_first(self):
        self.bind_members()
        # Both rechecks of the first member pass; the first one of the second fails.
        self.health.side_effect = [HEALTHY, HEALTHY, OOPS]

        with self.assertRaises(runner.HostUnhealthyError):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0", "0000:03:00.0"])

        report = self.stderr.getvalue()
        self.assertIn("PARTIAL VFIO HANDOFF: stopped by a failed host health check", report)
        self.assertIn("on vfio-pci: 0000:01:00.0", report)
        self.assertIn("interrupted group: 0000:02:00.0 (no write attempted)", report)
        self.assertIn("not attempted: 0000:03:00.0", report)
        self.assertIn("No automatic driver restore was attempted", report)

    def test_unhealthy_after_last_group_prevents_qemu_and_reports(self):
        self.bind_members()
        self.health.side_effect = [HEALTHY, HEALTHY, OOPS]

        with self.assertRaises(runner.HostUnhealthyError):
            runner.hand_off_to_vfio(["0000:01:00.0"])

        self.assertIn("on vfio-pci: 0000:01:00.0", self.stderr.getvalue())
        self.assertNotIn("interrupted group", self.stderr.getvalue())

    def test_error_in_first_group_before_writes_reports_nothing(self):
        error = RuntimeError("refusing to unbind")
        self.bind_members(failing=("0000:01:00.0", "before"), error=error)

        with self.assertRaises(RuntimeError) as raised:
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        self.assertIs(raised.exception, error)
        self.assertEqual(self.stderr.getvalue(), "")

    def test_error_in_first_group_after_writes_is_reported(self):
        error = subprocess.CalledProcessError(1, "tee")
        self.bind_members(failing=("0000:01:00.0", "after"), error=error)

        with self.assertRaises(subprocess.CalledProcessError) as raised:
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        self.assertIs(raised.exception, error)
        report = self.stderr.getvalue()
        self.assertIn("stopped by CalledProcessError", report)
        self.assertIn("interrupted group: 0000:01:00.0 (may be partially handed to vfio-pci)", report)
        self.assertIn("not attempted: 0000:02:00.0", report)

    def test_error_in_second_group_reports_both(self):
        self.bind_members(failing=("0000:02:00.0", "after"), error=RuntimeError("bind failed"))

        with self.assertRaisesRegex(RuntimeError, "bind failed"):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        report = self.stderr.getvalue()
        self.assertIn("on vfio-pci: 0000:01:00.0", report)
        self.assertIn("interrupted group: 0000:02:00.0 (may be partially", report)

    def test_clients_rechecked_after_health_scan_before_writes(self):
        events = []
        self.health.side_effect = lambda: events.append("health") or HEALTHY
        self.clients.side_effect = lambda dev: events.append(f"clients {dev}")

        def bind(bdf, *, before_member_writes, **kwargs):
            before_member_writes(bdf, runner.bound_driver(bdf))
            events.append("writes")
            return [bdf]

        self.bind.side_effect = bind

        runner.hand_off_to_vfio(["0000:01:00.0"])

        self.assertEqual(events, ["health", "clients 0000:01:00.0", "health", "writes", "health"])

    def test_client_recheck_skipped_when_not_on_nvidia_or_forced(self):
        self.bind_members()
        self.driver.return_value = None
        runner.hand_off_to_vfio(["0000:01:00.0"])
        self.driver.return_value = "nvidia"
        runner.hand_off_to_vfio(["0000:01:00.0"], force_unbind=True)

        self.clients.assert_not_called()

    def test_health_failing_during_client_check_stops_before_writes(self):
        """A D-state task or an oops that appears while fuser runs is caught before the unbind."""
        self.bind_members()
        hung = {"taint": 0, "problems": ["NVIDIA task in uninterruptible sleep (D): pid=7 tid=7 comm=nv_open_q"]}
        for later in (OOPS, hung):
            with self.subTest(later=later["problems"][0]):
                self.health.side_effect = [HEALTHY, later]

                with self.assertRaises(runner.HostUnhealthyError):
                    runner.hand_off_to_vfio(["0000:01:00.0"])

                self.assertEqual(self.stderr.getvalue(), "")

    def test_driver_change_during_checks_stops_before_writes(self):
        def bind(bdf, *, before_member_writes, **kwargs):
            before_member_writes(bdf, None)  # observed unbound; nvidia binds it meanwhile
            return [bdf]

        self.bind.side_effect = bind

        with self.assertRaisesRegex(RuntimeError, r"changed driver during the health checks \(None -> nvidia\)"):
            runner.hand_off_to_vfio(["0000:01:00.0"])

        self.assertEqual(self.stderr.getvalue(), "")

    def test_client_refused_by_recheck_reports_nothing(self):
        """A refusal before the first write is not a partial handoff."""
        self.bind_members()
        self.clients.side_effect = RuntimeError("refusing to unbind 0000:01:00.0")

        with self.assertRaisesRegex(RuntimeError, "refusing to unbind"):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        self.assertEqual(self.stderr.getvalue(), "")

    def test_no_report_when_no_write_was_attempted(self):
        """Groups already on vfio-pci need no write; a failed final check is not partial."""
        self.bind.side_effect = lambda bdf, **kwargs: [bdf]
        self.health.return_value = OOPS

        with self.assertRaises(runner.HostUnhealthyError):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0"])

        self.assertEqual(self.stderr.getvalue(), "")

    def test_pending_request_sharing_a_handled_group_is_not_called_unmodified(self):
        def bind(bdf, *, before_member_writes, **kwargs):
            if bdf == "0000:02:00.0":
                raise RuntimeError("bind failed")
            before_member_writes(bdf, runner.bound_driver(bdf))
            return ["0000:01:00.0", "0000:01:00.1"]

        self.bind.side_effect = bind

        with self.assertRaisesRegex(RuntimeError, "bind failed"):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0", "0000:01:00.1"])

        report = self.stderr.getvalue()
        self.assertIn("on vfio-pci: 0000:01:00.0 (group members: 0000:01:00.0, 0000:01:00.1)", report)
        self.assertIn("not attempted: 0000:01:00.1", report)
        self.assertNotIn("not modified", report)

    def test_report_is_derived_from_finished_names(self):
        """The interrupted and pending groups come from what was handed over, in request
        order, so no group can be dropped from the report or listed twice."""
        def bind(bdf, *, before_member_writes, **kwargs):
            if bdf == "0000:02:00.0":
                raise KeyboardInterrupt
            before_member_writes(bdf, runner.bound_driver(bdf))
            return [bdf]

        self.bind.side_effect = bind

        with self.assertRaises(KeyboardInterrupt):
            runner.hand_off_to_vfio(["0000:01:00.0", "0000:02:00.0", "0000:03:00.0"])

        lines = self.stderr.getvalue().splitlines()
        self.assertEqual([line for line in lines if "0000:01:00.0" in line],
                         ["  on vfio-pci: 0000:01:00.0 (group members: 0000:01:00.0)"])
        report = "\n".join(lines)
        self.assertIn("interrupted group: 0000:02:00.0 (no write attempted)", report)
        self.assertIn("not attempted: 0000:03:00.0", report)

    def test_interrupt_is_reported_and_reraised(self):
        self.bind_members(failing=("0000:01:00.0", "after"), error=KeyboardInterrupt())

        with self.assertRaises(KeyboardInterrupt):
            runner.hand_off_to_vfio(["0000:01:00.0"])

        self.assertIn("stopped by KeyboardInterrupt", self.stderr.getvalue())

    def test_reporting_failure_never_hides_original_error(self):
        error = RuntimeError("bind failed")
        self.bind_members(failing=("0000:01:00.0", "after"), error=error)
        broken = Mock(write=Mock(side_effect=[OSError("stderr closed"), 0, 0, 0]))
        self.start_patch(patch.object(sys, "stderr", broken))

        with self.assertRaises(RuntimeError) as raised:
            runner.hand_off_to_vfio(["0000:01:00.0"])

        self.assertIs(raised.exception, error)


class FakeSys:
    """A synthetic /sys/bus/pci tree; only the reads of ensure_vfio_bound() go through it."""

    def __init__(self, root: Path):
        self.root = root
        self.devices = root / "bus/pci/devices"
        self.drivers = root / "bus/pci/drivers"
        self.devices.mkdir(parents=True)
        (self.drivers / "vfio-pci").mkdir(parents=True)

    def group(self, members, driver="nvidia"):
        group = self.root / "kernel/iommu_groups" / members[0] / "devices"
        group.mkdir(parents=True)
        for dev in members:
            (self.devices / dev).mkdir()
            (self.devices / dev / "iommu_group").symlink_to(group.parent)
            (group / dev).mkdir()
            (self.drivers / driver).mkdir(exist_ok=True)
            (self.devices / dev / "driver").symlink_to(self.drivers / driver)


class EnsureVfioBoundHookTests(Patching):
    def setUp(self):
        self.sys = FakeSys(self.tempdir() / "sys")
        # No real host write may happen in this class.
        self.sh = self.start_patch(patch.object(runner, "sh"))
        self.start_patch(patch.object(runner, "check_no_active_gpu_clients"))

    def test_hook_runs_before_each_members_writes(self):
        self.sys.group(["0000:01:00.0", "0000:01:00.1"])
        events = []
        self.sh.side_effect = lambda cmd, **k: events.append(cmd)

        members = runner.ensure_vfio_bound(
            "0000:01:00.0", before_member_writes=lambda dev, drv: events.append(f"hook {dev} {drv}"), sys_root=self.sys.root
        )

        self.assertEqual(members, ["0000:01:00.0", "0000:01:00.1"])
        self.assertEqual(events, ["hook 0000:01:00.0 nvidia", *self.writes("0000:01:00.0"),
                                  "hook 0000:01:00.1 nvidia", *self.writes("0000:01:00.1")])

    @staticmethod
    def writes(dev, driver="nvidia"):
        return [
            f"echo {dev} | sudo tee /sys/bus/pci/drivers/{driver}/unbind >/dev/null",
            f"echo vfio-pci | sudo tee /sys/bus/pci/devices/{dev}/driver_override >/dev/null",
            f"echo {dev} | sudo tee /sys/bus/pci/drivers/vfio-pci/bind >/dev/null",
        ]

    def bridged_group(self, gpu_driver="nvidia"):
        """A GPU at 0000:01:00.0 behind its own root port 0000:00:01.0 (on pcieport), both
        in one IOMMU group, laid out the way sysfs nests a device under its parent."""
        bridge, gpu = "0000:00:01.0", "0000:01:00.0"
        bridge_dir = self.sys.root / "devices/pci0000:00" / bridge
        gpu_dir = bridge_dir / gpu
        gpu_dir.mkdir(parents=True)
        (bridge_dir / "class").write_text("0x060400\n")
        group = self.sys.root / "kernel/iommu_groups/1/devices"
        group.mkdir(parents=True)
        for dev, path, driver in ((bridge, bridge_dir, "pcieport"), (gpu, gpu_dir, gpu_driver)):
            (self.sys.devices / dev).symlink_to(path)
            (path / "iommu_group").symlink_to(group.parent)
            (group / dev).mkdir()
            (self.sys.drivers / driver).mkdir(exist_ok=True)
            (path / "driver").symlink_to(self.sys.drivers / driver)
        return bridge, gpu

    def test_accepted_upstream_bridge_is_neither_checked_nor_written(self):
        bridge, gpu = self.bridged_group()
        hook = Mock()

        bound = runner.ensure_vfio_bound(gpu, before_member_writes=hook, sys_root=self.sys.root)

        self.assertEqual(bound, [gpu])
        hook.assert_called_once_with(gpu, "nvidia")
        commands = [c.args[0] for c in self.sh.call_args_list]
        self.assertEqual(commands, self.writes(gpu))
        runner.check_no_active_gpu_clients.assert_called_once_with(gpu)

    def test_accepted_bridge_does_not_require_the_vfio_module(self):
        """Only the members the runner would bind decide whether vfio-pci must be loaded."""
        bridge, gpu = self.bridged_group(gpu_driver="vfio-pci")
        # The GPU already sits on vfio-pci, but the driver directory the bind would use is gone.
        detached = self.sys.root / "detached/vfio-pci"
        detached.mkdir(parents=True)
        gpu_driver = self.sys.devices / gpu / "driver"
        gpu_driver.unlink()
        gpu_driver.symlink_to(detached)
        (self.sys.drivers / "vfio-pci").rmdir()
        hook = Mock()

        self.assertEqual(runner.ensure_vfio_bound(gpu, before_member_writes=hook, sys_root=self.sys.root), [gpu])
        hook.assert_not_called()
        self.sh.assert_not_called()

    def test_unloaded_vfio_module_is_refused_before_any_hook_or_write(self):
        """Loading vfio-pci binds devices host-wide outside these checks; the runner leaves
        it to the operator."""
        self.sys.group(["0000:01:00.0"])
        (self.sys.drivers / "vfio-pci").rmdir()
        hook = Mock()

        with self.assertRaisesRegex(RuntimeError, r"vfio-pci module is not loaded.*the requested ones included"):
            runner.ensure_vfio_bound("0000:01:00.0", before_member_writes=hook, sys_root=self.sys.root)

        hook.assert_not_called()
        self.sh.assert_not_called()

    def test_failing_hook_stops_before_that_members_writes(self):
        self.sys.group(["0000:01:00.0", "0000:01:00.1"])

        def hook(dev, drv):
            if dev == "0000:01:00.1":
                raise runner.HostUnhealthyError(OOPS)

        with self.assertRaises(runner.HostUnhealthyError):
            runner.ensure_vfio_bound("0000:01:00.0", before_member_writes=hook, sys_root=self.sys.root)

        commands = [c.args[0] for c in self.sh.call_args_list]
        self.assertEqual(commands, self.writes("0000:01:00.0"))
        self.assertFalse(any("0000:01:00.1" in cmd for cmd in commands))

    def test_members_already_on_vfio_need_no_recheck(self):
        self.sys.group(["0000:01:00.0"], driver="vfio-pci")
        hook = Mock()

        runner.ensure_vfio_bound("0000:01:00.0", before_member_writes=hook, sys_root=self.sys.root)

        hook.assert_not_called()
        self.sh.assert_not_called()


class FakeProc:
    """A synthetic /proc tree with a matching mountinfo file."""

    def __init__(self, root: Path, taint="0", proc_options="rw", super_options="rw"):
        self.root = root
        root.mkdir(parents=True)
        if taint is not None:
            (root / "sys/kernel").mkdir(parents=True)
            (root / "sys/kernel/tainted").write_text(f"{taint}\n")
        self.mountinfo = root.parent / f"{root.name}-mountinfo"
        self.mountinfo.write_text(
            "25 1 0:23 / /sys rw - sysfs sysfs rw\n"
            f"{runner.visible_mount_id(root)} 34 0:26 / {self.escaped(root)} {proc_options} shared:5 - proc proc {super_options}\n"
        )

    @staticmethod
    def escaped(path):
        # mountinfo escapes a space in a mount point as \040.
        return str(path).replace(" ", "\\040")

    def task(self, pid, comm, state, threads=()):
        entry = self.root / str(pid)
        (entry / "task" / str(pid)).mkdir(parents=True)
        (entry / "stat").write_text(f"{pid} ({comm}) {state} 1 0 0\n")
        for tid, tcomm, tstate in threads:
            (entry / "task" / str(tid)).mkdir(parents=True)
            (entry / "task" / str(tid) / "stat").write_text(f"{tid} ({tcomm}) {tstate} 1 0 0\n")

    def health(self):
        return runner.host_health(self.root, mountinfo=self.mountinfo)


class HostHealthTests(Patching):
    def setUp(self):
        self.base = self.tempdir()
        self.proc = FakeProc(self.base / "proc")

    def test_clean_host(self):
        self.proc.task(1, "systemd", "S")
        self.proc.task(900, "nvidia-persistenced", "S")
        self.proc.task(901, "kworker/u8:1", "D")

        self.assertEqual(self.proc.health(), {"taint": 0, "problems": []})

    def test_oops_taint(self):
        proc = FakeProc(self.base / "oops", taint="4224")

        health = proc.health()

        self.assertEqual(health["taint"], 4224)
        self.assertIn("oops taint", health["problems"][0])

    def test_other_taint_bits_are_healthy(self):
        self.assertEqual(FakeProc(self.base / "p", taint="4097").health()["problems"], [])

    def test_hung_nvidia_tasks_are_detected(self):
        for comm in ("nv_open_q", "nvidia-smi", "nvidia"):
            with self.subTest(comm=comm):
                proc = FakeProc(self.base / comm)
                proc.task(1234, comm, "D")

                problems = proc.health()["problems"]

                self.assertEqual(len(problems), 1)
                self.assertIn(f"comm={comm}", problems[0])

    def test_hung_worker_thread_of_nvidia_process(self):
        self.proc.task(700, "nvidia-smi", "S", threads=[(701, "worker", "D")])

        self.assertEqual(
            runner.find_nvidia_d_state_tasks(self.proc.root, mountinfo=self.proc.mountinfo),
            [{"pid": 700, "tid": 701, "comm": "worker", "process_comm": "nvidia-smi"}],
        )

    def test_comm_with_spaces_and_parentheses(self):
        self.proc.task(42, "nvidia (x) y", "D")

        self.assertEqual(len(self.proc.health()["problems"]), 1)

    def test_non_utf8_task_name_is_not_a_failure(self):
        entry = self.proc.root / "55"
        (entry / "task/55").mkdir(parents=True)
        (entry / "stat").write_bytes(b"55 (caf\xe9\xff) S 1 0 0\n")
        self.proc.task(56, "nvidia-smi", "D")

        problems = self.proc.health()["problems"]

        self.assertEqual(len(problems), 1)
        self.assertIn("comm=nvidia-smi", problems[0])

    def test_taint_is_read_after_the_task_scan(self):
        real_scan = runner.find_nvidia_d_state_tasks

        def scan_during_which_the_kernel_oopses(*args, **kwargs):
            result = real_scan(*args, **kwargs)
            (self.proc.root / "sys/kernel/tainted").write_text("128\n")
            return result

        with patch.object(runner, "find_nvidia_d_state_tasks", side_effect=scan_during_which_the_kernel_oopses):
            health = self.proc.health()

        self.assertEqual(health["taint"], 128)
        self.assertIn("oops taint", health["problems"][0])

    def test_unreadable_or_garbage_taint_fails_closed(self):
        for taint in (None, "not-a-number"):
            with self.subTest(taint=taint):
                proc = FakeProc(self.base / f"t{taint}", taint=taint)

                health = proc.health()

                self.assertIsNone(health["taint"])
                self.assertIn("cannot read kernel taint", health["problems"][0])

    def test_unscannable_proc_fails_closed(self):
        with patch.object(Path, "iterdir", side_effect=PermissionError("denied")):
            problems = self.proc.health()["problems"]

        self.assertEqual(len(problems), 1)
        self.assertIn("cannot scan", problems[0])

    def test_malformed_stat_fails_closed(self):
        (self.proc.root / "77").mkdir()
        (self.proc.root / "77/stat").write_text("garbage")

        self.assertIn("cannot inspect", self.proc.health()["problems"][0])

    def test_task_that_exits_mid_scan_is_skipped(self):
        (self.proc.root / "88").mkdir()

        self.assertEqual(self.proc.health()["problems"], [])


class HidepidTests(Patching):
    def setUp(self):
        self.base = self.tempdir()

    def problem(self, proc, groups=(1000,)):
        return runner.proc_hidepid_problem(proc.root, mountinfo=proc.mountinfo, groups=groups)

    def test_root_is_not_exempt_under_hidepid(self):
        """Outside the gid= group, root's view depends on ptrace_may_access(), which an LSM
        can deny."""
        for options in ("rw,hidepid=invisible,gid=27", "rw,hidepid=noaccess,gid=27",
                        "rw,hidepid=ptraceable", "rw,hidepid=ptraceable,gid=0"):
            with self.subTest(options=options):
                proc = FakeProc(self.base / options.replace(",", "_"), super_options=options)

                self.assertIn("hidepid", self.problem(proc, groups=(0,)))

    def test_omitted_gid_is_the_kernels_default_group_0(self):
        """The kernel's default gid is 0 and it never prints gid=0 in the mount options."""
        for mode in ("invisible", "noaccess", "2", "1"):
            with self.subTest(mode=mode):
                proc = FakeProc(self.base / mode, super_options=f"rw,hidepid={mode}")

                self.assertIsNone(self.problem(proc, groups=(0,)))
                self.assertIn("hidepid", self.problem(proc, groups=(1000,)))

    def test_the_visible_mount_is_found_by_id_not_position(self):
        """mountinfo is in namespace order: a covered mount can be listed after the one on top."""
        proc = FakeProc(self.base / "p", super_options="rw,hidepid=2")
        covered = proc.mountinfo.read_text().splitlines()[1].split(" ", 1)[1]
        with proc.mountinfo.open("a") as out:
            out.write(f"999 {covered.replace('hidepid=2', 'hidepid=0')}\n")

        self.assertIn("hidepid=2", self.problem(proc))

    def test_non_utf8_mount_point_is_not_a_failure(self):
        proc = FakeProc(self.base / "p", super_options="rw,hidepid=2")
        with proc.mountinfo.open("ab") as out:
            out.write(b"40 1 0:40 / /mnt/caf\xe9\xff rw - ext4 /dev/sda1 rw\n")

        self.assertIn("hidepid=2", self.problem(proc))

    def test_root_in_gid_group_is_admitted_before_ptrace(self):
        proc = FakeProc(self.base / "p", super_options="rw,hidepid=invisible,gid=0")

        self.assertIsNone(self.problem(proc, groups=(0,)))

    def test_default_mount_is_complete(self):
        self.assertIsNone(self.problem(FakeProc(self.base / "p")))

    def test_hidepid_hides_tasks_from_unprivileged_reader(self):
        for options in ("rw,hidepid=2", "rw,hidepid=invisible", "rw,hidepid=1", "rw,hidepid=ptraceable"):
            with self.subTest(options=options):
                proc = FakeProc(self.base / options.replace(",", "_"), super_options=options)

                self.assertIn("hidepid", self.problem(proc))

    def test_hidepid_in_per_mount_options_is_detected(self):
        proc = FakeProc(self.base / "p", proc_options="rw,nosuid,hidepid=2")

        self.assertIn("hidepid", self.problem(proc))

    def test_hidepid_off_is_complete(self):
        for options in ("rw,hidepid=0", "rw,hidepid=off"):
            with self.subTest(options=options):
                proc = FakeProc(self.base / options.replace(",", "_"), super_options=options)

                self.assertIsNone(self.problem(proc))

    def test_gid_members_see_every_task(self):
        proc = FakeProc(self.base / "p", super_options="rw,hidepid=invisible,gid=27")

        self.assertIsNone(self.problem(proc, groups=(1000, 27)))
        self.assertIn("hidepid", self.problem(proc, groups=(1000,)))

    def test_ptraceable_ignores_gid_membership(self):
        for mode in ("ptraceable", "4"):
            with self.subTest(mode=mode):
                proc = FakeProc(self.base / mode, super_options=f"rw,hidepid={mode},gid=27")

                self.assertIn("hidepid", self.problem(proc, groups=(1000, 27)))

    def test_noaccess_honours_gid_membership(self):
        for mode in ("noaccess", "1"):
            with self.subTest(mode=mode):
                proc = FakeProc(self.base / mode, super_options=f"rw,hidepid={mode},gid=27")

                self.assertIsNone(self.problem(proc, groups=(1000, 27)))

    def test_proc_path_with_space_is_found(self):
        proc = FakeProc(self.base / "with space" / "proc", super_options="rw,hidepid=2")

        self.assertIn("hidepid=2", self.problem(proc))

    def test_hidepid_makes_health_check_fail_closed(self):
        proc = FakeProc(self.base / "p", super_options="rw,hidepid=2")
        proc.task(1234, "nv_open_q", "D")  # hidden from a real unprivileged scan

        with patch.object(runner.os, "geteuid", return_value=1000):
            problems = proc.health()["problems"]

        self.assertEqual(len(problems), 1)
        self.assertIn("hidepid=2", problems[0])

    def test_missing_proc_mount_or_mountinfo_fails_closed(self):
        proc = FakeProc(self.base / "p")
        proc.mountinfo.write_text("25 1 0:23 / /sys rw - sysfs sysfs rw\n")
        with self.assertRaisesRegex(runner.HostHealthError, "is not a proc mount"):
            self.problem(proc)

        proc.mountinfo.unlink()
        with self.assertRaisesRegex(runner.HostHealthError, "cannot read"):
            self.problem(proc)


class BdfLockTests(Patching):
    def setUp(self):
        self.locks = self.tempdir() / "locks"

    def acquire(self, bdfs):
        fds = runner.acquire_bdf_locks(bdfs, self.locks)
        self.addCleanup(lambda: [os.close(fd) for fd in fds])
        return fds

    def test_second_runner_for_same_gpu_is_refused(self):
        self.acquire(["0000:02:00.0"])

        # Sorted order takes 0000:01:00.0 first, then fails on 0000:02:00.0.
        with self.assertRaisesRegex(RuntimeError, "already using 0000:02:00.0"):
            runner.acquire_bdf_locks(["0000:02:00.0", "0000:01:00.0"], self.locks)

        # The refused attempt released the lock it had already taken.
        self.acquire(["0000:01:00.0"])

    def test_lock_is_writable_for_nfs(self):
        (fd,) = self.acquire(["0000:01:00.0"])

        self.assertEqual(fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE, os.O_RDWR)

    def test_read_only_lock_file_from_root_run_still_locks(self):
        self.locks.mkdir(parents=True, exist_ok=True)
        path = self.locks / "0000:01:00.0.lock"
        path.touch()
        path.chmod(0o444)
        if os.access(path, os.W_OK):
            self.skipTest("running with privileges that ignore file permissions")

        # flock is mocked: NFS (a possible TMPDIR) refuses LOCK_EX on a read-only descriptor.
        flock = self.start_patch(patch.object(runner.fcntl, "flock"))

        (fd,) = self.acquire(["0000:01:00.0"])

        self.assertEqual(fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE, os.O_RDONLY)
        flock.assert_called_once_with(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_flock_error_is_a_clear_refusal(self):
        self.start_patch(patch.object(runner.fcntl, "flock", side_effect=OSError(37, "No locks available")))
        opened = []
        real_open = os.open
        self.start_patch(patch.object(runner.os, "open", side_effect=lambda *a: opened.append(real_open(*a)) or opened[-1]))

        with self.assertRaisesRegex(RuntimeError, "cannot lock .*0000:01:00.0.lock for 0000:01:00.0: .*No locks available"):
            runner.acquire_bdf_locks(["0000:01:00.0"], self.locks)

        # The descriptor it had opened was closed again.
        with self.assertRaises(OSError):
            os.fstat(opened[0])

    def test_other_gpus_are_independent(self):
        self.acquire(["0000:01:00.0"])
        self.acquire(["0000:02:00.0"])

    def test_unopenable_lock_is_a_clear_refusal(self):
        self.locks.parent.chmod(0o500)
        self.addCleanup(self.locks.parent.chmod, 0o700)
        if os.access(self.locks.parent, os.W_OK):
            self.skipTest("running with privileges that ignore directory permissions")

        with self.assertRaisesRegex(RuntimeError, "cannot open the lock for 0000:01:00.0"):
            runner.acquire_bdf_locks(["0000:01:00.0"], self.locks)

    def test_lock_is_released_with_its_descriptor(self):
        fds = runner.acquire_bdf_locks(["0000:01:00.0"], self.locks)
        for fd in fds:
            os.close(fd)

        self.acquire(["0000:01:00.0"])


class GuestArchiveTests(Patching):
    def setUp(self):
        self.base = self.tempdir()
        self.fs = self.base / "root"
        (self.fs / "bin").mkdir(parents=True)
        (self.fs / "init").write_text("#!/bin/sh\n")
        self.destination = self.base / "initramfs.cpio.gz"

    def test_archive_success(self):
        self.set_umask(0o022)
        runner.build_guest_archive(self.fs, self.destination)

        listing = subprocess.run(
            ["cpio", "-t", "--quiet"], input=gzip.decompress(self.destination.read_bytes()),
            capture_output=True, check=True, timeout=30,
        ).stdout.decode().split()
        self.assertIn("init", listing)
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o644)
        self.assertEqual(sorted(p.name for p in self.base.iterdir()), ["initramfs.cpio.gz", "root"])

    def test_archive_mode_follows_umask_and_existing_file(self):
        self.set_umask(0o077)
        runner.build_guest_archive(self.fs, self.destination)
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o600)

        # A rebuild keeps the mode of the archive it replaces, as a redirect would.
        self.destination.chmod(0o640)
        runner.build_guest_archive(self.fs, self.destination)
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o640)

    def test_rebuild_writes_into_the_existing_file(self):
        """Like the shell redirect, a rebuild keeps the inode, so its group and ACL stay."""
        runner.build_guest_archive(self.fs, self.destination)
        inode = self.destination.stat().st_ino

        (self.fs / "extra").write_text("x\n")
        runner.build_guest_archive(self.fs, self.destination)

        self.assertEqual(self.destination.stat().st_ino, inode)
        self.assertIn(b"extra", gzip.decompress(self.destination.read_bytes()))

    def test_archive_path_with_space(self):
        target = self.base / "dir with space"
        target.mkdir()

        runner.build_guest_archive(self.fs, target / "initramfs.cpio.gz")

        self.assertGreater((target / "initramfs.cpio.gz").stat().st_size, 0)

    def test_each_failing_producer_keeps_previous_archive(self):
        real_run = subprocess.run
        for failing in ("find", "cpio", "gzip"):
            with self.subTest(failing=failing):
                self.destination.write_bytes(b"previous archive")

                def fake_run(args, **kwargs):
                    if args[0] == failing:
                        # Like the real API: a non-zero exit raises only with check=True.
                        result = subprocess.CompletedProcess(args, 1)
                        if kwargs.get("check"):
                            result.check_returncode()
                        return result
                    return real_run(args, **kwargs)

                with patch.object(runner.subprocess, "run", side_effect=fake_run):
                    with self.assertRaises(subprocess.CalledProcessError):
                        runner.build_guest_archive(self.fs, self.destination)

                self.assertEqual(self.destination.read_bytes(), b"previous archive")
                self.assertEqual(list(self.base.glob(".initramfs-*")), [])

    def test_empty_archive_is_refused(self):
        def fake_run(args, **kwargs):
            return subprocess.CompletedProcess(args, 0)

        with patch.object(runner.subprocess, "run", side_effect=fake_run):
            with self.assertRaisesRegex(RuntimeError, "empty initramfs"):
                runner.build_guest_archive(self.fs, self.destination)

        self.assertFalse(self.destination.exists())


class KernelImageTests(Patching):
    def setUp(self):
        self.base = self.tempdir()
        self.destination = self.base / "vm" / "vmlinuz"

    def publish(self, stdout=b"kernel image", fail=False):
        def fake_run(args, **kwargs):
            self.assertEqual(args, ["sudo", "-n", "cat", str(self.base / "boot/vmlinuz-test-kernel")])
            # Like a real cat that fails part-way: output first, then a non-zero exit that
            # raises only with check=True.
            kwargs["stdout"].write(stdout)
            result = subprocess.CompletedProcess(args, 1 if fail else 0)
            if kwargs.get("check"):
                result.check_returncode()
            return result

        with patch.object(runner.subprocess, "run", side_effect=fake_run):
            runner.publish_kernel_image("test-kernel", self.destination, boot_root=self.base / "boot")

    def test_kernel_image_is_published(self):
        self.set_umask(0o022)
        self.publish()

        self.assertEqual(self.destination.read_bytes(), b"kernel image")
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o644)
        self.assertEqual(list(self.destination.parent.glob(".vmlinuz-*")), [])

    def test_kernel_image_mode_follows_umask(self):
        self.set_umask(0o077)
        self.publish()

        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o600)

    def test_failed_copy_leaves_no_cached_image(self):
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish(stdout=b"partial", fail=True)

        self.assertFalse(self.destination.exists())
        self.assertEqual(list(self.destination.parent.glob(".vmlinuz-*")), [])

    def test_failed_copy_keeps_the_previous_image(self):
        self.destination.parent.mkdir()
        self.destination.write_bytes(b"previous image")

        with self.assertRaises(subprocess.CalledProcessError):
            self.publish(stdout=b"partial", fail=True)

        self.assertEqual(self.destination.read_bytes(), b"previous image")

    def test_empty_copy_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, "empty kernel image"):
            self.publish(stdout=b"")

        self.assertFalse(self.destination.exists())


class KernelSnapshotTests(Patching):
    def setUp(self):
        self.base = self.tempdir()
        self.shared = self.base / "vm" / "vmlinuz"
        self.shared.parent.mkdir()
        self.copy = self.base / "run" / "vmlinuz"
        self.copy.parent.mkdir()

    def test_later_rewrite_of_the_shared_image_does_not_change_the_copy(self):
        self.shared.write_bytes(b"kernel A")

        runner.snapshot_kernel_image(self.shared, self.copy)
        self.shared.write_bytes(b"kernel B")  # e.g. build_initramfs.sh, after preparation

        self.assertEqual(self.copy.read_bytes(), b"kernel A")
        self.assertEqual(list(self.copy.parent.glob(".vmlinuz-*")), [])

    def test_empty_shared_image_is_refused(self):
        self.shared.write_bytes(b"")

        with self.assertRaisesRegex(RuntimeError, "empty kernel image"):
            runner.snapshot_kernel_image(self.shared, self.copy)

        self.assertFalse(self.copy.exists())
        self.assertEqual(list(self.copy.parent.glob(".vmlinuz-*")), [])


class VfioDeviceArgTests(unittest.TestCase):
    def test_standard_domain_uses_host(self):
        self.assertEqual(
            runner.build_vfio_device_arg("0000:b3:00.0", "rp0"), "vfio-pci,host=0000:b3:00.0,bus=rp0"
        )

    def test_extended_domain_uses_sysfs_path(self):
        """QEMU's host= parser refuses a domain above 0xffff."""
        self.assertEqual(
            runner.build_vfio_device_arg("10000:e1:00.0", "rp0", rombar_off=True),
            "vfio-pci,sysfsdev=/sys/bus/pci/devices/10000:e1:00.0,bus=rp0,rombar=0",
        )


class KernelCacheTests(Patching):
    """build_initramfs() reuses target/vm/vmlinuz only when it is a non-empty file."""

    def setUp(self):
        base = self.tempdir()
        self.vmlinuz = base / "vm" / "vmlinuz"
        self.out_dir = base / "out"
        self.out_dir.mkdir()
        self.start_patch(patch.object(runner, "VMLINUZ", self.vmlinuz))
        self.start_patch(patch.object(runner, "stage_busybox"))
        self.start_patch(patch.object(runner.shutil, "copy2"))
        self.start_patch(patch.object(runner, "resolve_host_kmod_kind", return_value=("builtin", None)))
        self.start_patch(patch.object(runner, "build_guest_archive"))
        self.publish = self.start_patch(patch.object(runner, "publish_kernel_image"))

    def build(self):
        runner.build_initramfs("true", "", "rust", self.out_dir, self.out_dir / "initramfs.cpio.gz")

    def test_missing_image_is_published(self):
        self.build()

        self.publish.assert_called_once()

    def test_empty_cached_image_is_replaced(self):
        self.vmlinuz.parent.mkdir()
        self.vmlinuz.write_bytes(b"")

        self.build()

        self.publish.assert_called_once()

    def test_non_empty_cached_image_is_reused(self):
        self.vmlinuz.parent.mkdir()
        self.vmlinuz.write_bytes(b"kernel image")

        self.build()

        self.publish.assert_not_called()


if __name__ == "__main__":
    unittest.main()
