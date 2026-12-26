"""Test archive publication with synthetic input files and archive writers."""

import fcntl
import gzip
import hashlib
import json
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

SCRIPT = Path(__file__).resolve().parents[2] / "tools/vm/build_initramfs.sh"
SUBPROCESS_TIMEOUT = 30
TERM_GRACE = 5


def run(argv, *, input=None, timeout=SUBPROCESS_TIMEOUT, check=False, capture_output=False, **kwargs):
    """subprocess.run in a new process group; a timeout or an interrupt stops the whole group, not only its leader."""
    if input is not None:
        kwargs["stdin"] = subprocess.PIPE
    if capture_output:
        kwargs["stdout"] = kwargs["stderr"] = subprocess.PIPE
    proc = subprocess.Popen(argv, start_new_session=True, **kwargs)
    try:
        out, err = proc.communicate(input, timeout=timeout)
    except BaseException:
        stop_group(proc)
        raise
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                stream.close()
    result = subprocess.CompletedProcess(argv, proc.returncode, out, err)
    if check:
        result.check_returncode()
    return result


def _wait_leader_without_reap(pid, timeout):
    """Wait for exit or timeout; return false if the leader is no longer our child."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None:
                return True
        except ChildProcessError:
            return False
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return True
        time.sleep(min(0.02, remaining))


def stop_group(proc):
    """TERM first so the build script's EXIT trap can clean up, then KILL before reaping the leader."""
    # A wait interrupted after waitpid may have reaped the leader before updating returncode.
    if proc.returncode is not None or not _wait_leader_without_reap(proc.pid, 0):
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        pass
    else:
        if _wait_leader_without_reap(proc.pid, TERM_GRACE):
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
    try:
        proc.wait(timeout=TERM_GRACE)
    except subprocess.TimeoutExpired:
        pass


