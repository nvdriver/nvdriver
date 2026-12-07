"""Exercise VFIO target checks without opening or binding a GPU."""

from contextlib import ExitStack, redirect_stderr, redirect_stdout
import fcntl
from io import StringIO
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
import run_vfio_guest


class VfioPreflightTests(unittest.TestCase):
    bdf = "0000:b3:00.0"

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "devices"
        self.device = self.root / self.bdf
        self.members = self.device / "iommu_group/devices"
        (self.members / self.bdf).mkdir(parents=True)
        (self.device / "vendor").write_text("0x10de\n")
        (self.device / "class").write_text("0x030200\n")
        patcher = patch.object(run_vfio_guest, "PCI_DEVICES", self.root)
        self.addCleanup(patcher.stop)
        patcher.start()

    def bind_fixture(self, driver):
        target = self.root / driver
        target.mkdir()
        (self.device / "driver").symlink_to(target)

    def test_no_rebind_refuses_stock_driver(self):
        self.bind_fixture("nvidia")
        with self.assertRaisesRegex(RuntimeError, "--no-rebind requires vfio-pci"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=True)

    def test_no_rebind_accepts_already_bound_vfio_device(self):
        self.bind_fixture("vfio-pci")
        self.assertEqual(run_vfio_guest.validate_device(self.bdf, no_rebind=True), "vfio-pci")

    def test_unrelated_iommu_member_is_refused_even_if_bound_to_vfio(self):
        self.bind_fixture("vfio-pci")
        (self.members / "0000:b3:01.0").mkdir()
        with self.assertRaisesRegex(RuntimeError, "IOMMU group is not isolated"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=True)

    def test_same_slot_sibling_must_also_be_bound_for_no_rebind(self):
        self.bind_fixture("vfio-pci")
        sibling = "0000:b3:00.1"
        (self.members / sibling).mkdir()
        (self.root / sibling).mkdir()
        with self.assertRaisesRegex(RuntimeError, "--no-rebind requires vfio-pci"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=True)
        (self.root / sibling / "driver").symlink_to(self.root / "vfio-pci")
        self.assertEqual(run_vfio_guest.validate_device(self.bdf, no_rebind=True), "vfio-pci")

    def test_non_nvidia_endpoint_is_refused(self):
        (self.device / "vendor").write_text("0x1af4\n")
        with self.assertRaisesRegex(RuntimeError, "not an NVIDIA display or 3D controller"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=False)

    def test_busy_second_gpu_prevents_any_unbind(self):
        self.bind_fixture("nvidia")
        second_bdf = "0000:b4:00.0"
        second = self.root / second_bdf
        (second / "iommu_group/devices" / second_bdf).mkdir(parents=True)
        (second / "vendor").write_text("0x10de\n")
        (second / "class").write_text("0x030200\n")
        (second / "driver").symlink_to(self.root / "nvidia")

        def check_client(bdf):
            if bdf == second_bdf:
                raise RuntimeError("GPU is in use")

        with (
            patch.object(run_vfio_guest, "check_no_active_gpu_clients", side_effect=check_client),
            patch.object(run_vfio_guest, "write_sysfs") as write,
        ):
            with self.assertRaisesRegex(RuntimeError, "GPU is in use"):
                run_vfio_guest.ensure_vfio_bound([self.bdf, second_bdf])
            write.assert_not_called()

    def test_missing_vfio_driver_is_reported_before_unbind(self):
        self.bind_fixture("nvidia")
        with (
            patch.object(run_vfio_guest, "write_sysfs") as write,
            patch.object(run_vfio_guest.subprocess, "run") as run,
        ):
            with self.assertRaisesRegex(RuntimeError, "VFIO PCI driver is unavailable"):
                run_vfio_guest.ensure_vfio_bound([self.bdf], force_unbind=True)
            run.assert_called_once()
            write.assert_not_called()

    def test_denied_bind_command_is_detected_before_any_pci_write(self):
        self.bind_fixture("nvidia")
        drivers = self.root.parent / "drivers"
        bind = drivers / "vfio-pci/bind"
        bind.parent.mkdir(parents=True)
        bind.touch()

        def sudo(command, *, input, **_kwargs):
            self.assertEqual(command[:3], ["sudo", "-n", "tee"])
            self.assertEqual(input, "")
            if command[-1] == str(bind):
                raise subprocess.CalledProcessError(1, command)

        with patch.object(run_vfio_guest.subprocess, "run", side_effect=sudo) as runner:
            with self.assertRaises(subprocess.CalledProcessError):
                run_vfio_guest.ensure_vfio_bound([self.bdf], force_unbind=True)
        self.assertEqual([call.args[0][-1] for call in runner.call_args_list],
                         [str(drivers / "nvidia/unbind"), str(self.device / "driver_override"), str(bind)])

    def test_rechecks_stock_gpu_clients_before_the_unbind(self):
        self.bind_fixture("nvidia")
        drivers = self.root.parent / "drivers"
        bind = drivers / "vfio-pci/bind"
        bind.parent.mkdir(parents=True)
        bind.touch()
        with (
            patch.object(run_vfio_guest, "check_no_active_gpu_clients",
                         side_effect=[None, RuntimeError("GPU became busy")]) as holders,
            patch.object(run_vfio_guest, "write_sysfs") as write,
        ):
            with self.assertRaisesRegex(RuntimeError, "GPU became busy"):
                run_vfio_guest.ensure_vfio_bound([self.bdf])
        self.assertEqual(holders.call_count, 2)
        self.assertEqual([call.args[1] for call in write.call_args_list], [None, None, None])


class VfioGuestTests(unittest.TestCase):
    def test_workload_deadline_reserves_boot_and_shutdown_time(self):
        self.assertEqual(run_vfio_guest.workload_timeout(125, None), 90)
        self.assertEqual(run_vfio_guest.workload_timeout(125, 60), 60)
        for host, guest in [(35, None), (125, 91), (125, 0)]:
            with self.subTest(host=host, guest=guest), self.assertRaises(ValueError):
                run_vfio_guest.workload_timeout(host, guest)

    def test_missing_or_duplicate_completion_is_incomplete(self):
        for log in ["not NV_RS_VFIO_RUN_END rc=0", "NV_RS_VFIO_RUN_END rc=",
                    "NV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RUN_END rc=0"]:
            with self.subTest(log=log):
                self.assertIsNone(run_vfio_guest.guest_result(log)[0])

    def test_requires_unload_marker_on_its_own_line(self):
        self.assertFalse(run_vfio_guest.guest_result("output NV_RS_VFIO_RMMOD_OK")[1])
        log = 'NV_RS_VFIO_RUN_START\n{"passed": true}\nNV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RMMOD_OK\n'
        self.assertEqual(run_vfio_guest.guest_result(log), (0, True, {"passed": True}))

    def test_requires_ordered_vfio_run_and_unload_markers(self):
        for log in [
            "NV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RMMOD_OK\n",
            "NV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RUN_START\nNV_RS_VFIO_RMMOD_OK\n",
            "NV_RS_VFIO_RUN_START\nNV_RS_VFIO_RMMOD_OK\nNV_RS_VFIO_RUN_END rc=0\n",
            "NV_RS_VFIO_RUN_START\nNV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RMMOD_OK\nNV_RS_VFIO_RMMOD_FAIL\n",
        ]:
            with self.subTest(log=log):
                status, unload, _ = run_vfio_guest.guest_result(log)
                self.assertFalse(status == 0 and unload)

    def test_suite_result_must_come_from_workload_and_preserves_failures(self):
        start = "NV_RS_VFIO_RUN_START\n"
        end = "NV_RS_VFIO_RUN_END rc=0\nNV_RS_VFIO_RMMOD_OK\n"
        good = '{"passed": true}\n'
        self.assertIsNone(run_vfio_guest.guest_result(start + end + good)[2])
        self.assertEqual(run_vfio_guest.guest_result(start + '{"passed": false}\n' + good + end),
                         (0, True, {"passed": False}))
        self.assertEqual(run_vfio_guest.guest_result(start + '{"\\u0070assed": false}\n' + good + end),
                         (0, True, {"passed": False}))
        self.assertEqual(run_vfio_guest.guest_result(start + '{"\\u0070assed":}\n' + good + end),
                         (None, True, None))
        self.assertEqual(run_vfio_guest.guest_result(start + good + '{"passed": true, "codec": "hevc"}\n' + end),
                         (0, True, {"passed": True, "codec": "hevc"}))

    def test_qemu_failure_replaces_a_stale_success_report(self):
        for launcher_result, expected_timeout, expected_error in (
            (FileNotFoundError("synthetic missing launcher"), False, "synthetic missing launcher"),
            (subprocess.CompletedProcess([], -9, "", ""), True, None),
        ):
            with self.subTest(launcher_result=launcher_result):
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    (root / "taint").write_text("0\n")
                    (root / "kvm").touch()
                    (root / "reports").mkdir()
                    report = root / "reports/vfio-guest-0000_b3_00_0-rust.json"
                    report.write_text('{"passed": true}')
                    paths = {"/proc/sys/kernel/tainted": root / "taint", "/dev/kvm": root / "kvm"}
                    with (
                        patch.object(sys, "argv", ["run_vfio_guest.py", "--no-rebind"]),
                        patch.object(run_vfio_guest, "ROOT", root),
                        patch.object(run_vfio_guest, "OUT", root / "target"),
                        patch.object(run_vfio_guest, "Path", side_effect=paths.__getitem__),
                        patch.object(run_vfio_guest, "validate_device", return_value="vfio-pci"),
                        patch.object(run_vfio_guest, "build_initramfs"),
                        patch.object(run_vfio_guest.shutil, "which", return_value="/fixture/qemu"),
                        patch.object(run_vfio_guest.subprocess, "check_output", return_value=""),
                        patch.object(run_vfio_guest.subprocess, "run", side_effect=[
                            subprocess.CompletedProcess([], 0), launcher_result,
                        ]),
                        redirect_stdout(StringIO()),
                    ):
                        self.assertEqual(run_vfio_guest.main(), 1)
                    current = json.loads(report.read_text())
                    self.assertIs(current["passed"], False)
                    self.assertIs(current["timed_out"], expected_timeout)
                    self.assertEqual(current["qemu_launch_error"], expected_error)

    def test_preflight_and_busy_retries_preserve_results_and_owned_preparation_clears_them(self):
        for state in ("tainted", "locked", "preparation_failure"):
            with self.subTest(state=state), tempfile.TemporaryDirectory() as directory, ExitStack() as active:
                root = Path(directory)
                (root / "taint").write_text("128" if state == "tainted" else "0")
                (root / "kvm").touch()
                (root / "reports").mkdir()
                report = root / "reports/vfio-guest-0000_b3_00_0-rust.json"
                report.write_text('{"passed": true}')
                log = report.with_suffix(".log")
                log.write_text("previous successful run")
                if state == "locked":
                    lock = root / "target/0000_b3_00_0-rust/.run.lock"
                    lock.parent.mkdir(parents=True)
                    owner = active.enter_context(lock.open("a"))
                    fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
                paths = {"/proc/sys/kernel/tainted": root / "taint", "/dev/kvm": root / "kvm"}
                with (
                    patch.object(sys, "argv", ["run_vfio_guest.py", "--no-rebind"]),
                    patch.object(run_vfio_guest, "ROOT", root),
                    patch.object(run_vfio_guest, "OUT", root / "target"),
                    patch.object(run_vfio_guest, "Path", side_effect=paths.__getitem__),
                    patch.object(run_vfio_guest, "validate_device", return_value="vfio-pci"),
                    patch.object(run_vfio_guest, "build_initramfs", side_effect=RuntimeError("fixture")) as build,
                    patch.object(run_vfio_guest.shutil, "which", return_value="/fixture/qemu"),
                    patch.object(run_vfio_guest.subprocess, "check_output", return_value=""),
                    patch.object(run_vfio_guest.subprocess, "run"),
                    redirect_stdout(StringIO()),
                    redirect_stderr(StringIO()),
                ):
                    self.assertEqual(run_vfio_guest.main(), 1)
                if state != "preparation_failure":
                    build.assert_not_called()
                    self.assertEqual(report.read_text(), '{"passed": true}')
                    self.assertEqual(log.read_text(), "previous successful run")
                else:
                    self.assertFalse(report.exists())
                    self.assertFalse(log.exists())

    def test_guest_timeout_falls_back_to_old_busybox_syntax(self):
        stanza = run_vfio_guest.workload_script("exit 7", 12)
        with tempfile.TemporaryDirectory() as dirname:
            root = Path(dirname)
            for name, script in {
                "timeout": 'exit 125',
                "busybox": ('case "$1" in setsid) shift; exec "$@" ;; kill) exit 0 ;; esac\n'
                            'test "$1/$2/$3/$4" = "timeout/-s/KILL/12" || exit 98\nshift 4\nexec "$@"'),
            }.items():
                path = root / name
                path.write_text(f'#!/bin/sh\n{script}\n')
                path.chmod(0o755)
            stanza = stanza.replace("/usr/bin/timeout", str(root / "timeout"))
            stanza = stanza.replace("/bin/busybox", str(root / "busybox"))
            result = subprocess.run(["sh", "-c", stanza], timeout=5)
            self.assertEqual(result.returncode, 7)

    @unittest.skipUnless(Path("/bin/busybox").is_file() and Path("/usr/bin/timeout").is_file(),
                         "GNU timeout and BusyBox fixtures are required")
    def test_gnu_timeout_cleans_up_background_work_and_preserves_the_status(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for command, status in (
                ("(sleep 2; touch marker) & exit 7", 7),
                ("(trap '' TERM; sleep 2; touch marker) & wait", 124),
            ):
                with self.subTest(status=status):
                    stanza = run_vfio_guest.workload_script(command, 1)
                    result = subprocess.run(["sh", "-c", stanza], cwd=root, timeout=5, capture_output=True)
                    self.assertEqual(result.returncode, status, result.stderr)
                    subprocess.run(["sleep", "2"], check=True, timeout=3)
                    self.assertFalse((root / "marker").exists())

    @unittest.skipUnless(Path("/bin/busybox").is_file(), "BusyBox fixture is unavailable")
    def test_busybox_deadline_ends_background_work(self):
        with tempfile.TemporaryDirectory() as dirname:
            root = Path(dirname)
            stanza = run_vfio_guest.workload_script(
                '(sleep 2; touch marker) & wait', 1,
            ).replace("/usr/bin/timeout", str(root / "missing-timeout"))
            result = subprocess.run(["sh", "-c", stanza], cwd=root, timeout=6, capture_output=True)
            self.assertNotEqual(result.returncode, 0, result.stderr)
            subprocess.run(["sleep", "1.1"], check=True, timeout=3)
            self.assertFalse((root / "marker").exists())

    def test_denied_qemu_deadline_stops_before_rebinding(self):
        with tempfile.TemporaryDirectory() as dirname:
            root = Path(dirname)
            (root / "taint").write_text("0\n")
            (root / "kvm").touch()
            paths = {"/proc/sys/kernel/tainted": root / "taint", "/dev/kvm": root / "kvm"}
            with (
                patch.object(sys, "argv", ["run_vfio_guest.py"]),
                patch.object(run_vfio_guest, "ROOT", root),
                patch.object(run_vfio_guest, "OUT", root / "target"),
                patch.object(run_vfio_guest, "Path", side_effect=paths.__getitem__),
                patch.object(run_vfio_guest, "validate_device", return_value="nvidia_rs"),
                patch.object(run_vfio_guest, "build_initramfs"),
                patch.object(run_vfio_guest, "ensure_vfio_bound") as rebind,
                patch.object(run_vfio_guest.shutil, "which", return_value="/fixture/qemu"),
                patch.object(run_vfio_guest.subprocess, "check_output", return_value=""),
                patch.object(run_vfio_guest.subprocess, "run", side_effect=[
                    subprocess.CompletedProcess([], 0),
                    subprocess.CalledProcessError(1, ["sudo", "-n", "-l"]),
                ]) as launcher,
                redirect_stderr(StringIO()),
            ):
                self.assertEqual(run_vfio_guest.main(), 1)
            self.assertEqual(launcher.call_args.args[0][:4], ["sudo", "-n", "-l", "--"])
            rebind.assert_not_called()

    def test_stages_busybox_loader_before_mounting_host_usr(self):
        with tempfile.TemporaryDirectory() as dirname:
            root = Path(dirname)
            fs = root / "guest"
            (fs / "bin").mkdir(parents=True)
            (fs / "lib64").symlink_to("usr/lib64")
            binary = root / "busybox"
            binary.write_bytes(b"busybox")
            host_lib = root / "host" / "lib64" / "ld-linux.so"
            host_lib.parent.mkdir(parents=True)
            host_lib.write_bytes(b"loader")
            (fs / host_lib.parent.relative_to("/")).parent.mkdir(parents=True)
            (fs / host_lib.parent.relative_to("/")).symlink_to(fs / "usr/lib64")
            deps = subprocess.CompletedProcess([], 0, f"    {host_lib} (0x1234)\n", "")
            with patch.object(run_vfio_guest.subprocess, "run", return_value=deps), \
                 patch.object(run_vfio_guest.shutil, "copy2") as copy:
                run_vfio_guest.stage_busybox(fs, binary)
            copy.assert_any_call(host_lib, fs / "usr/lib64/ld-linux.so")
            self.assertTrue((fs / "usr/lib64").is_dir())


if __name__ == "__main__":
    unittest.main()