class ArchiveBuildTests(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = Path(workspace.name)
        self.script = self.root / "tools/vm/build_initramfs.sh"
        self.script.parent.mkdir(parents=True)
        shutil.copyfile(SCRIPT, self.script)
        shutil.copyfile(SCRIPT.with_name("guest_poweroff.sh"), self.script.with_name("guest_poweroff.sh"))

        # All inputs are regular files. Supplying a console fixture and an
        # explicit kernel image keeps privileged helpers out of this test.
        for name in ("busybox", "kernel", "target/vm/root/dev/console",
                     "target/vm-module/nv_rs_edu_test.ko", "target/vm-module/rmapi_user_test"):
            artifact = self.root / name
            artifact.parent.mkdir(parents=True, exist_ok=True)
            artifact.write_text("synthetic fixture\n", encoding="utf-8")

        self.module = self.root / "target/vm-module/nv_rs_edu_test.ko"
        self.report = self.root / "reports/vm-rust-object-validation.json"
        self.report.parent.mkdir()
        self.verify_fixture()
        self.output = self.root / "target/vm/initramfs.cpio.gz"
        self.kernel_output = self.output.with_name("edu-vmlinuz")
        self.shared_kernel = self.output.with_name("vmlinuz")
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        self.stub("sudo", 'echo "unexpected sudo invocation" >&2\nexit 99')

    def stub(self, name, body):
        command = self.bin_dir / name
        command.write_text("#!/bin/sh\n" + body + "\n", encoding="utf-8")
        command.chmod(0o755)

    def build(self, kernel=None, **overrides):
        env = dict(os.environ, BUSYBOX=str(self.root / "busybox"), KERNEL_UNAME="",
                   NV_RS_VMLINUZ=str(kernel or self.root / "kernel"), PATH=f"{self.bin_dir}:/usr/bin:/bin")
        env.update(overrides)
        result = run(["/bin/sh", str(self.script)], env=env,
                     capture_output=True, text=True, check=False,
                     timeout=SUBPROCESS_TIMEOUT)
        self.assertNotIn("unexpected sudo invocation", result.stderr)
        self.assertFalse(list(self.output.parent.glob(".initramfs.*")))
        return result

    def verify_fixture(self, passed=True):
        digest = hashlib.sha256(self.module.read_bytes()).hexdigest()
        self.report.write_text(json.dumps({"passed": passed, "module_sha256": digest}))

    def _assert_pid_stopped(self, child):
        for _ in range(100):
            try:  # a killed orphan may stay a zombie until it is reaped: that is stopped too
                if Path(f"/proc/{child}/stat").read_text().rsplit(")", 1)[1].split()[0] == "Z":
                    return
            except (FileNotFoundError, ProcessLookupError):
                return
            time.sleep(0.05)
        self.fail("the child of the timed-out shell is still running")

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_a_timeout_also_stops_the_grandchildren(self):
        pid_file = self.root / "child.pid"
        with self.assertRaises(subprocess.TimeoutExpired):
            run(["/bin/sh", "-c", f"sleep 60 & echo $! > '{pid_file}'; wait"], timeout=2)
        self._assert_pid_stopped(int(pid_file.read_text()))

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_a_timeout_escalates_to_sigkill_when_sigterm_is_ignored(self):
        pid_file = self.root / "ignored_child.pid"
        with mock.patch(f"{__name__}.TERM_GRACE", 0.2), self.assertRaises(subprocess.TimeoutExpired):
            run(
                ["/bin/sh", "-c", f"trap '' TERM; sleep 60 & echo $! > '{pid_file}'; wait"],
                timeout=2,
            )
        self._assert_pid_stopped(int(pid_file.read_text()))

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_a_timeout_kills_term_ignoring_descendant_after_leader_exits(self):
        pid_file = self.root / "descendant.pid"
        with mock.patch(f"{__name__}.TERM_GRACE", 0.5), self.assertRaises(subprocess.TimeoutExpired):
            run(
                ["/bin/sh", "-c", f"(trap '' TERM; exec sleep 60) & echo $! > '{pid_file}'; wait"],
                timeout=2,
            )
        self._assert_pid_stopped(int(pid_file.read_text()))

    @unittest.skipUnless(os.path.isdir("/proc"), "reads /proc")
    def test_a_timeout_kills_pipe_holding_child_after_leader_already_exited(self):
        pid_file = self.root / "pipe_child.pid"
        with mock.patch(f"{__name__}.TERM_GRACE", 0.5), self.assertRaises(subprocess.TimeoutExpired):
            run(
                ["/bin/sh", "-c", f"(trap '' TERM; exec sleep 60) & echo $! > '{pid_file}'"],
                capture_output=True,
                timeout=1,
            )
        self._assert_pid_stopped(int(pid_file.read_text()))

    def test_stop_group_never_signals_after_reap_and_bounds_waits(self):
        already_reaped = mock.Mock()
        already_reaped.pid = 4141
        already_reaped.returncode = 0
        with mock.patch("os.killpg") as killpg:
            stop_group(already_reaped)
        killpg.assert_not_called()
        already_reaped.wait.assert_not_called()

        events = []
        proc = mock.Mock()
        proc.pid = 4242
        proc.returncode = None

        def record_wait(*, timeout):
            events.append(("wait", timeout))
            raise subprocess.TimeoutExpired(["stuck"], timeout)

        proc.wait.side_effect = record_wait
        with (
            mock.patch("os.killpg", side_effect=lambda pgid, sig: events.append(("killpg", pgid, sig))),
            mock.patch("os.waitid", side_effect=lambda *_a: (events.append(("waitid",)), object())[1]),
        ):
            stop_group(proc)
        self.assertEqual(
            events,
            [
                ("waitid",),
                ("killpg", 4242, signal.SIGTERM),
                ("waitid",),
                ("killpg", 4242, signal.SIGKILL),
                ("wait", TERM_GRACE),
            ],
        )

    def test_stop_group_does_not_signal_after_waitid_reports_no_child(self):
        proc = mock.Mock(pid=4242, returncode=None)
        for wait_results, expected in (
            ([ChildProcessError], []),
            ([None, ChildProcessError], [mock.call(proc.pid, signal.SIGTERM)]),
        ):
            with mock.patch("os.waitid", side_effect=wait_results), mock.patch("os.killpg") as killpg:
                stop_group(proc)
            self.assertEqual(killpg.call_args_list, expected)

    def test_unverified_module_preserves_previous_archive(self):
        self.stub("cpio", 'cat >/dev/null\nprintf "new archive"')
        self.output.write_bytes(b"previous archive")
        for case in ("missing", "invalid", "failed", "replaced"):
            with self.subTest(case=case):
                self.verify_fixture(passed=case != "failed")
                if case == "missing":
                    self.report.unlink()
                elif case == "invalid":
                    self.report.write_text("{")
                elif case == "replaced":
                    self.module.write_bytes(b"new build")
                result = self.build()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("guest", result.stderr)
                self.assertEqual(self.output.read_bytes(), b"previous archive")

    def test_publication_failure_preserves_previous_kernels_and_archive(self):
        for writer in ("cpio", "gzip", "ln"):
            with self.subTest(writer=writer):
                self.kernel_output.write_bytes(b"previous kernel")
                self.shared_kernel.write_bytes(b"running kernel")
                self.output.write_bytes(b"previous archive")
                self.stub("cpio", 'cat >/dev/null\nprintf "new archive"')
                self.stub(writer, 'printf "partial output"\nexit 1')
                result = self.build()
                (self.bin_dir / writer).unlink()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.output.read_bytes(), b"previous archive")
                self.assertEqual(self.kernel_output.read_bytes(), b"previous kernel")
                self.assertEqual(self.shared_kernel.read_bytes(), b"running kernel")

    def test_missing_or_empty_kernel_preserves_previous_kernel_and_archive(self):
        self.stub("cpio", 'cat >/dev/null\nprintf "new archive"')
        (self.root / "empty").touch()
        for name in ("missing", "empty"):
            with self.subTest(kernel=name):
                self.kernel_output.write_bytes(b"previous kernel")
                self.shared_kernel.write_bytes(b"running kernel")
                self.output.write_bytes(b"previous archive")
                result = self.build(self.root / name)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.output.read_bytes(), b"previous archive")
                self.assertEqual(self.kernel_output.read_bytes(), b"previous kernel")
                self.assertEqual(self.shared_kernel.read_bytes(), b"running kernel")

    def test_interrupted_publication_rejects_launch_until_an_archive_is_committed(self):
        runner = self.script.with_name("run_guest.py")
        shutil.copyfile(SCRIPT.with_name("run_guest.py"), runner)
        self.stub("uname", "echo host-fixture")
        self.stub("cpio", "cat >/dev/null\ncat test.ko")
        self.stub("mv", 'if [ "${2##*/}" = "${STOP_BEFORE:-}" ]; then exit 73; fi\nexec /bin/mv "$@"')
        self.stub("qemu-system-x86_64", "exit 42")
        self.shared_kernel.write_bytes(b"host kernel")
        image = self.root / "kernel"

        def boot():
            result = run(
                [sys.executable, runner], capture_output=True, timeout=5,
                env={**os.environ, "PYTHONPATH": str(SCRIPT.parent), "PATH": str(self.bin_dir),
                     "NV_RS_VM_ACCEL": "tcg"},
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            return json.loads(result.stdout)

        for stop_before, retry in (("edu-initramfs.cpio.gz", False), ("initramfs.cpio.gz", True)):
            with self.subTest(stop_before=stop_before):
                image.write_bytes(b"kernel A")
                self.module.write_bytes(b"module A")
                self.verify_fixture()
                self.assertEqual(self.build(KERNEL_UNAME="release-A").returncode, 0)
                image.write_bytes(b"kernel B")
                self.module.write_bytes(b"module B")
                self.verify_fixture()
                self.assertEqual(self.build(KERNEL_UNAME="release-B", STOP_BEFORE=stop_before).returncode, 73)
                self.assertEqual(gzip.decompress(self.output.read_bytes()), b"module A")
                report = boot()
                self.assertIsNone(report["exit_code"], report["command"])
                self.assertEqual(report["inputs"], {})
                self.assertTrue(any("rebuild" in error.lower() for error in report["validation_errors"]))

                if retry:
                    self.assertEqual(self.build(KERNEL_UNAME="release-B").returncode, 0)
                    self.assertFalse(self.output.with_name(".edu-publishing").exists())
                    expected = self.kernel_output
                else:
                    # The legacy builder renames the shared kernel and then the conventional archive.
                    staged = self.root / "staged"
                    staged.write_bytes(b"kernel B")
                    staged.replace(self.shared_kernel)
                    staged.write_bytes(gzip.compress(b"module B"))
                    staged.replace(self.output)
                    expected = self.shared_kernel
                report = boot()
                self.assertEqual(report["exit_code"], 42)
                self.assertEqual(report["command"][report["command"].index("-kernel") + 1], str(expected))
                self.assertEqual(expected.read_bytes(), b"kernel B")
                self.assertEqual(gzip.decompress(self.output.read_bytes()), b"module B")

    def test_published_kernel_can_be_the_input(self):
        self.stub("cpio", 'cat >/dev/null\nprintf "new archive"')
        for path in (self.shared_kernel, self.kernel_output):
            with self.subTest(path=path.name):
                path.write_bytes(b"reused kernel")
                result = self.build(path)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.kernel_output.read_bytes(), b"reused kernel")
                self.assertEqual(self.shared_kernel.read_bytes(), b"reused kernel")
                self.assertEqual(gzip.decompress(self.output.read_bytes()), b"new archive")

    def test_kernel_image_matches_the_selected_module_release(self):
        self.stub("uname", "echo nv-rs-host-fixture")
        self.stub("sudo", 'test "$1" = -n && test "$2" = cat || exit 99\nprintf %s "$3"')
        self.stub("cpio", 'cat >/dev/null\nprintf archive')
        for selected, expected in (("nv-rs-guest-fixture", b"/boot/vmlinuz-nv-rs-guest-fixture"),
                                   ("", b"/boot/vmlinuz-nv-rs-host-fixture")):
            with self.subTest(selected=selected):
                result = self.build(KERNEL_UNAME=selected, NV_RS_VMLINUZ="")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.shared_kernel.exists(), not selected)
                self.assertEqual(self.kernel_output.read_bytes(), expected)

    def test_switching_module_releases_preserves_the_shared_running_kernel(self):
        self.stub("uname", "echo nv-rs-host-fixture")
        self.stub("cpio", 'cat >/dev/null\nprintf archive')
        custom = self.root / "kernel"
        for release, kernel, shared in (("", b"running kernel", b"running kernel"),
                                        ("nv-rs-guest-fixture", b"alternate kernel", b"running kernel"),
                                        ("nv-rs-host-fixture", b"rebuilt kernel", b"rebuilt kernel")):
            with self.subTest(release=release):
                custom.write_bytes(kernel)
                result = self.build(custom, KERNEL_UNAME=release)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.shared_kernel.read_bytes(), shared)
                self.assertEqual(self.kernel_output.read_bytes(), kernel)

    def test_clean_alternate_build_seeds_the_shared_kernel_from_a_running_release_image(self):
        self.stub("cpio", 'cat >/dev/null\nprintf archive')
        self.stub("uname", "echo nv-rs-host-fixture")
        host = self.root / "host"
        env = dict(KERNEL_UNAME="nv-rs-guest-fixture", NV_RS_INITRAMFS_HOST_ROOT=str(host))
        for name in ("usr/lib/modules/nv-rs-host-fixture/vmlinuz", "boot/vmlinuz-nv-rs-host-fixture"):
            with self.subTest(installed=name):
                installed = host / name
                installed.parent.mkdir(parents=True, exist_ok=True)
                installed.write_bytes(b"installed running kernel")
                result = self.build(**env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.kernel_output.read_bytes(), (self.root / "kernel").read_bytes())
                self.assertEqual(self.shared_kernel.read_bytes(), installed.read_bytes())
                self.shared_kernel.write_bytes(b"custom running kernel")
                self.assertEqual(self.build(**env).returncode, 0)
                self.assertEqual(self.shared_kernel.read_bytes(), b"custom running kernel")
                installed.unlink()
                self.shared_kernel.unlink()
        self.assertEqual(self.build(**env).returncode, 0)
        self.assertFalse(self.shared_kernel.exists())

    def test_find_failure_does_not_publish_either_boot_file(self):
        self.stub("find", "exit 1")
        self.stub("cpio", 'cat >/dev/null\nprintf "partial archive"')
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.kernel_output.exists())
        self.assertFalse(self.shared_kernel.exists())

    def test_successful_writer_publishes_compressed_output(self):
        self.stub("cpio", 'cat >/dev/null\nprintf "synthetic archive"')
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gzip.decompress(self.output.read_bytes()), b"synthetic archive")
        self.assertTrue(self.output.samefile(self.output.with_name("edu-initramfs.cpio.gz")))
        self.assertEqual(self.kernel_output.read_bytes(), (self.root / "kernel").read_bytes())
        init = (self.root / "target/vm/root/init").read_text(encoding="utf-8")
        # a busybox without the poweroff applet (Void Linux) still powers the guest off instead of panicking
        self.assertIn("poweroff -f 2>/dev/null || echo o > /proc/sysrq-trigger", init)
        # a power-off that cannot be requested or does not happen is reported and ends the guest, not a timeout
        self.assertNotIn("while :;", init)
        self.assertEqual(init.count("NV_RS_VM_FAIL_POWEROFF"), 2)
        self.assertTrue(init.endswith("\nguest_poweroff\n"))

    def test_ldd_failure_rejects_build_and_preserves_archive(self):
        self.output.write_bytes(b"previous archive")
        self.stub("ldd", 'echo "ldd internal error" >&2\nexit 1')
        self.stub("cpio", 'cat >/dev/null\nprintf "new archive"')
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.output.read_bytes(), b"previous archive")

    def test_missing_shared_library_rejects_build_and_preserves_archive(self):
        self.output.write_bytes(b"previous archive")
        self.stub("ldd", 'printf "\\tlibmissing.so.1 => not found\\n"\nexit 0')
        self.stub("cpio", 'cat >/dev/null\nprintf "new archive"')
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing shared library", result.stderr)
        self.assertEqual(self.output.read_bytes(), b"previous archive")

    def test_archive_build_without_a_staged_console_needs_no_privileged_helper(self):
        (self.root / "target/vm/root/dev/console").unlink()
        self.stub("ldd", 'echo "statically linked"')
        cpio = shutil.which("cpio", path="/usr/bin:/bin")
        if not cpio:
            # Keep checking the exact member list the builder sends to cpio.
            self.stub("cpio", "cat")
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        with gzip.open(self.output) as archive:
            if cpio:
                listing = run([cpio, "-it"], input=archive.read(), capture_output=True, check=True,
                              timeout=SUBPROCESS_TIMEOUT)
                members = listing.stdout.splitlines()
            else:
                members = archive.read().split(b"\0")
        names = [name.removeprefix(b"./") for name in members]
        self.assertIn(b"init", names)
        self.assertNotIn(b"dev/console", names)

    def test_dynamic_busybox_and_guest_elf_stage_loader_and_libraries(self):
        cc = shutil.which("cc")
        if not cc:
            self.skipTest("cc not available")
        src = self.root / "prog.c"
        src.write_text("int main(void) { return 0; }\n", encoding="utf-8")
        busybox_elf = self.root / "busybox"
        run([cc, str(src), "-o", str(busybox_elf)], check=True)
        # Keep rmapi_user_test as a plain non-dynamic fixture so this also proves
        # busybox itself triggers staging of its dynamic loader and libraries.
        ldd_out = run(
            ["ldd", str(busybox_elf)],
            env=dict(os.environ, LC_ALL="C"),
            capture_output=True,
            text=True,
            check=True,
            timeout=SUBPROCESS_TIMEOUT,
        ).stdout
        expected_paths = sorted(
            tok for tok in ldd_out.split() if tok.startswith("/")
        )
        self.assertTrue(expected_paths, f"expected dynamic deps from ldd: {ldd_out}")
        self.stub("cpio", 'cat >/dev/null\nprintf "dynamic archive"')
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gzip.decompress(self.output.read_bytes()), b"dynamic archive")
        guest_root = self.root / "target/vm/root"
        for host_path in expected_paths:
            staged = guest_root / host_path.lstrip("/")
            self.assertTrue(
                staged.is_file(),
                f"expected dynamic dependency {host_path} staged at {staged}",
            )

    def test_host_library_dir_links_are_mirrored_for_the_guest_loader(self):
        # Void Linux: /lib, /lib64 -> usr/lib and /usr/lib64 -> lib. Its glibc loader searches /usr/lib64/
        # only; a real directory there (left by an earlier build) hid every library ldd reported in /usr/lib.
        host = self.root / "hostroot"
        (host / "usr/lib").mkdir(parents=True)
        os.symlink("usr/lib", host / "lib")
        os.symlink("usr/lib", host / "lib64")
        os.symlink("lib", host / "usr/lib64")
        guest_root = self.root / "target/vm/root"
        stale = guest_root / "usr/lib64"
        stale.mkdir(parents=True)
        (stale / "ld-linux-x86-64.so.2").write_text("stale\n", encoding="utf-8")
        library = self.root / "busybox"
        self.stub("ldd", f'printf "\\tlibfixture.so.1 => {library} (0x0)\\n"\nexit 0')
        self.stub("cpio", 'cat >/dev/null\nprintf "linked archive"')
        env = dict(os.environ, BUSYBOX=str(self.root / "busybox"), NV_RS_VMLINUZ=str(self.root / "kernel"),
                   NV_RS_INITRAMFS_HOST_ROOT=str(host), PATH=f"{self.bin_dir}:/usr/bin:/bin")
        result = run(["/bin/sh", str(self.script)], env=env, capture_output=True, text=True, check=False,
                     timeout=SUBPROCESS_TIMEOUT)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(os.readlink(guest_root / "lib"), "usr/lib")
        self.assertEqual(os.readlink(guest_root / "lib64"), "usr/lib")
        self.assertEqual(os.readlink(guest_root / "usr/lib64"), "../usr/lib")
        self.assertTrue((guest_root / "usr/lib").is_dir())
        self.assertFalse((guest_root / "usr/lib/ld-linux-x86-64.so.2").exists())
        # a second build keeps the links as they are
        result = run(["/bin/sh", str(self.script)], env=env, capture_output=True, text=True, check=False,
                     timeout=SUBPROCESS_TIMEOUT)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(os.readlink(guest_root / "usr/lib64"), "../usr/lib")
        # the host's /usr/lib64 becomes a directory of its own: the next build drops the alias it no longer has
        os.unlink(host / "usr/lib64")
        (host / "usr/lib64").mkdir()
        result = run(["/bin/sh", str(self.script)], env=env, capture_output=True, text=True, check=False,
                     timeout=SUBPROCESS_TIMEOUT)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((guest_root / "usr/lib64").is_symlink())
        self.assertEqual(os.readlink(guest_root / "lib64"), "usr/lib")

    def test_a_build_that_cannot_take_the_lock_changes_nothing(self):
        # a live build holds the output directory's lock: nothing is staged or published
        lock = self.root / "target/vm/.build.lock"
        lock.parent.mkdir(parents=True, exist_ok=True)
        with open(lock, "a", encoding="utf-8") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            self.stub("cpio", 'cat >/dev/null\nprintf "unexpected archive"')
            env = dict(os.environ, BUSYBOX=str(self.root / "busybox"), NV_RS_VMLINUZ=str(self.root / "kernel"),
                       NV_RS_INITRAMFS_LOCK_WAIT="1", PATH=f"{self.bin_dir}:/usr/bin:/bin")
            result = run(["/bin/sh", str(self.script)], env=env, capture_output=True, text=True,
                         check=False, timeout=SUBPROCESS_TIMEOUT)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("another build_initramfs.sh", result.stderr)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.kernel_output.exists())
        self.assertFalse(self.shared_kernel.exists())
        self.assertFalse((self.root / "target/vm/root/init").exists())

    def test_invalid_lock_wait_is_rejected_before_retrying(self):
        lock = self.root / "target/vm/.build.lock"
        self.stub("sleep", 'echo "unexpected lock retry" >&2; exit 85')
        with lock.open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            for duration in ("forever", "-1", "1.5", "9223372036854775808", "999999999999999999999999"):
                with self.subTest(duration=duration):
                    env = dict(os.environ, NV_RS_INITRAMFS_LOCK_WAIT=duration,
                               PATH=f"{self.bin_dir}:/usr/bin:/bin")
                    result = run(["/bin/sh", str(self.script)], env=env,
                                 capture_output=True, text=True, timeout=3)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("NV_RS_INITRAMFS_LOCK_WAIT", result.stderr)
                    self.assertNotIn("unexpected lock retry", result.stderr)
            for duration in ("0008", "2147483647"):
                with self.subTest(valid_duration=duration):
                    env = dict(os.environ, NV_RS_INITRAMFS_LOCK_WAIT=duration,
                               PATH=f"{self.bin_dir}:/usr/bin:/bin")
                    result = run(["/bin/sh", str(self.script)], env=env,
                                 capture_output=True, text=True, timeout=3)
                    self.assertEqual(result.returncode, 85, result.stderr)
        self.assertFalse(self.output.exists())

    def test_a_lock_file_left_by_a_killed_build_does_not_block(self):
        # the kernel released the killed build's lock: its file alone holds nothing
        lock = self.root / "target/vm/.build.lock"
        lock.parent.mkdir(parents=True, exist_ok=True)
        lock.write_text("", encoding="utf-8")
        self.stub("cpio", 'cat >/dev/null\nprintf "after a killed build"')
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gzip.decompress(self.output.read_bytes()), b"after a killed build")

    def test_static_busybox_is_preferred_when_installed(self):
        self.stub("busybox.static", "echo static-busybox")
        self.stub("busybox", "echo dynamic-busybox")
        self.stub("ldd", 'printf "\\tstatically linked\\n"\nexit 0')
        self.stub("cpio", 'cat >/dev/null\nprintf "static archive"')
        env = dict(os.environ, NV_RS_VMLINUZ=str(self.root / "kernel"), PATH=f"{self.bin_dir}:/usr/bin:/bin")
        env.pop("BUSYBOX", None)
        result = run(["/bin/sh", str(self.script)], env=env, capture_output=True, text=True, check=False,
                     timeout=SUBPROCESS_TIMEOUT)
        self.assertEqual(result.returncode, 0, result.stderr)
        staged = (self.root / "target/vm/root/bin/busybox").read_text(encoding="utf-8")
        self.assertIn("static-busybox", staged)

    def test_missing_ldd_fails_closed(self):
        # Build a clean PATH without ldd so stage_elf_deps must reject the build.
        minimal_bin = self.root / "minimal_bin"
        minimal_bin.mkdir()
        for tool in ("sh", "dirname", "mkdir", "cp", "cat", "chmod", "mktemp", "rm", "rmdir", "find", "gzip", "mv", "uname",
                     "flock", "sleep"):
            p = shutil.which(tool)
            if p:
                os.symlink(p, minimal_bin / tool)
        self.stub("cpio", 'cat >/dev/null\nprintf "archive"')
        env = dict(
            os.environ,
            BUSYBOX=str(self.root / "busybox"),
            NV_RS_VMLINUZ=str(self.root / "kernel"),
            PATH=f"{self.bin_dir}:{minimal_bin}",
        )
        result = run(
            ["/bin/sh", str(self.script)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ldd is required", result.stderr)
        self.assertFalse(self.output.exists())

    def test_static_elf_succeeds_without_staging_libs(self):
        self.stub("ldd", 'printf "\\tstatically linked\\n"\nexit 0')
        self.stub("cpio", 'cat >/dev/null\nprintf "static archive"')
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(gzip.decompress(self.output.read_bytes()), b"static archive")


if __name__ == "__main__":
    unittest.main()
