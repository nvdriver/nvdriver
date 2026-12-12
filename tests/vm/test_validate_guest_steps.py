"""Simulate validate_all commands to inspect guest prerequisites without hardware."""

import errno
import fcntl
import os
from pathlib import Path
import pty
import resource
import select
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import termios
import time
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[2] / "tools/validate_all.sh"

STUBS = r"""
env() {
    while [ $# -gt 0 ]; do
        case "$1" in *=*) shift ;; *) break ;; esac
    done
    "$@"
}
cargo() {
    if [ -n "${CARGO_JOBS_DIR:-}" ]; then
        printf '%s\n' "${CARGO_BUILD_JOBS:-}" > "$CARGO_JOBS_DIR/${1:-unknown}"
    fi
    return 0
}
make() {
    case "$*" in
        "-C src/nvidia rlibs") [ "$FAILED_STEP" != kernel_rlibs ] ;;
        "-C src/nvidia audit-codegen") [ "$FAILED_STEP" != audit ] ;;
        *modules)
            if [ -n "${MODULES_MAKE_ARGS_FILE:-}" ]; then
                printf '%s\n%s\n' "$*" "${MAKEFLAGS:-}" > "$MODULES_MAKE_ARGS_FILE"
            fi
            [ "$FAILED_STEP" != modules ]
            ;;
        *) return 0 ;;
    esac
}
sh() {
    case "$1" in
        tools/vm/build_guest_test.sh)
            if [ -n "${GUEST_KBUILD_JOBS_FILE:-}" ]; then
                printf '%s\n%s\n' "${NV_RS_KBUILD_JOBS:-}" "${MAKEFLAGS:-}" > "$GUEST_KBUILD_JOBS_FILE"
            fi
            if [ -n "${SLOW_GRANDCHILD_PID_FILE:-}" ]; then
                /bin/sh -c 'sleep 30 & echo $! > "$1"; wait' _ "$SLOW_GRANDCHILD_PID_FILE"
                return $?
            fi
            [ "$FAILED_STEP" != guest_build ]
            ;;
        tools/vm/build_initramfs.sh) [ "$FAILED_STEP" != initramfs ] ;;
        tools/test_dma_bridge.sh)
            if [ -n "${NV_RS_HOST_RLIB_DIR:-}" ]; then
                printf '%s\n' "$NV_RS_HOST_RLIB_DIR" > target/fixture-host-rlib-dir
            fi
            return 0
            ;;
        *) return 0 ;;
    esac
}
bash() {
    case "$*" in
        "tools/gp106/check.sh all") return "${GP106_STATUS:-0}" ;;
        *) return 0 ;;
    esac
}
_test_branch() {
    if [ -n "${BASH_VERSION:-}" ]; then
        eval '_fn=" ${FUNCNAME[*]} "; _bp=${BASHPID:-$$}'
    else
        _fn=""
        _bp=$$
    fi
    case "$_fn" in
        *" run_light_step "*) _branch=light ;;
        *" run_heavy_step "*) _branch=heavy ;;
        *) _branch=unknown ;;
    esac
}
_test_wait_file() {
    _i=0
    while [ "$_i" -lt 250 ]; do
        if [ -f "$1" ]; then
            return 0
        fi
        sleep 0.02
        _i=$((_i + 1))
    done
    return 1
}
python3() {
    case "$*" in
        tools/vm/run_guest.py)
            _test_branch
            _gb=$_branch
            _TEST_GUEST_BASHPID=$_bp
            if [ -n "${GUEST_EVENTS_FILE:-}" ]; then
                printf 'guest:parallel=%s\nguest:branch=%s\nguest:start\n' "${GUEST_PARALLEL:-}" "$_gb" >> "$GUEST_EVENTS_FILE"
            fi
            if [ -n "${GUEST_HANDSHAKE_DIR:-}" ]; then
                : > "$GUEST_HANDSHAKE_DIR/guest.ready"
                if ! _test_wait_file "$GUEST_HANDSHAKE_DIR/iommu.ack"; then
                    echo "handshake timeout waiting for guest_iommu" >&2
                    return 99
                fi
            fi
            if [ -n "${GUEST_EVENTS_FILE:-}" ]; then
                printf 'guest:end\n' >> "$GUEST_EVENTS_FILE"
            fi
            [ "$FAILED_STEP" != guest ]
            ;;
        "tools/vm/run_guest.py --iommu")
            _test_branch
            _ib=$_branch
            _same_shell=0
            if [ -n "${_TEST_GUEST_BASHPID:-}" ] && [ "$_TEST_GUEST_BASHPID" = "$_bp" ]; then
                _same_shell=1
            fi
            if [ -n "${GUEST_EVENTS_FILE:-}" ]; then
                printf 'iommu:branch=%s:same_shell=%s\niommu:start\n' "$_ib" "$_same_shell" >> "$GUEST_EVENTS_FILE"
            fi
            if [ -n "${GUEST_HANDSHAKE_DIR:-}" ]; then
                if ! _test_wait_file "$GUEST_HANDSHAKE_DIR/guest.ready"; then
                    echo "handshake timeout waiting for guest" >&2
                    return 99
                fi
                : > "$GUEST_HANDSHAKE_DIR/iommu.ack"
            fi
            if [ -n "${GUEST_EVENTS_FILE:-}" ]; then
                printf 'iommu:end\n' >> "$GUEST_EVENTS_FILE"
            fi
            [ "$FAILED_STEP" != guest_iommu ]
            ;;
        tools/ensure_host_rlibs.py)
            if [ "$FAILED_STEP" = host_rlibs ]; then
                return 1
            fi
            if [ -n "${HOST_RLIB_STUB_DIR:-}" ]; then
                echo "warning: leading compiler stderr noise" >&2
                printf '%s\n' "$HOST_RLIB_STUB_DIR"
                echo "warning: trailing compiler stderr noise" >&2
            fi
            return 0
            ;;
        tools/build_compat32_probe.py*) [ "$FAILED_STEP" != compat32_build ] ;;
        *) return 0 ;;
    esac
}
sudo() { touch target/fixture-live-invoked; }
modinfo() { return 0; }
sha256sum() {
    if [ -n "${SHA256_STDERR_MARKER:-}" ]; then
        printf '%s\n' "$SHA256_STDERR_MARKER" >&2
    fi
    return 0
}
"""


SEQ_GUEST_EVENTS = [
    "guest:parallel=0",
    "guest:branch=heavy",
    "guest:start",
    "guest:end",
    "iommu:branch=heavy:same_shell=1",
    "iommu:start",
    "iommu:end",
]


def _write_exec(path, body):
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


def _symlink_tools(dest_dir, tools):
    dest_dir.mkdir(parents=True, exist_ok=True)
    for tool in tools:
        resolved = shutil.which(tool)
        if resolved:
            (dest_dir / tool).symlink_to(resolved)


def _fill_pipe(w_fd, fill_byte, chunk_size=4096):
    os.set_blocking(w_fd, False)
    try:
        while True:
            try:
                os.write(w_fd, fill_byte * chunk_size)
            except BlockingIOError:
                break
    finally:
        os.set_blocking(w_fd, True)


def _clean_env(*, drop=(), drop_prefixes=("_NV_RS_W_",), **overrides):
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in drop and not any(k.startswith(p) for p in drop_prefixes)
    }
    env.update(overrides)
    return env


def _read_proc_stat(pid):
    try:
        raw = Path(f"/proc/{pid}/stat").read_bytes()
    except OSError as exc:
        if exc.errno in (errno.EMFILE, errno.ENFILE):
            raise
        return None
    rp = raw.rfind(b")")
    if rp < 0:
        return None
    fields = raw[rp + 2:].split()
    if len(fields) < 4:
        return None
    try:
        return fields[0], int(fields[1]), int(fields[2]), int(fields[3])
    except ValueError:
        return None


def _wait_until(predicate, timeout, interval=0.02):
    deadline = time.monotonic() + timeout
    while True:
        val = predicate()
        if val or time.monotonic() >= deadline:
            return val
        time.sleep(interval)


def _extract_pgid_supervisor():
    script_text = SCRIPT.read_text(encoding="utf-8")
    marker = "_PGID_SUPERVISOR='\n"
    start = script_text.index(marker) + len(marker)
    end = script_text.index("\n'\n", start)
    return script_text[start:end]


def _pidfd_exited(pidfd):
    poller = select.poll()
    poller.register(pidfd, select.POLLIN)
    return bool(poller.poll(0))


def _kill_session_by_pidfd(sid, *, exclude_pid=None, leader_pidfd=None, timeout=3.0):
    self_pid = os.getpid()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found_live = False
        if leader_pidfd is not None and not _pidfd_exited(leader_pidfd):
            found_live = True
            try:
                signal.pidfd_send_signal(leader_pidfd, signal.SIGKILL)
            except OSError:
                pass
        for name in os.listdir("/proc"):
            if not name.isdigit():
                continue
            p = int(name)
            if p == self_pid or p == exclude_pid:
                continue
            st = _read_proc_stat(p)
            if st is None or st[3] != sid or st[0] in (b"Z", b"X"):
                continue
            try:
                fd = os.pidfd_open(p)
            except OSError as exc:
                if exc.errno in (errno.ESRCH, errno.ENOENT):
                    continue
                raise
            try:
                st2 = _read_proc_stat(p)
                if st2 is None or st2[3] != sid or st2[0] in (b"Z", b"X"):
                    continue
                found_live = True
                try:
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
                except OSError:
                    pass
            finally:
                os.close(fd)
        if not found_live:
            break
        time.sleep(0.01)


def _kill_session_by_stat(sid, *, leader_proc=None, timeout=3.0):
    self_pid = os.getpid()
    self_pgid = os.getpgrp()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found_live = False
        leader_st = _read_proc_stat(sid)
        if leader_st is not None and leader_st[0] not in (b"Z", b"X"):
            found_live = True
            try:
                os.killpg(sid, signal.SIGKILL)
            except OSError:
                if leader_proc is not None:
                    try:
                        leader_proc.kill()
                    except OSError:
                        pass
        for name in os.listdir("/proc"):
            if not name.isdigit():
                continue
            p = int(name)
            if p == self_pid:
                continue
            st = _read_proc_stat(p)
            if st is None or st[3] != sid or st[0] in (b"Z", b"X"):
                continue
            found_live = True
            pgid = st[2]
            if pgid > 1 and pgid != self_pgid:
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except OSError:
                    pass
            try:
                os.kill(p, signal.SIGKILL)
            except OSError:
                pass
        if not found_live:
            break
        time.sleep(0.01)


class _IsolatedSession:
    """Own a subprocess in an unreaped private session cleaned via pidfd on exit."""

    def __init__(self, args, *, start_new_session=True, **popen_kwargs):
        self._pidfd = -1
        self._teardown_fds = []
        self.proc = None
        reserve_fd = -1
        try:
            probe_fd = os.pidfd_open(os.getpid())
            os.close(probe_fd)
            reserve_fd = os.open(os.devnull, os.O_RDONLY)
            for _ in range(2):
                self._teardown_fds.append(os.open(os.devnull, os.O_RDONLY))
            self.proc = subprocess.Popen(
                args, start_new_session=start_new_session, **popen_kwargs
            )
            self.pid = self.proc.pid
            self.returncode = None
            self.stdout = self.proc.stdout
            self.stderr = self.proc.stderr
            os.close(reserve_fd)
            reserve_fd = -1
            self._pidfd = os.pidfd_open(self.pid)
        except BaseException:
            try:
                if reserve_fd >= 0:
                    try:
                        os.close(reserve_fd)
                    except OSError:
                        pass
                if self.proc is not None:
                    self._cleanup_on_init_error()
                else:
                    self._release_teardown_fds()
            except BaseException:
                pass
            raise

    def _release_teardown_fds(self):
        while self._teardown_fds:
            fd = self._teardown_fds.pop()
            try:
                os.close(fd)
            except OSError:
                pass

    def _close_pipes(self):
        if self.proc.stdout is not None:
            self.proc.stdout.close()
        if self.proc.stderr is not None:
            self.proc.stderr.close()

    def _cleanup_on_init_error(self):
        if self._pidfd >= 0:
            try:
                os.close(self._pidfd)
            except OSError:
                pass
            self._pidfd = -1
        try:
            self._close_pipes()
        except OSError:
            pass
        self._release_teardown_fds()
        try:
            _kill_session_by_stat(self.pid, leader_proc=self.proc)
        except BaseException:
            try:
                os.killpg(self.pid, signal.SIGKILL)
            except OSError:
                try:
                    self.proc.kill()
                except OSError:
                    pass
        finally:
            try:
                self.proc.wait(timeout=5.0)
            except BaseException:
                pass

    def _record_waitid(self, si):
        if si is None:
            return None
        self.returncode = si.si_status if si.si_code == os.CLD_EXITED else -si.si_status
        return self.returncode

    def poll(self):
        if self.returncode is not None:
            return self.returncode
        try:
            si = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOWAIT | os.WNOHANG)
        except ChildProcessError:
            return self.returncode
        return self._record_waitid(si)

    def wait(self, timeout=None):
        if self.returncode is not None:
            return self.returncode
        deadline = None if timeout is None else time.monotonic() + timeout
        with selectors.DefaultSelector() as sel:
            sel.register(self._pidfd, selectors.EVENT_READ)
            while True:
                rem = None if deadline is None else max(0.0, deadline - time.monotonic())
                try:
                    ev = sel.select(timeout=rem)
                except InterruptedError:
                    ev = []
                if ev:
                    break
                if deadline is not None and time.monotonic() >= deadline:
                    raise subprocess.TimeoutExpired(self.proc.args, timeout)
        si = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOWAIT)
        return self._record_waitid(si)

    def send_signal(self, sig):
        signal.pidfd_send_signal(self._pidfd, sig)

    def _format_output(self, buf, exists):
        if not exists:
            return None
        if getattr(self.proc, "text_mode", False):
            return buf.decode("utf-8", "replace")
        return bytes(buf)

    def communicate(self, timeout=None):
        deadline = None if timeout is None else time.monotonic() + timeout
        bufs = {"out": bytearray(), "err": bytearray()}
        has_out = self.proc.stdout is not None
        has_err = self.proc.stderr is not None
        exited = self.returncode is not None
        with selectors.DefaultSelector() as sel:
            if not exited:
                sel.register(self._pidfd, selectors.EVENT_READ, data="exit")
            if has_out:
                fd = self.proc.stdout.fileno()
                os.set_blocking(fd, False)
                sel.register(fd, selectors.EVENT_READ, data="out")
            if has_err:
                fd = self.proc.stderr.fileno()
                os.set_blocking(fd, False)
                sel.register(fd, selectors.EVENT_READ, data="err")
            while sel.get_map():
                rem = None if deadline is None else max(0.0, deadline - time.monotonic())
                try:
                    events = sel.select(timeout=rem)
                except InterruptedError:
                    events = []
                if deadline is not None and time.monotonic() >= deadline:
                    raise subprocess.TimeoutExpired(
                        self.proc.args,
                        timeout,
                        output=self._format_output(bufs["out"], has_out),
                        stderr=self._format_output(bufs["err"], has_err),
                    )
                for key, _ in events:
                    if key.data == "exit":
                        sel.unregister(self._pidfd)
                        exited = True
                        if self.returncode is None:
                            si = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOWAIT)
                            self._record_waitid(si)
                        continue
                    try:
                        chunk = os.read(key.fd, 65536)
                    except BlockingIOError:
                        continue
                    except OSError:
                        chunk = b""
                    if not chunk:
                        sel.unregister(key.fd)
                    else:
                        bufs[key.data].extend(chunk)
        return (
            self._format_output(bufs["out"], has_out),
            self._format_output(bufs["err"], has_err),
        )

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        try:
            self._close_pipes()
            self._release_teardown_fds()
            _kill_session_by_pidfd(
                self.pid,
                leader_pidfd=self._pidfd if self._pidfd >= 0 else None,
            )
        finally:
            if self._pidfd >= 0:
                os.close(self._pidfd)
                self._pidfd = -1
            self.proc.wait(timeout=5.0)


class GuestStepTests(unittest.TestCase):
    def _prepare_sim(self, failed_step, extra_env=None, root=None, shell="/bin/bash"):
        if root is None:
            work = tempfile.TemporaryDirectory()
            self.addCleanup(work.cleanup)
            root = Path(work.name)
        script = root / "tools/validate_all.sh"
        script.parent.mkdir(exist_ok=True)
        shutil.copyfile(SCRIPT, script)
        functions = root / "simulated_commands.sh"
        functions.write_text(STUBS, encoding="utf-8")
        env = _clean_env(
            drop=(
                "NV_RS_SKIP_LIVE",
                "NV_RS_STOCK_KMODS_DIR",
                "NV_RS_VALIDATE_JOBS",
                "NV_RS_VALIDATE_HEAVY_JOBS",
                "NV_RS_HOST_RLIB_DIR",
                "NV_RS_VM_RAM_MB",
                "NV_RS_KBUILD_JOBS",
                "MAKEFLAGS",
                "CARGO_BUILD_JOBS",
                "_NV_RS_PROC_MEMINFO",
                "_NV_RS_PROC_CGROUP",
                "_NV_RS_PROC_MOUNTINFO",
                "_NV_RS_CG2_FALLBACK",
                "_NV_RS_CG1_FALLBACK",
                "GUEST_HANDSHAKE_DIR",
                "GUEST_EVENTS_FILE",
                "GUEST_KBUILD_JOBS_FILE",
                "MODULES_MAKE_ARGS_FILE",
                "SLOW_GRANDCHILD_PID_FILE",
                "CARGO_JOBS_DIR",
                "GP106_STATUS",
                "HOST_RLIB_STUB_DIR",
                "SHA256_STDERR_MARKER",
            ),
            BASH_ENV="",
            FAILED_STEP=failed_step,
            HOME=str(root / "home"),
        )
        if extra_env:
            env.update(extra_env)
        if shell == "/bin/sh":
            loader = '. "$1" && shift && . "$0"'
        else:
            loader = 'source "$1" && shift && declare -F sudo sh python3 >/dev/null && source "$0"'
        return root, [shell, "-c", loader, str(script), str(functions)], env

    def _isolated_session(self, args, **kwargs):
        return _IsolatedSession(args, **kwargs)

    def simulate(self, failed_step, extra_args=(), extra_env=None, root=None, shell="/bin/bash", timeout=30.0):
        root, cmd, env = self._prepare_sim(failed_step, extra_env=extra_env, root=root, shell=shell)
        with self._isolated_session(
            [*cmd, *extra_args],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as proc:
            try:
                out, err = proc.communicate(timeout=timeout)
            except subprocess.TimeoutExpired:
                try:
                    proc.send_signal(signal.SIGTERM)
                except OSError:
                    pass
                try:
                    proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
                raise
            return subprocess.CompletedProcess(proc.proc.args, proc.returncode, out, err), root

    def test_posix_sh_syntax_and_execution(self):
        syntax = subprocess.run(["/bin/sh", "-n", str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(syntax.returncode, 0, syntax.stderr)
        for jobs in ("1", "4"):
            with self.subTest(jobs=jobs):
                result, _ = self.simulate("", extra_args=("--offline", "--jobs", jobs), shell="/bin/sh")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("PASS modules\n", result.stdout)
                self.assertIn("PASS guest\n", result.stdout)
                self.assertIn("PASS guest_iommu\n", result.stdout)

    def test_failed_guest_build_skips_archive_and_both_guests(self):
        result, root = self.simulate("guest_build")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL guest_build ", result.stdout)
        for step in ("initramfs", "guest", "guest_iommu", "result_gate"):
            self.assertIn(f"SKIP {step} (guest build failed)", result.stdout)
            self.assertEqual((root / f"target/validate-logs/{step}.log").read_text(), "guest build failed\n")

    def test_failed_archive_skips_both_guests(self):
        result, _ = self.simulate("initramfs")
        self.assertEqual(result.returncode, 1)
        self.assertIn("PASS guest_build\n", result.stdout)
        self.assertIn("FAIL initramfs ", result.stdout)
        self.assertIn("SKIP guest (initramfs build failed)", result.stdout)
        self.assertIn("SKIP guest_iommu (initramfs build failed)", result.stdout)
        self.assertIn("SKIP result_gate (initramfs build failed)", result.stdout)

    def test_direct_guest_failure_does_not_suppress_iommu_result(self):
        result, _ = self.simulate("guest")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL guest ", result.stdout)
        self.assertIn("PASS guest_iommu\n", result.stdout)
        self.assertIn("SKIP result_gate (guest run failed)", result.stdout)

    def test_offline_flag_skips_live_step(self):
        result, root = self.simulate("", extra_args=("--offline",))
        self.assertEqual(result.returncode, 0)
        self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)\n", result.stdout)
        self.assertNotIn("PASS live\n", result.stdout)
        self.assertEqual(
            (root / "target/validate-logs/live.log").read_text(encoding="utf-8"),
            "--offline / NV_RS_SKIP_LIVE=1\n",
        )

    def test_env_skip_live_skips_live_step(self):
        result, root = self.simulate("", extra_env={"NV_RS_SKIP_LIVE": "1"})
        self.assertEqual(result.returncode, 0)
        self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)\n", result.stdout)
        self.assertNotIn("PASS live\n", result.stdout)
        self.assertEqual(
            (root / "target/validate-logs/live.log").read_text(encoding="utf-8"),
            "--offline / NV_RS_SKIP_LIVE=1\n",
        )

    def test_invalid_skip_live_setting_stops_before_any_validation(self):
        result, root = self.simulate("", extra_env={"NV_RS_SKIP_LIVE": "true"})
        self.assertEqual(result.returncode, 2)
        self.assertIn("NV_RS_SKIP_LIVE", result.stderr)
        self.assertNotIn("PASS live", result.stdout)
        self.assertFalse((root / "target/validate-logs").exists())

    def test_skip_live_overwrites_stale_live_log(self):
        for label, kwargs in (
            ("--offline", {"extra_args": ("--offline",)}),
            ("NV_RS_SKIP_LIVE=1", {"extra_env": {"NV_RS_SKIP_LIVE": "1"}}),
        ):
            with self.subTest(mode=label):
                work = tempfile.TemporaryDirectory()
                self.addCleanup(work.cleanup)
                root = Path(work.name)
                live_log = root / "target/validate-logs/live.log"
                live_log.parent.mkdir(parents=True)
                live_log.write_text("old-live-marker\n", encoding="utf-8")

                result, _ = self.simulate("", root=root, **kwargs)
                self.assertEqual(result.returncode, 0)
                self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)\n", result.stdout)
                self.assertEqual(
                    live_log.read_text(encoding="utf-8"),
                    "--offline / NV_RS_SKIP_LIVE=1\n",
                )

    def test_default_runs_live_step(self):
        result, _ = self.simulate("")
        self.assertEqual(result.returncode, 0)
        self.assertIn("PASS live\n", result.stdout)

    def test_failed_modules_skips_live_step(self):
        result, root = self.simulate("modules")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL modules ", result.stdout)
        self.assertIn("SKIP live (modules build failed)\n", result.stdout)
        self.assertFalse((root / "target/fixture-live-invoked").exists())

    def test_failed_audit_skips_native_codegen(self):
        result, root = self.simulate("audit", extra_args=("--offline",))
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL audit ", result.stdout)
        self.assertIn("SKIP native_codegen (audit build failed)\n", result.stdout)
        self.assertEqual(
            (root / "target/validate-logs/native_codegen.log").read_text(encoding="utf-8"),
            "audit build failed\n",
        )

    def test_failed_compat32_build_skips_live_control(self):
        result, root = self.simulate("compat32_build")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL compat32_build ", result.stdout)
        self.assertIn("SKIP live (compat32 probe build failed)", result.stdout)
        self.assertFalse((root / "target/fixture-live-invoked").exists())

    def test_existing_compat32_probe_runs_without_rebuilding(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            probe = root / "target/compat32-rust-driver"
            probe.parent.mkdir()
            probe.touch(mode=0o755)
            result, _ = self.simulate("compat32_build", root=root)
            self.assertEqual(result.returncode, 0)
            self.assertTrue((root / "target/fixture-live-invoked").exists())

    def test_gp106_oracles_pass(self):
        result, _ = self.simulate("", extra_args=("--offline",))
        self.assertEqual(result.returncode, 0)
        self.assertIn("PASS gp106_oracles\n", result.stdout)

    def test_gp106_oracles_without_prerequisites_skip(self):
        result, _ = self.simulate("", extra_args=("--offline",), extra_env={"GP106_STATUS": "2"})
        self.assertEqual(result.returncode, 0)
        self.assertIn("SKIP gp106_oracles ", result.stdout)

    def test_gp106_oracles_failure_fails_the_run(self):
        result, _ = self.simulate("", extra_args=("--offline",), extra_env={"GP106_STATUS": "1"})
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL gp106_oracles ", result.stdout)

    def test_unknown_option_fails_with_code_2(self):
        result, _ = self.simulate("", extra_args=("--bogus-option",))
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown option: --bogus-option", result.stderr)

    def test_jobs_flag_and_sequential_mode(self):
        for args, extra_env in (
            (("--offline", "--jobs", "1"), None),
            (("--offline", "--jobs=4"), None),
            (("--offline", "-j2"), None),
            (("--offline",), {"NV_RS_VALIDATE_JOBS": "1"}),
        ):
            with self.subTest(args=args, extra_env=extra_env):
                result, _ = self.simulate("", extra_args=args, extra_env=extra_env)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("PASS guest\n", result.stdout)
                self.assertIn("PASS guest_iommu\n", result.stdout)
                self.assertIn("PASS modules\n", result.stdout)

        # On an 8-CPU, 32 GiB budget, HEAVY_JOBS defaults to 2 (KBUILD_JOBS=4)
        # and NV_RS_VALIDATE_HEAVY_JOBS=1 lowers it to 1 (KBUILD_JOBS=8).
        for heavy_override, expected_kbuild in ((None, "4"), ("1", "8")):
            with self.subTest(heavy_override=heavy_override), tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                kj_file = scratch / "kbuild_jobs.txt"
                budget_env = self._write_mem_budget(scratch, host_avail_gib=32)
                budget_env["NV_RS_VALIDATE_JOBS"] = "8"
                budget_env["GUEST_KBUILD_JOBS_FILE"] = str(kj_file)
                if heavy_override is not None:
                    budget_env["NV_RS_VALIDATE_HEAVY_JOBS"] = heavy_override
                result, _ = self.simulate("", extra_args=("--offline",), extra_env=budget_env)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(kj_file.read_text(encoding="utf-8").splitlines()[0], expected_kbuild)

    def test_invalid_jobs_settings_fail_before_running(self):
        cases = (
            (("--jobs", "0"), None),
            (("--jobs=00",), None),
            (("--jobs=",), None),
            (("--jobs", ""), None),
            (("-j", ""), None),
            (("-j", "abc"), None),
            (("--jobs",), None),
            (("--jobs", "18446744073709551616"), None),
            ((), {"NV_RS_VALIDATE_JOBS": "0"}),
            ((), {"NV_RS_VALIDATE_JOBS": "18446744073709551616"}),
            ((), {"NV_RS_VALIDATE_HEAVY_JOBS": "00"}),
            ((), {"NV_RS_VALIDATE_HEAVY_JOBS": "18446744073709551616"}),
        )
        for args, extra_env in cases:
            with self.subTest(args=args, extra_env=extra_env):
                result, root = self.simulate("", extra_args=args, extra_env=extra_env)
                self.assertEqual(result.returncode, 2)
                self.assertFalse((root / "target/validate-logs").exists())

    @staticmethod
    def _encode_mountinfo_path(path):
        return (
            str(path)
            .replace("\\", r"\134")
            .replace(" ", r"\040")
            .replace("\t", r"\011")
            .replace("\n", r"\012")
        )

    def _write_mem_budget(self, scratch, host_avail_gib, host_total_gib=None, cg2_rel=None, cg2_limits=None):
        meminfo = scratch / "meminfo"
        lines = [f"MemAvailable: {host_avail_gib * 1048576} kB\n"]
        if host_total_gib is not None:
            lines.append(f"MemTotal: {host_total_gib * 1048576} kB\n")
        meminfo.write_text("".join(lines), encoding="utf-8")
        cgroup = scratch / "cgroup"
        mountinfo = scratch / "mountinfo"
        if cg2_rel is None:
            cgroup.write_text("", encoding="utf-8")
            mountinfo.write_text("", encoding="utf-8")
        else:
            cg_mnt = scratch / "cg2"
            target = cg_mnt / cg2_rel.lstrip("/")
            target.mkdir(parents=True, exist_ok=True)
            for rel_dir, (lim, cur) in (cg2_limits or {}).items():
                d = cg_mnt / rel_dir.lstrip("/") if rel_dir.strip("/") else cg_mnt
                d.mkdir(parents=True, exist_ok=True)
                if lim is not None:
                    (d / "memory.max").write_text(f"{lim}\n", encoding="utf-8")
                if cur is not None:
                    (d / "memory.current").write_text(f"{cur}\n", encoding="utf-8")
            cgroup.write_text(f"0::{cg2_rel}\n", encoding="utf-8")
            mountinfo.write_text(
                f"48 45 0:30 / {self._encode_mountinfo_path(cg_mnt)} rw,nosuid - cgroup2 cgroup2 rw\n",
                encoding="utf-8",
            )
        return {
            "_NV_RS_PROC_MEMINFO": str(meminfo),
            "_NV_RS_PROC_CGROUP": str(cgroup),
            "_NV_RS_PROC_MOUNTINFO": str(mountinfo),
        }

    def _assert_parallel_guest_events(self, hs_dir, events):
        self.assertTrue((hs_dir / "guest.ready").exists())
        self.assertTrue((hs_dir / "iommu.ack").exists())
        ev_lines = events.read_text(encoding="utf-8").splitlines()
        self.assertIn("guest:parallel=1", ev_lines)
        self.assertIn("guest:branch=light", ev_lines)
        self.assertIn("iommu:branch=light:same_shell=0", ev_lines)

    def test_iommu_guest_failure_propagates_in_parallel_and_sequential(self):
        # Sequential (--jobs 1): guest must finish before guest_iommu starts.
        with self.subTest(jobs="1"), tempfile.TemporaryDirectory() as work:
            scratch = Path(work)
            events = scratch / "events.log"
            budget_env = self._write_mem_budget(scratch, host_avail_gib=32)
            budget_env["GUEST_EVENTS_FILE"] = str(events)
            result, _ = self.simulate(
                "guest_iommu",
                extra_args=("--offline", "--jobs", "1"),
                extra_env=budget_env,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("PASS guest\n", result.stdout)
            self.assertIn("FAIL guest_iommu ", result.stdout)
            self.assertIn("SKIP result_gate (guest run failed)", result.stdout)
            self.assertEqual(events.read_text(encoding="utf-8").splitlines(), SEQ_GUEST_EVENTS)

        # Parallel (--jobs 4, 32 GiB): both guests must run via the light branch and complete an active handshake.
        with self.subTest(jobs="4"), tempfile.TemporaryDirectory() as work:
            scratch = Path(work)
            hs_dir = scratch / "handshake"
            hs_dir.mkdir()
            events = scratch / "events.log"
            budget_env = self._write_mem_budget(scratch, host_avail_gib=32)
            budget_env["GUEST_HANDSHAKE_DIR"] = str(hs_dir)
            budget_env["GUEST_EVENTS_FILE"] = str(events)
            result, _ = self.simulate(
                "guest_iommu",
                extra_args=("--offline", "--jobs", "4"),
                extra_env=budget_env,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("PASS guest\n", result.stdout)
            self.assertIn("FAIL guest_iommu ", result.stdout)
            self.assertIn("SKIP result_gate (guest run failed)", result.stdout)
            self._assert_parallel_guest_events(hs_dir, events)

    def test_nested_cgroup_limit_and_usage_and_noncanonical_vm_ram_disable_guest_overlap(self):
        def run_seq_case(
            *,
            extra_args=("--offline", "--jobs", "4"),
            extra_env=None,
            expected_kbuild=None,
            check_events=True,
            **budget_kwargs,
        ):
            with tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                events = scratch / "events.log"
                kj_file = scratch / "kbuild_jobs.txt"
                env = self._write_mem_budget(scratch, **budget_kwargs)
                if extra_env:
                    env.update(extra_env)
                if check_events:
                    env["GUEST_EVENTS_FILE"] = str(events)
                if expected_kbuild is not None:
                    env["GUEST_KBUILD_JOBS_FILE"] = str(kj_file)
                res, _ = self.simulate("", extra_args=extra_args, extra_env=env)
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                if check_events:
                    self.assertEqual(
                        events.read_text(encoding="utf-8").splitlines(), SEQ_GUEST_EVENTS
                    )
                if expected_kbuild is not None:
                    self.assertEqual(
                        kj_file.read_text(encoding="utf-8").splitlines()[0],
                        expected_kbuild,
                    )

        # 1. Nested cgroup ancestor limited to 4 GiB on a 32 GiB host runs guests sequentially.
        run_seq_case(
            host_avail_gib=32,
            cg2_rel="/slice.slice/job.scope",
            cg2_limits={"/slice.slice": (4 * 1024**3, 0)},
        )

        # 2. 8 GiB limit with 6 GiB current usage leaves 2 GiB headroom -> sequential guests.
        run_seq_case(
            host_avail_gib=32,
            cg2_rel="/job.scope",
            cg2_limits={"/job.scope": (8 * 1024**3, 6 * 1024**3)},
        )

        # 3. Non-canonical NV_RS_VM_RAM_MB (+4096 / 04096) disables guest overlap even at 16 GiB,
        # while canonical 4096 enables parallel light-branch overlap.
        for raw_ram in ("+4096", "04096"):
            with self.subTest(raw_ram=raw_ram):
                run_seq_case(host_avail_gib=16, extra_env={"NV_RS_VM_RAM_MB": raw_ram})
        with self.subTest(raw_ram="4096"), tempfile.TemporaryDirectory() as work:
            scratch = Path(work)
            hs_dir = scratch / "handshake"
            hs_dir.mkdir()
            events = scratch / "events.log"
            env = self._write_mem_budget(scratch, host_avail_gib=16)
            env["NV_RS_VM_RAM_MB"] = "4096"
            env["GUEST_HANDSHAKE_DIR"] = str(hs_dir)
            env["GUEST_EVENTS_FILE"] = str(events)
            res, _ = self.simulate("", extra_args=("--offline", "--jobs", "4"), extra_env=env)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self._assert_parallel_guest_events(hs_dir, events)

        # 4. MemAvailable: 0 does not fall back to MemTotal (32 GiB).
        run_seq_case(host_avail_gib=0, host_total_gib=32)

        # 5. 8-CPU, 8 GiB host shares MEM_GIB between parallel guests (2 GiB) and heavy build (6 GiB -> HEAVY_JOBS=1, KBUILD_JOBS=6).
        run_seq_case(
            host_avail_gib=8,
            extra_args=("--offline", "--jobs", "8"),
            expected_kbuild="6",
            check_events=False,
        )

        # 6. 8-CPU, 3 GiB host reserves 1 GiB for a serial VM, capping KBUILD_JOBS to 2 and running guests sequentially.
        run_seq_case(
            host_avail_gib=3,
            extra_args=("--offline", "--jobs", "8"),
            expected_kbuild="2",
        )

        # 7. Bind mount at /slice dir/job alongside full hierarchy mount at / still enforces /slice dir limit (v2 and v1),
        # including Linux mountinfo escaping for mount points and roots containing spaces.
        def run_bind_case(
            fs_type, opts, lim_file, use_file, cg_line, *, bind_only=False, bind_first=False
        ):
            with tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                bind_mnt = scratch / "bind mount"
                bind_mnt.mkdir(parents=True)
                enc_root = self._encode_mountinfo_path("/slice dir/job")
                enc_bind = self._encode_mountinfo_path(bind_mnt)
                bind_entry = f"49 45 0:30 {enc_root} {enc_bind} rw - {fs_type} {fs_type} {opts}\n"
                if bind_only:
                    (bind_mnt / lim_file).write_text(f"{4 * 1024**3}\n", encoding="utf-8")
                    (bind_mnt / use_file).write_text("0\n", encoding="utf-8")
                    mi_text = bind_entry
                else:
                    full_mnt = scratch / "full mount"
                    (full_mnt / "slice dir/job").mkdir(parents=True)
                    (full_mnt / "slice dir" / lim_file).write_text(f"{4 * 1024**3}\n", encoding="utf-8")
                    (full_mnt / "slice dir" / use_file).write_text("0\n", encoding="utf-8")
                    (full_mnt / "slice dir/job" / lim_file).write_text("max\n", encoding="utf-8")
                    (bind_mnt / lim_file).write_text("max\n", encoding="utf-8")
                    enc_full = self._encode_mountinfo_path(full_mnt)
                    full_entry = f"48 45 0:30 / {enc_full} rw - {fs_type} {fs_type} {opts}\n"
                    mi_text = (bind_entry + full_entry) if bind_first else (full_entry + bind_entry)
                meminfo = scratch / "meminfo"
                meminfo.write_text(f"MemAvailable: {32 * 1048576} kB\n", encoding="utf-8")
                cgroup = scratch / "cgroup"
                cgroup.write_text(cg_line, encoding="utf-8")
                mountinfo = scratch / "mountinfo"
                mountinfo.write_text(mi_text, encoding="utf-8")
                events = scratch / "events.log"
                kj_file = scratch / "kbuild_jobs.txt"
                env = {
                    "_NV_RS_PROC_MEMINFO": str(meminfo),
                    "_NV_RS_PROC_CGROUP": str(cgroup),
                    "_NV_RS_PROC_MOUNTINFO": str(mountinfo),
                    "GUEST_EVENTS_FILE": str(events),
                    "GUEST_KBUILD_JOBS_FILE": str(kj_file),
                }
                if bind_only:
                    no_fallback = str(scratch / "no-fallback")
                    env["_NV_RS_CG2_FALLBACK"] = no_fallback
                    env["_NV_RS_CG1_FALLBACK"] = no_fallback
                res, _ = self.simulate("", extra_args=("--offline", "--jobs", "16"), extra_env=env)
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertEqual(events.read_text(encoding="utf-8").splitlines(), SEQ_GUEST_EVENTS)
                self.assertEqual(kj_file.read_text(encoding="utf-8").splitlines()[0], "3")

        for version, fs_type, opts, lim_file, use_file, cg_line in (
            ("v2", "cgroup2", "rw", "memory.max", "memory.current", "0::/slice dir/job\n"),
            ("v1", "cgroup", "rw,memory", "memory.limit_in_bytes", "memory.usage_in_bytes", "4:memory:/slice dir/job\n"),
        ):
            for bind_first in (False, True):
                with self.subTest(version=version, bind_first=bind_first):
                    run_bind_case(fs_type, opts, lim_file, use_file, cg_line, bind_first=bind_first)

            # Bind-only case: escaped root must match to observe the 4 GiB limit (fallback controlled).
            with self.subTest(version=version, bind_only=True):
                run_bind_case(fs_type, opts, lim_file, use_file, cg_line, bind_only=True)

        # 8. Default 8-CPU, 8 GiB overlap sets CARGO_BUILD_JOBS=6 for each heavy Cargo command, while explicit override is preserved.
        for override, expected in ((None, "6"), ("3", "3")):
            with self.subTest(cargo_override=override), tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                fake_bin = scratch / "bin"
                fake_bin.mkdir()
                _write_exec(fake_bin / "nproc", "#!/bin/sh\necho 8\n")
                cargo_dir = scratch / "cargo_jobs"
                cargo_dir.mkdir()
                env = self._write_mem_budget(scratch, host_avail_gib=8)
                env["HOME"] = str(scratch / "home")
                env["PATH"] = f"{fake_bin}:{os.environ['PATH']}"
                env["CARGO_JOBS_DIR"] = str(cargo_dir)
                if override is not None:
                    env["CARGO_BUILD_JOBS"] = override
                res, _ = self.simulate("", extra_args=("--offline",), extra_env=env)
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertEqual((cargo_dir / "clippy").read_text(encoding="utf-8").strip(), expected)
                self.assertEqual((cargo_dir / "test").read_text(encoding="utf-8").strip(), expected)

    def test_parallel_run_keeps_stderr_open_and_exports_guest_kbuild_jobs(self):
        res_par, _ = self.simulate(
            "",
            extra_args=("--offline", "--jobs", "4"),
            extra_env={"SHA256_STDERR_MARKER": "sha256-stderr-still-open"},
        )
        self.assertEqual(res_par.returncode, 0, res_par.stdout + res_par.stderr)
        self.assertIn("sha256-stderr-still-open", res_par.stderr)

        with tempfile.TemporaryDirectory() as work:
            scratch = Path(work)
            kj_file = scratch / "guest_kbuild_jobs.txt"
            mk_file = scratch / "modules_make_args.txt"
            res_seq, _ = self.simulate(
                "",
                extra_args=("--offline", "--jobs", "1"),
                extra_env={
                    "MAKEFLAGS": r"FOO=bar\ baz -j8",
                    "NV_RS_KBUILD_JOBS": "8",
                    "GUEST_KBUILD_JOBS_FILE": str(kj_file),
                    "MODULES_MAKE_ARGS_FILE": str(mk_file),
                },
            )
            self.assertEqual(res_seq.returncode, 0, res_seq.stdout + res_seq.stderr)
            lines = kj_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(lines[0], "1")
            self.assertEqual(lines[1], r"FOO=bar\ baz -j8")
            mk_lines = mk_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(mk_lines[0], "-j1 modules")
            self.assertEqual(mk_lines[1], r"FOO=bar\ baz -j8")

        for mf in ("-j2", "--jobs=2", "-kj2", "-j 2", "--jobs 2", "-j32 -j2"):
            with self.subTest(makeflags=mf), tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                kj_file = scratch / "guest_kbuild_jobs.txt"
                mk_file = scratch / "modules_make_args.txt"
                caller_env = self._write_mem_budget(scratch, host_avail_gib=4)
                caller_env["NV_RS_KBUILD_JOBS"] = "2"
                caller_env["MAKEFLAGS"] = mf
                caller_env["GUEST_KBUILD_JOBS_FILE"] = str(kj_file)
                caller_env["MODULES_MAKE_ARGS_FILE"] = str(mk_file)
                res_caller, _ = self.simulate(
                    "",
                    extra_args=("--offline", "--jobs", "8"),
                    extra_env=caller_env,
                )
                self.assertEqual(res_caller.returncode, 0, res_caller.stdout + res_caller.stderr)
                caller_lines = kj_file.read_text(encoding="utf-8").splitlines()
                self.assertEqual(caller_lines[0], "2")
                mk_lines = mk_file.read_text(encoding="utf-8").splitlines()
                self.assertEqual(mk_lines[0], "modules")
                self.assertEqual(mk_lines[1], mf)

        for mf in (
            "-j32",
            "--jobs=32",
            "-kj32",
            "-j 32",
            "--jobs 32",
            "-j2 -j32",
            "-j99999999999999999999",
        ):
            with self.subTest(oversized_makeflags=mf), tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                mk_file = scratch / "modules_make_args.txt"
                over_env = self._write_mem_budget(scratch, host_avail_gib=4)
                over_env["MAKEFLAGS"] = mf
                over_env["MODULES_MAKE_ARGS_FILE"] = str(mk_file)
                res_over, _ = self.simulate(
                    "",
                    extra_args=("--offline", "--jobs", "8"),
                    extra_env=over_env,
                )
                self.assertEqual(res_over.returncode, 0, res_over.stdout + res_over.stderr)
                over_lines = mk_file.read_text(encoding="utf-8").splitlines()
                self.assertEqual(over_lines[0], "-j3 modules")
                self.assertEqual(over_lines[1], mf)

        for mf in ("-j", "--jobs", "-kj", "k -j", "-j2 -j"):
            with self.subTest(unlimited_makeflags=mf), tempfile.TemporaryDirectory() as work:
                scratch = Path(work)
                mk_file = scratch / "modules_make_args.txt"
                unlim_env = self._write_mem_budget(scratch, host_avail_gib=4)
                unlim_env["MAKEFLAGS"] = mf
                unlim_env["MODULES_MAKE_ARGS_FILE"] = str(mk_file)
                res_unlim, _ = self.simulate(
                    "",
                    extra_args=("--offline", "--jobs", "8"),
                    extra_env=unlim_env,
                )
                self.assertEqual(res_unlim.returncode, 0, res_unlim.stdout + res_unlim.stderr)
                unlim_lines = mk_file.read_text(encoding="utf-8").splitlines()
                self.assertEqual(unlim_lines[0], "-j3 modules")
                self.assertEqual(unlim_lines[1], mf)

        with tempfile.TemporaryDirectory() as work:
            scratch = Path(work)
            fifo_path = scratch / "jobserver.fifo"
            os.mkfifo(fifo_path)
            fifo_fd = os.open(fifo_path, os.O_RDWR | os.O_NONBLOCK)
            try:
                for mf in (
                    "-j2 --jobserver-auth=3,4",
                    f"-j2 --jobserver-auth=fifo:{fifo_path}",
                    f"--jobserver-auth=fifo:{fifo_path}",
                ):
                    with self.subTest(jobserver_makeflags=mf):
                        mk_file = scratch / "modules_make_args.txt"
                        js_env = self._write_mem_budget(scratch, host_avail_gib=4)
                        js_env["MAKEFLAGS"] = mf
                        js_env["MODULES_MAKE_ARGS_FILE"] = str(mk_file)
                        res_js, _ = self.simulate(
                            "",
                            extra_args=("--offline", "--jobs", "8"),
                            extra_env=js_env,
                        )
                        self.assertEqual(res_js.returncode, 0, res_js.stdout + res_js.stderr)
                        js_lines = mk_file.read_text(encoding="utf-8").splitlines()
                        self.assertEqual(js_lines[0], "-j3 modules")
            finally:
                os.close(fifo_fd)

    def test_host_rlib_dir_propagation_ignores_stderr_warnings(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "tools").mkdir()
            (root / "tools/ensure_host_rlibs.py").write_text("", encoding="utf-8")
            rlib_dir = root / "target/host-rlib/v2-abc"
            rlib_dir.mkdir(parents=True)
            (rlib_dir / "libnv_rs_abi.rlib").write_bytes(b"abi")
            (rlib_dir / "libnv_rs_core.rlib").write_bytes(b"core")

            result, _ = self.simulate(
                "",
                extra_args=("--offline", "--jobs", "4"),
                extra_env={"HOST_RLIB_STUB_DIR": str(rlib_dir)},
                root=root,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("PASS host_rlibs\n", result.stdout)
            self.assertEqual(
                (root / "target/fixture-host-rlib-dir").read_text(encoding="utf-8").strip(),
                str(rlib_dir),
            )

    def test_failed_host_rlibs_skips_dependent_fixtures(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "tools").mkdir()
            (root / "tools/ensure_host_rlibs.py").write_text("", encoding="utf-8")
            (root / "tools/test_gpu_firmware_owner.sh").write_text(". ./tools/host_rlib_env.sh\n", encoding="utf-8")
            (root / "tools/test_lsf_image_owner.sh").write_text(". ./tools/host_rlib_env.sh\n", encoding="utf-8")

            r_host, _ = self.simulate("host_rlibs", extra_args=("--offline", "--jobs", "4"), root=root)
            self.assertEqual(r_host.returncode, 1)
            self.assertIn("FAIL host_rlibs ", r_host.stdout)
            self.assertIn("SKIP test_dma_bridge (host rlibs build failed)\n", r_host.stdout)
            self.assertIn("SKIP test_gpu_firmware_owner (host rlibs build failed)\n", r_host.stdout)
            self.assertIn("SKIP test_lsf_image_owner (host rlibs build failed)\n", r_host.stdout)

    def test_failed_kernel_rlibs_skips_dependent_steps_and_live(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "src/nvidia").mkdir(parents=True)
            (root / "src/nvidia/Makefile").write_text("rlibs:\n\t@:\n", encoding="utf-8")

            r_kern, _ = self.simulate("kernel_rlibs", extra_args=("--jobs", "4"), root=root)
            self.assertEqual(r_kern.returncode, 1)
            self.assertIn("FAIL kernel_rlibs ", r_kern.stdout)
            for dep in ("modules", "audit", "native_codegen", "test_gpu_arch_codegen"):
                self.assertIn(f"SKIP {dep} (kernel rlibs build failed)\n", r_kern.stdout)
            self.assertIn("SKIP live (modules build failed)\n", r_kern.stdout)
            self.assertFalse((root / "target/fixture-live-invoked").exists())

    @staticmethod
    def _is_pid_running(pid):
        st = _read_proc_stat(pid)
        return st is not None and st[0] not in (b"Z", b"X")

    @staticmethod
    def _read_int_file(path):
        if not path.exists():
            return None
        try:
            text = path.read_text(encoding="utf-8").strip()
        except OSError:
            return None
        return int(text) if text.isdigit() else None

    def test_sigterm_terminates_grandchild_processes(self):
        cases = (
            ("/bin/sh", "1", True),
            ("/bin/sh", "4", True),
            ("/bin/bash", "1", True),
            ("/bin/bash", "4", True),
            ("/bin/sh", "1", False),
        )
        for shell, jobs, allow_pgrep in cases:
            with self.subTest(shell=shell, jobs=jobs, allow_pgrep=allow_pgrep), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                pid_file = root / "grandchild.pid"
                extra_env = {"SLOW_GRANDCHILD_PID_FILE": str(pid_file)}
                if not allow_pgrep:
                    # Build a PATH without pgrep to verify the ps/proc fallback.
                    no_pgrep = root / "no_pgrep_bin"
                    _symlink_tools(
                        no_pgrep,
                        ("sh", "bash", "awk", "ps", "cat", "rm", "mkdir", "mktemp", "mkfifo", "rmdir", "grep", "tail", "sleep", "cut", "nproc", "getconf", "touch", "dirname"),
                    )
                    extra_env["PATH"] = str(no_pgrep)
                _, cmd, env = self._prepare_sim(
                    "",
                    extra_env=extra_env,
                    root=root,
                    shell=shell,
                )
                with self._isolated_session(
                    [*cmd, "--offline", "--jobs", jobs],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                ) as proc:
                    grandchild_pid = _wait_until(
                        lambda: self._read_int_file(pid_file), 5.0
                    )
                    self.assertIsNotNone(grandchild_pid, "grandchild process never wrote its PID")
                    proc.send_signal(signal.SIGTERM)
                    proc.wait(timeout=5.0)
                    self.assertEqual(proc.returncode, 143)
                    dead = _wait_until(
                        lambda: not self._is_pid_running(grandchild_pid), 2.0
                    )
                    self.assertTrue(dead, f"grandchild sleep {grandchild_pid} survived SIGTERM")

    def test_headless_dash_setpgid_sigterm_terminates_grandchild(self):
        # Invoke validate_all.sh directly (not sourced) under headless /bin/sh
        # with start_new_session=True (no controlling TTY, no setsid) to exercise
        # the Python setpgid(0, 0) supervisor, including SIGKILL escalation when a
        # descendant ignores SIGTERM.
        cases = (
            ("1", False),
            ("4", False),
            ("1", True),
        )
        for jobs, ignore_term in cases:
            with self.subTest(jobs=jobs, ignore_term=ignore_term), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                pid_file = root / "grandchild.pid"
                guest_body = (
                    '#!/bin/sh\ntrap "" TERM\nsleep 30 &\necho "$!" > "$PID_FILE"\nwait\n'
                    if ignore_term
                    else '#!/bin/sh\nsleep 30 &\necho "$!" > "$PID_FILE"\nwait\n'
                )
                script, env = self._prepare_offline_stub_tree(
                    root, guest_build_body=guest_body
                )
                minimal_bin = root / "minimal_bin"
                _symlink_tools(
                    minimal_bin,
                    ("sh", "awk", "ps", "cat", "rm", "mkdir", "mktemp", "mkfifo", "rmdir", "grep", "tail", "sleep", "cut", "nproc", "getconf", "touch", "dirname", "tr"),
                )
                env["PATH"] = f"{root / 'bin'}:{minimal_bin}"
                env["PID_FILE"] = str(pid_file)
                with self._isolated_session(
                    ["/bin/sh", str(script), "--offline", "--jobs", jobs],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                ) as proc:
                    grandchild_pid = _wait_until(
                        lambda: self._read_int_file(pid_file), 5.0
                    )
                    self.assertIsNotNone(grandchild_pid, "headless grandchild never wrote its PID")
                    # Confirm grandchild is in a dedicated process group distinct from the runner,
                    # while staying in the same session (controlling TTY / sudo timestamp preserved).
                    grandchild_pgid = os.getpgid(grandchild_pid)
                    self.assertNotEqual(grandchild_pgid, proc.pid)
                    self.assertEqual(os.getsid(grandchild_pid), os.getsid(proc.pid))
                    t0 = time.monotonic()
                    proc.send_signal(signal.SIGTERM)
                    proc.wait(timeout=5.0)
                    elapsed = time.monotonic() - t0
                    self.assertEqual(proc.returncode, 143)
                    self.assertLess(elapsed, 4.0)
                    dead = _wait_until(
                        lambda: not self._is_pid_running(grandchild_pid), 2.0
                    )
                    self.assertTrue(dead, f"headless grandchild {grandchild_pid} survived SIGTERM")
                    logs_dir = root / "target/validate-logs"
                    self.assertEqual(list(logs_dir.glob(".sem.*")), [])

    def test_startup_sigterm_and_stopped_launcher_clean_up(self):
        # Test bounded TERM->KILL escalation on the supervisor launcher when:
        # - term_ignored: launcher ignores SIGTERM before Popen
        # - stopped: launcher is SIGSTOPped before Popen
        # - stopped_after_spawn: supervisor is SIGSTOPped after spawning the
        #   worker PGID and a reparented orphan exists inside that child PGID
        for mode in ("term_ignored", "stopped", "stopped_after_spawn"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                pid_file = root / "grandchild.pid"
                wrapper_pid_file = root / "launcher.pid"
                started_marker = root / "launcher.started"
                if mode == "stopped_after_spawn":
                    # Spawn a reparented orphan (ppid=1) inside the worker's dedicated PGID.
                    guest_body = '#!/bin/sh\n( sleep 30 & echo "$!" > "$PID_FILE" )\nsleep 30\n'
                    py_body = (
                        "#!/bin/sh\n"
                        'if [ "${1:-}" != "-c" ]; then exit 0; fi\n'
                        'printf "%s\\n" "$$" > "$WRAPPER_PID_FILE"\n'
                        ': > "$STARTED_MARKER"\n'
                        'exec "$REAL_PYTHON" "$@"\n'
                    )
                else:
                    guest_body = '#!/bin/sh\nsleep 30 &\necho "$!" > "$PID_FILE"\nwait\n'
                    trap_line = 'trap "" TERM\n' if mode == "term_ignored" else ""
                    py_body = (
                        "#!/bin/sh\n"
                        'if [ "${1:-}" != "-c" ]; then exit 0; fi\n'
                        + trap_line
                        + 'printf "%s\\n" "$$" > "$WRAPPER_PID_FILE"\n'
                        + ': > "$STARTED_MARKER"\n'
                        + "sleep 30\n"
                        + "exit 124\n"
                    )
                script, env = self._prepare_offline_stub_tree(
                    root, guest_build_body=guest_body, py_stub_body=py_body
                )
                env["PID_FILE"] = str(pid_file)
                env["WRAPPER_PID_FILE"] = str(wrapper_pid_file)
                env["STARTED_MARKER"] = str(started_marker)
                with self._isolated_session(
                    ["/bin/sh", str(script), "--offline", "--jobs", "1"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                ) as proc:
                    _wait_until(started_marker.exists, 5.0, interval=0.01)
                    self.assertTrue(started_marker.exists(), "launcher wrapper was never invoked")
                    wrapper_pid = self._read_int_file(wrapper_pid_file)
                    self.assertIsNotNone(wrapper_pid, "missing wrapper PID")
                    self.assertTrue(self._is_pid_running(wrapper_pid), "launcher wrapper exited before TERM")
                    grandchild_pid = None
                    if mode == "stopped_after_spawn":
                        grandchild_pid = _wait_until(
                            lambda: self._read_int_file(pid_file), 5.0
                        )
                        self.assertIsNotNone(grandchild_pid, "orphan grandchild never wrote its PID")
                        self.assertNotEqual(os.getpgid(grandchild_pid), proc.pid)
                    if mode in ("stopped", "stopped_after_spawn"):
                        os.kill(wrapper_pid, signal.SIGSTOP)
                        is_stopped = _wait_until(
                            lambda: (st := _read_proc_stat(wrapper_pid)) is not None and st[0] == b"T",
                            2.0,
                            interval=0.01,
                        )
                        self.assertTrue(is_stopped, "launcher did not enter stopped state")
                    t0 = time.monotonic()
                    proc.send_signal(signal.SIGTERM)
                    proc.wait(timeout=6.0)
                    elapsed = time.monotonic() - t0
                    self.assertEqual(proc.returncode, 143)
                    self.assertLess(elapsed, 4.5, f"{mode} launcher delayed TERM cancellation")
                    self.assertTrue(
                        _wait_until(lambda: not self._is_pid_running(wrapper_pid), 2.0),
                        f"startup launcher {wrapper_pid} survived startup SIGTERM",
                    )
                    if mode in ("term_ignored", "stopped"):
                        self.assertFalse(pid_file.exists(), f"{mode} wrapper unexpectedly reached guest build")
                    if grandchild_pid is not None:
                        self.assertTrue(
                            _wait_until(lambda: not self._is_pid_running(grandchild_pid), 2.0),
                            f"orphan grandchild {grandchild_pid} survived supervisor SIGSTOP + SIGTERM",
                        )
                    logs_dir = root / "target/validate-logs"
                    self.assertEqual(list(logs_dir.glob(".sem.*")), [])

    @staticmethod
    def _is_pgid_alive(pgid):
        try:
            os.killpg(pgid, 0)
        except ProcessLookupError:
            return False
        except PermissionError:
            pass
        # Distinguish live (non-zombie) members from a zombie-only process group
        # awaiting reaping by an ancestor or subreaper.
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            st = _read_proc_stat(entry.name)
            if st is not None and st[2] == pgid and st[0] not in (b"Z", b"X"):
                return True
        return False

    @staticmethod
    def _read_recorded_pgid(pgid_file, runner_pid):
        if not pgid_file.exists():
            return None
        try:
            text = pgid_file.read_text(encoding="utf-8").strip()
        except OSError:
            return None
        if not text.isdigit():
            return None
        pgid = int(text)
        if pgid <= 1 or pgid == os.getpgrp() or pgid == runner_pid:
            return None
        return pgid

    def _wait_ready(
        self,
        proc,
        timeout,
        *,
        sup_pid_file=None,
        worker_pgid_file=None,
        stopped_pid_file=None,
        markers=(),
        early_exit_msg="process exited before reaching ready state",
    ):
        sup_pid = None
        worker_pgid = None
        stopped_pid = None

        def ready():
            nonlocal sup_pid, worker_pgid, stopped_pid
            if sup_pid_file is not None and sup_pid is None:
                sup_pid = self._read_int_file(sup_pid_file)
            if worker_pgid_file is not None and worker_pgid is None:
                worker_pgid = self._read_recorded_pgid(worker_pgid_file, proc.pid)
            if stopped_pid_file is not None and stopped_pid is None:
                stopped_pid = self._read_int_file(stopped_pid_file)
            stopped_ok = stopped_pid_file is None or (
                stopped_pid is not None
                and (st := _read_proc_stat(stopped_pid)) is not None
                and st[0] == b"T"
            )
            if (
                (sup_pid_file is None or sup_pid is not None)
                and (worker_pgid_file is None or worker_pgid is not None)
                and stopped_ok
                and all(m.exists() for m in markers)
            ):
                return True
            self.assertIsNone(proc.poll(), early_exit_msg)
            return False

        _wait_until(ready, timeout)
        if sup_pid_file is not None:
            self.assertIsNotNone(sup_pid, "supervisor PID never recorded")
        if worker_pgid_file is not None:
            self.assertIsNotNone(worker_pgid, "worker PGID never recorded")
        for m in markers:
            self.assertTrue(m.exists(), f"marker never created: {m}")
        if stopped_pid_file is not None:
            self.assertIsNotNone(stopped_pid, "pre-exec child never recorded PID")
            st = _read_proc_stat(stopped_pid)
            self.assertTrue(
                st is not None and st[0] == b"T",
                "pre-exec child never entered stopped state T",
            )
        return sup_pid, worker_pgid, stopped_pid

    @staticmethod
    def _prepare_offline_stub_tree(
        root,
        make_body=None,
        guest_build_body=None,
        initramfs_body=None,
        sudo_body=None,
        py_stub_body=None,
        record_sup_pid=None,
    ):
        script = root / "tools/validate_all.sh"
        script.parent.mkdir(parents=True)
        shutil.copyfile(SCRIPT, script)
        (root / "tools/vm").mkdir(parents=True)
        for rel in (
            "tools/test_file_cleanup.sh",
            "tools/test_device_software.sh",
            "tools/test_software_manager.sh",
            "tools/test_timeout_runtime.sh",
            "tools/test_pf_software.sh",
            "tools/test_dma_bridge.sh",
            "tools/test_clock_store.sh",
            "tools/test_gpu_registry.sh",
            "tools/test_pci_bridge.sh",
            "tools/test_registry_bridge.sh",
            "tools/test_rom_capture_bridge.sh",
            "tools/test_system_memory_bridge.sh",
            "tools/test_thread_state_bridge.sh",
            "tools/test_wpr_shadow_owner.sh",
            "tools/test_native_compute.sh",
            "tools/test_kernel_unit.sh",
            "tools/test_gpu_arch_codegen.sh",
        ):
            _write_exec(root / rel, "#!/bin/sh\nexit 0\n")
        _write_exec(
            root / "tools/vm/build_guest_test.sh",
            guest_build_body or "#!/bin/sh\nexit 0\n",
        )
        _write_exec(
            root / "tools/vm/build_initramfs.sh",
            initramfs_body or "#!/bin/sh\nexit 0\n",
        )
        bin_dir = root / "bin"
        bin_dir.mkdir()
        for name in ("cargo", "bash", "modinfo", "sha256sum"):
            _write_exec(bin_dir / name, "#!/bin/sh\nexit 0\n")
        _write_exec(bin_dir / "sudo", sudo_body or "#!/bin/sh\nexit 0\n")
        _write_exec(bin_dir / "make", make_body or "#!/bin/sh\nexit 0\n")
        if py_stub_body is None and record_sup_pid is not None:
            py_stub_body = (
                "#!/bin/sh\n"
                'if [ "${1:-}" = "-c" ]; then\n'
                '  printf "%s\\n" "$$" > "$SUPERVISOR_PID_FILE"\n'
                '  exec "$REAL_PYTHON" "$@"\n'
                "fi\n"
                "exit 0\n"
            )
        _write_exec(
            bin_dir / "python3",
            py_stub_body
            or '#!/bin/sh\nif [ "${1:-}" = "-c" ]; then exec "$REAL_PYTHON" "$@"; fi\nexit 0\n',
        )
        env = _clean_env(
            drop=(
                "NV_RS_SKIP_LIVE",
                "NV_RS_STOCK_KMODS_DIR",
                "NV_RS_VALIDATE_JOBS",
                "NV_RS_VALIDATE_HEAVY_JOBS",
                "NV_RS_KBUILD_JOBS",
                "MAKEFLAGS",
            ),
            HOME=str(root / "home"),
            PATH=f"{bin_dir}:{os.environ['PATH']}",
            ROOT_DIR=str(root),
            REAL_PYTHON=sys.executable,
        )
        if record_sup_pid is not None:
            env["SUPERVISOR_PID_FILE"] = str(record_sup_pid)
        return script, env

    def test_foreground_tostop_tty_relays_stdout_and_stderr_without_stalling(self):
        # Under stty tostop, a background-PGID worker writing directly to its
        # controlling TTY receives SIGTTOU and stops. Verify _PGID_SUPERVISOR
        # relays stdout and stderr separately through the foreground group
        # while keeping the worker in a dedicated PGID.
        cases = (
            ("merged_ok", False, False),
            ("merged_stderr", True, False),
            ("split_stderr_pty", True, True),
        )
        for label, emit_stderr, split_stdout in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                worker_pgid_file = root / "worker.pgid"
                make_lines = [
                    "#!/bin/sh",
                    'if [ ! -f "$WORKER_PGID_FILE" ]; then ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"; fi',
                ]
                if emit_stderr:
                    # Force `: >"$MODULES_OK"` to fail so the worker itself
                    # emits its stderr error line at run_modules_step.
                    make_lines.append(
                        'case "$*" in *modules) mkdir -p "$ROOT_DIR/target/validate-logs/.modules.ok.$RUNNER_PID" ;; esac'
                    )
                make_lines.append("exit 0")
                script, env = self._prepare_offline_stub_tree(
                    root, make_body="\n".join(make_lines) + "\n"
                )
                env["WORKER_PGID_FILE"] = str(worker_pgid_file)
                master_fd, slave_fd = pty.openpty()
                proc = None
                worker_pgid = None
                pty_out = bytearray()
                stdout_out = bytearray()

                def drain_open_fds(open_fds, timeout_ms):
                    if not open_fds:
                        return False
                    poller = select.poll()
                    for fd in open_fds:
                        poller.register(fd, select.POLLIN | select.POLLHUP | select.POLLERR)
                    try:
                        events = poller.poll(timeout_ms)
                    except InterruptedError:
                        return False
                    if not events:
                        return False
                    got_data = False
                    for fd, _ev in events:
                        buf = open_fds.get(fd)
                        if buf is None:
                            continue
                        try:
                            chunk = os.read(fd, 65536)
                        except BlockingIOError:
                            continue
                        except OSError:
                            open_fds.pop(fd, None)
                            continue
                        if not chunk:
                            open_fds.pop(fd, None)
                            continue
                        buf.extend(chunk)
                        got_data = True
                    return got_data

                try:
                    attrs = termios.tcgetattr(slave_fd)
                    attrs[3] |= termios.TOSTOP
                    termios.tcsetattr(slave_fd, termios.TCSANOW, attrs)
                    os.set_blocking(master_fd, False)

                    def setup_ctty():
                        os.setsid()
                        fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)
                        os.tcsetpgrp(slave_fd, os.getpid())

                    with self._isolated_session(
                        [
                            "/bin/sh",
                            "-c",
                            'export RUNNER_PID=$$; exec /bin/sh "$1" --offline --jobs 1',
                            "_",
                            str(script),
                        ],
                        env=env,
                        stdin=slave_fd,
                        stdout=subprocess.PIPE if split_stdout else slave_fd,
                        stderr=slave_fd,
                        start_new_session=False,
                        preexec_fn=setup_ctty,
                    ) as proc:
                        os.close(slave_fd)
                        slave_fd = -1
                        open_fds = {master_fd: pty_out}
                        if split_stdout and proc.stdout is not None:
                            os.set_blocking(proc.stdout.fileno(), False)
                            open_fds[proc.stdout.fileno()] = stdout_out
                        deadline = time.monotonic() + 10.0
                        while time.monotonic() < deadline:
                            drain_open_fds(open_fds, 50)
                            if proc.poll() is not None:
                                drain_end = time.monotonic() + 0.5
                                while open_fds and time.monotonic() < drain_end:
                                    if not drain_open_fds(open_fds, 50):
                                        break
                                break
                        self.assertIsNotNone(
                            proc.poll(),
                            f"foreground validate_all stalled under stty tostop; partial PTY: {pty_out.decode('utf-8', 'replace')!r}",
                        )
                        worker_pgid = self._read_recorded_pgid(worker_pgid_file, proc.pid)
                        self.assertIsNotNone(worker_pgid, "worker never recorded a dedicated PGID")
                        self.assertTrue(
                            _wait_until(lambda: not self._is_pgid_alive(worker_pgid), 2.0),
                            f"worker PGID {worker_pgid} survived runner exit",
                        )
                        pty_text = pty_out.decode("utf-8", "replace")
                        if split_stdout:
                            stdout_text = stdout_out.decode("utf-8", "replace")
                            self.assertNotEqual(proc.returncode, 0)
                            self.assertIn("FAIL modules ", stdout_text)
                            self.assertNotIn("PASS modules", stdout_text)
                            self.assertNotIn("PASS modules", pty_text)
                            self.assertNotIn("FAIL modules ", pty_text)
                            self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)", stdout_text)
                            self.assertTrue(
                                "error: unable to write" in pty_text
                                or "cannot create" in pty_text,
                                pty_text,
                            )
                            self.assertNotIn("error: unable to write", stdout_text)
                            self.assertNotIn("cannot create", stdout_text)
                        elif emit_stderr:
                            self.assertNotEqual(proc.returncode, 0)
                            self.assertIn("FAIL modules ", pty_text)
                            self.assertNotIn("PASS modules", pty_text)
                            self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)", pty_text)
                            self.assertTrue(
                                "error: unable to write" in pty_text
                                or "cannot create" in pty_text,
                                pty_text,
                            )
                        else:
                            self.assertEqual(proc.returncode, 0, pty_text)
                            self.assertIn("PASS modules", pty_text)
                            self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)", pty_text)
                finally:
                    if slave_fd >= 0:
                        os.close(slave_fd)
                    os.close(master_fd)

    def test_supervisor_cancels_when_stdout_pipe_full_and_handles_high_fds(self):
        # 1. Full unread destination stdout pipe must not block SIGTERM
        # cancellation or stderr forwarding.
        with self.subTest(case="full_stdout_pipe_cancellation"), tempfile.TemporaryDirectory() as work:
            root = Path(work)
            pid_file = root / "grandchild.pid"
            worker_pgid_file = root / "worker.pgid"
            script, env = self._prepare_offline_stub_tree(
                root,
                make_body=(
                    "#!/bin/sh\n"
                    'if [ ! -f "$WORKER_PGID_FILE" ]; then ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"; fi\n'
                    'case "$*" in *modules) mkdir -p "$ROOT_DIR/target/validate-logs/.modules.ok.$RUNNER_PID" ;; esac\n'
                    "exit 0\n"
                ),
                initramfs_body=(
                    "#!/bin/sh\n"
                    'if [ ! -f "$WORKER_PGID_FILE" ]; then ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"; fi\n'
                    'sleep 30 &\necho "$!" > "$PID_FILE"\nwait\n'
                ),
            )
            env["PID_FILE"] = str(pid_file)
            env["WORKER_PGID_FILE"] = str(worker_pgid_file)
            r_out, w_out = os.pipe()
            stderr_buf = bytearray()

            def drain_stderr(proc, timeout_ms):
                if proc.stderr is None:
                    return
                fd = proc.stderr.fileno()
                poller = select.poll()
                poller.register(fd, select.POLLIN | select.POLLHUP | select.POLLERR)
                try:
                    ev = poller.poll(timeout_ms)
                except InterruptedError:
                    return
                if not ev:
                    return
                try:
                    chunk = os.read(fd, 65536)
                except (BlockingIOError, OSError):
                    return
                if chunk:
                    stderr_buf.extend(chunk)

            try:
                _fill_pipe(w_out, b"X")
                with self._isolated_session(
                    [
                        "/bin/sh",
                        "-c",
                        'export RUNNER_PID=$$; exec /bin/sh "$1" --offline --jobs 4',
                        "_",
                        str(script),
                    ],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=w_out,
                    stderr=subprocess.PIPE,
                ) as proc:
                    os.close(w_out)
                    w_out = -1
                    if proc.stderr is not None:
                        os.set_blocking(proc.stderr.fileno(), False)
                    grandchild_pid = None
                    got_stderr_marker = False
                    deadline = time.monotonic() + 6.0
                    while time.monotonic() < deadline:
                        drain_stderr(proc, 20)
                        err_text = stderr_buf.decode("utf-8", "replace")
                        if "error: unable to write" in err_text or "cannot create" in err_text:
                            got_stderr_marker = True
                        if grandchild_pid is None:
                            grandchild_pid = self._read_int_file(pid_file)
                        if grandchild_pid is not None and got_stderr_marker:
                            break
                    self.assertTrue(
                        got_stderr_marker,
                        f"worker stderr marker never arrived while stdout pipe was full: {stderr_buf.decode('utf-8', 'replace')!r}",
                    )
                    self.assertIsNotNone(grandchild_pid, "grandchild never started with full stdout pipe")
                    grandchild_pgid = os.getpgid(grandchild_pid)
                    self.assertNotEqual(grandchild_pgid, proc.pid)
                    t0 = time.monotonic()
                    proc.send_signal(signal.SIGTERM)
                    proc.wait(timeout=6.0)
                    elapsed = time.monotonic() - t0
                    self.assertEqual(proc.returncode, 143)
                    self.assertLess(elapsed, 4.0, f"full stdout pipe stalled SIGTERM cancellation ({elapsed:.2f}s)")
                    dead = _wait_until(
                        lambda: not self._is_pgid_alive(grandchild_pgid) and not self._is_pid_running(grandchild_pid),
                        2.0,
                    )
                    self.assertTrue(dead)
                    self.assertFalse(
                        self._is_pid_running(grandchild_pid),
                        f"grandchild {grandchild_pid} survived full-pipe SIGTERM",
                    )
                    self.assertFalse(
                        self._is_pgid_alive(grandchild_pgid),
                        f"worker PGID {grandchild_pgid} survived full-pipe SIGTERM",
                    )
            finally:
                if w_out >= 0:
                    os.close(w_out)
                os.close(r_out)

        # 2. High-numbered pipe descriptors (>= 1024) must work cleanly via poll().
        soft_nofile, _ = resource.getrlimit(resource.RLIMIT_NOFILE)
        if soft_nofile > 1050:
            with self.subTest(case="high_numbered_fds"), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                pipe_fd_file = root / "supervisor_pipe.fd"
                script, env = self._prepare_offline_stub_tree(
                    root,
                    py_stub_body=(
                        "#!/bin/sh\n"
                        'if [ "${1:-}" = "-c" ]; then\n'
                        '  exec "$REAL_PYTHON" -c \'\n'
                        "import os, sys\n"
                        "r, w = os.pipe()\n"
                        'with open(os.environ["PIPE_FD_FILE"], "w", encoding="utf-8") as f:\n'
                        '    f.write(f"{r}\\n")\n'
                        "os.close(r)\n"
                        "os.close(w)\n"
                        "os.execv(sys.executable, [sys.executable, *sys.argv[1:]])\n"
                        '\' "$@"\n'
                        "fi\n"
                        "exit 0\n"
                    ),
                )
                env["PIPE_FD_FILE"] = str(pipe_fd_file)
                wrapper_code = (
                    "import os, sys\n"
                    "null_fd = os.open(os.devnull, os.O_RDONLY)\n"
                    "os.set_inheritable(null_fd, True)\n"
                    "for target in range(3, 1025):\n"
                    "    if target == null_fd:\n"
                    "        continue\n"
                    "    try:\n"
                    "        os.fstat(target)\n"
                    "    except OSError:\n"
                    "        os.dup2(null_fd, target, inheritable=True)\n"
                    "os.execv('/bin/sh', ['/bin/sh', sys.argv[1], '--offline', '--jobs', '1'])\n"
                )
                with self._isolated_session(
                    [sys.executable, "-c", wrapper_code, str(script)],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                ) as proc:
                    out_b, err_b = proc.communicate(timeout=10.0)
                    out_text = out_b.decode("utf-8", "replace")
                    err_text = err_b.decode("utf-8", "replace")
                    self.assertEqual(proc.returncode, 0, out_text + err_text)
                    self.assertIn("PASS modules", out_text)
                    self.assertTrue(pipe_fd_file.exists(), "supervisor never recorded its pipe fd")
                    recorded_fd = int(pipe_fd_file.read_text(encoding="utf-8").strip())
                    self.assertGreater(
                        recorded_fd,
                        1023,
                        f"expected supervisor worker pipe fd > 1023, got {recorded_fd}",
                    )

    def test_relay_setup_failure_diagnostic_write_is_nonblocking(self):
        supervisor_code = _extract_pgid_supervisor()

        harness_code = (
            "import os, select, sys, threading\n"
            "orig_fork = os.fork\n"
            "def wrapped_fork():\n"
            "    pid = orig_fork()\n"
            "    if pid > 0:\n"
            '        pgid_file = os.environ.get("WORKER_PGID_FILE")\n'
            "        if pgid_file:\n"
            '            with open(pgid_file, "w", encoding="utf-8") as f:\n'
            '                f.write(f"{pid}\\n")\n'
            "    return pid\n"
            "os.fork = wrapped_fork\n"
            "orig_start = threading.Thread.start\n"
            "start_calls = [0]\n"
            "def failing_start(self):\n"
            "    start_calls[0] += 1\n"
            "    if start_calls[0] == 2:\n"
            '        raise RuntimeError("simulated thread limit")\n'
            "    return orig_start(self)\n"
            "threading.Thread.start = failing_start\n"
            "orig_open = os.open\n"
            'race_marker = os.environ.get("RACE_MARKER_FILE")\n'
            'race_fill_path = os.environ.get("RACE_FILL_PATH", "/proc/self/fd/1")\n'
            'force_eacces = os.environ.get("FORCE_PROC_FD_EACCES") == "1"\n'
            'page_size = os.sysconf("SC_PAGE_SIZE")\n'
            "race_fired = [False]\n"
            "def fire_race_fill():\n"
            "    if not race_marker or race_fired[0]:\n"
            "        return\n"
            "    race_fired[0] = True\n"
            "    filled = 0\n"
            "    ffd = orig_open(race_fill_path, os.O_WRONLY | os.O_NONBLOCK)\n"
            "    try:\n"
            "        while True:\n"
            "            try:\n"
            '                filled += os.write(ffd, b"R" * page_size)\n'
            "            except BlockingIOError:\n"
            "                break\n"
            "    finally:\n"
            "        os.close(ffd)\n"
            '    with open(race_marker, "w", encoding="utf-8") as f:\n'
            '        f.write(f"filled={filled}\\n")\n'
            "def wrapped_open(path, flags, *args, **kwargs):\n"
            '    if path == "/proc/self/fd/2" and force_eacces:\n'
            '        raise PermissionError(13, "Permission denied")\n'
            "    fd = orig_open(path, flags, *args, **kwargs)\n"
            '    if path == "/proc/self/fd/2":\n'
            "        fire_race_fill()\n"
            "    return fd\n"
            "os.open = wrapped_open\n"
            "orig_poll = select.poll\n"
            "class WrappedPoll:\n"
            "    def __init__(self):\n"
            "        self._p = orig_poll()\n"
            "        self._watch_stderr = False\n"
            "    def register(self, fd, *args, **kwargs):\n"
            "        if fd == 2:\n"
            "            self._watch_stderr = True\n"
            "        return self._p.register(fd, *args, **kwargs)\n"
            "    def poll(self, *args, **kwargs):\n"
            "        ev = self._p.poll(*args, **kwargs)\n"
            "        if self._watch_stderr and ev and (ev[0][1] & select.POLLOUT):\n"
            "            fire_race_fill()\n"
            "        return ev\n"
            "    def __getattr__(self, name):\n"
            "        return getattr(self._p, name)\n"
            "select.poll = WrappedPoll\n"
            'code = open(os.environ["SUPERVISOR_CODE_FILE"], encoding="utf-8").read()\n'
            'exec(compile(code, "<supervisor>", "exec"), {"__name__": "__main__"})\n'
        )

        def fill_pipe_leave_one_page(r_fd, w_fd, fill_byte):
            page_size = os.sysconf("SC_PAGE_SIZE")
            _fill_pipe(w_fd, fill_byte, chunk_size=page_size)
            # Drain one full system page so Linux frees a pipe buffer on both
            # 4 KiB and 64 KiB kernels and POLLOUT is restored before launch.
            drained = 0
            while drained < page_size:
                chunk = os.read(r_fd, page_size - drained)
                self.assertGreater(len(chunk), 0, "unexpected EOF while draining pipe")
                drained += len(chunk)
            poller = select.poll()
            poller.register(w_fd, select.POLLOUT)
            ev = poller.poll(0)
            self.assertTrue(
                bool(ev and (ev[0][1] & select.POLLOUT)),
                f"pipe write end not POLLOUT after draining {page_size} bytes: {ev!r}",
            )
            return page_size

        def assert_worker_reaped(pgid_file, runner_pid, label):
            pgid = self._read_recorded_pgid(pgid_file, runner_pid)
            self.assertIsNotNone(pgid, f"worker PGID was never recorded ({label})")
            self.assertTrue(
                _wait_until(lambda: not self._is_pgid_alive(pgid), 2.0),
                f"worker PGID {pgid} survived {label}",
            )
            return pgid

        def clean_supervisor_env(code_file, pgid_file):
            return _clean_env(
                drop=("RACE_MARKER_FILE", "RACE_FILL_PATH", "FORCE_PROC_FD_EACCES"),
                SUPERVISOR_CODE_FILE=str(code_file),
                WORKER_PGID_FILE=str(pgid_file),
            )

        def run_shared_pipe_case(label, *, fill_race, force_eacces):
            with self.subTest(case=label), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                code_file = root / "supervisor.py"
                code_file.write_text(supervisor_code, encoding="utf-8")
                pgid_file = root / "worker.pgid"
                race_marker = root / "race.marker"
                r_shared, w_shared = os.pipe()
                try:
                    env = clean_supervisor_env(code_file, pgid_file)
                    if fill_race:
                        page_size = fill_pipe_leave_one_page(r_shared, w_shared, b"X")
                        env["RACE_MARKER_FILE"] = str(race_marker)
                        env["RACE_FILL_PATH"] = "/proc/self/fd/1"
                    if force_eacces:
                        env["FORCE_PROC_FD_EACCES"] = "1"
                    t0 = time.monotonic()
                    with self._isolated_session(
                        [sys.executable, "-c", harness_code, "/bin/sh", "-c", "sleep 30"],
                        env=env,
                        stdin=subprocess.DEVNULL,
                        stdout=w_shared,
                        stderr=w_shared,
                    ) as proc:
                        proc.wait(timeout=4.0)
                        elapsed = time.monotonic() - t0
                        self.assertEqual(proc.returncode, 2)
                        self.assertTrue(os.get_blocking(w_shared), "inherited shared pipe blocking flag was mutated")
                        if fill_race:
                            self.assertLess(elapsed, 2.0, f"{label} blocked on racing pipe ({elapsed:.2f}s)")
                            self.assertTrue(race_marker.exists(), "concurrent fill race hook never fired")
                            marker_text = race_marker.read_text(encoding="utf-8").strip()
                            self.assertTrue(marker_text.startswith("filled="), marker_text)
                            self.assertGreaterEqual(int(marker_text.split("=", 1)[1]), page_size, marker_text)
                        else:
                            os.close(w_shared)
                            w_shared = -1
                            diag = os.read(r_shared, 4096).decode("utf-8", "replace")
                            self.assertIn("error: failed to start output relay: simulated thread limit", diag)
                        assert_worker_reaped(pgid_file, proc.pid, label)
                finally:
                    if w_shared >= 0:
                        os.close(w_shared)
                    os.close(r_shared)

        # 1. Shared stdout/stderr pipe filled concurrently right before the
        # diagnostic write (both normal /proc/self/fd/2 and EACCES fallback).
        for label, force_eacces in (
            ("shared_pipe_filled_in_race", False),
            ("reopen_eacces_pipe_filled_in_race", True),
        ):
            run_shared_pipe_case(label, fill_race=True, force_eacces=force_eacces)

        # 2. Writable controls (both normal and EACCES reopen fallback) preserve
        # the setup diagnostic and exit 2 without inheriting ambient race vars.
        for label, force_eacces in (
            ("writable_shared_pipe_emits_diagnostic", False),
            ("reopen_eacces_writable_pipe_preserves_diagnostic", True),
        ):
            run_shared_pipe_case(label, fill_race=False, force_eacces=force_eacces)

        # 3. Full validate_all.sh runner on a fresh checkout (no pre-created
        # test.log) must return setup failure exit 2 without running summary or
        # hanging on grep writing to the full stderr pipe.
        with self.subTest(case="validate_all_runner_stderr_race"), tempfile.TemporaryDirectory() as work:
            root = Path(work)
            pgid_file = root / "worker.pgid"
            race_marker = root / "race.marker"
            harness_file = root / "harness.py"
            harness_file.write_text(harness_code, encoding="utf-8")
            script, env = self._prepare_offline_stub_tree(
                root,
                py_stub_body=(
                    "#!/bin/sh\n"
                    'if [ "${1:-}" = "-c" ]; then\n'
                    '  printf "%s" "$2" > "$SUPERVISOR_CODE_FILE"\n'
                    "  shift 2\n"
                    '  exec "$REAL_PYTHON" "$HARNESS_FILE" "$@"\n'
                    "fi\n"
                    "exit 0\n"
                ),
            )
            # Block the Cargo track at clippy until the supervisor terminates
            # the worker so scheduler timing cannot reach cargo test and create
            # test.log before the injected second relay-start failure.
            _write_exec(
                root / "bin/cargo",
                '#!/bin/sh\nif [ "${1:-}" = "clippy" ]; then sleep 30; fi\nexit 0\n',
            )
            env.pop("FORCE_PROC_FD_EACCES", None)
            env["WORKER_PGID_FILE"] = str(pgid_file)
            env["RACE_MARKER_FILE"] = str(race_marker)
            env["RACE_FILL_PATH"] = "/proc/self/fd/2"
            env["HARNESS_FILE"] = str(harness_file)
            env["SUPERVISOR_CODE_FILE"] = str(root / "supervisor_arg.py")
            r_err, w_err = os.pipe()
            try:
                page_size = fill_pipe_leave_one_page(r_err, w_err, b"E")
                t0 = time.monotonic()
                with self._isolated_session(
                    ["/bin/sh", str(script), "--offline", "--jobs", "1"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=w_err,
                ) as proc:
                    out, _ = proc.communicate(timeout=6.0)
                    elapsed = time.monotonic() - t0
                    out_text = out.decode("utf-8", "replace")
                    self.assertEqual(proc.returncode, 2, out_text)
                    self.assertFalse((root / "target/validate-logs/test.log").exists())
                    self.assertNotIn("tests passed", out_text)
                    self.assertLess(elapsed, 4.0, f"validate_all.sh blocked on racing stderr ({elapsed:.2f}s)")
                    self.assertTrue(os.get_blocking(w_err), "inherited stderr pipe blocking flag was mutated")
                    self.assertTrue(race_marker.exists(), "concurrent fill race hook never fired")
                    marker_text = race_marker.read_text(encoding="utf-8").strip()
                    self.assertGreaterEqual(int(marker_text.split("=", 1)[1]), page_size, marker_text)
                    assert_worker_reaped(pgid_file, proc.pid, "validate_all.sh relay failure")
            finally:
                os.close(w_err)
                os.close(r_err)

        # 4. Pre-exec marker setup failure must not block on a full unread stderr
        # pipe, while still emitting the diagnostic when stderr is writable.
        for label, fill_stderr in (
            ("preexec_marker_failure_full_stderr", True),
            ("preexec_marker_failure_writable_stderr", False),
        ):
            with self.subTest(case=label), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                r_err, w_err = os.pipe()
                try:
                    if fill_stderr:
                        _fill_pipe(w_err, b"F", chunk_size=os.sysconf("SC_PAGE_SIZE"))
                    env = _clean_env(
                        _NV_RS_W_PGID_FILE=str(root / "missing_dir/worker.pgid"),
                    )
                    t0 = time.monotonic()
                    with self._isolated_session(
                        [sys.executable, "-c", supervisor_code, "/bin/sh", "-c", "exit 0"],
                        env=env,
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL,
                        stderr=w_err,
                    ) as proc:
                        proc.wait(timeout=4.0)
                        elapsed = time.monotonic() - t0
                        self.assertEqual(proc.returncode, 2)
                        self.assertLess(elapsed, 2.0, f"{label} blocked on stderr ({elapsed:.2f}s)")
                        self.assertTrue(os.get_blocking(w_err), "inherited stderr blocking flag was mutated")
                        os.close(w_err)
                        w_err = -1
                        if not fill_stderr:
                            diag = os.read(r_err, 4096).decode("utf-8", "replace")
                            self.assertIn("error: failed to enter dedicated process group:", diag)
                finally:
                    if w_err >= 0:
                        os.close(w_err)
                    os.close(r_err)

    def test_killed_supervisor_after_modules_ok_does_not_run_live(self):
        cases = (
            ("term_descendant", False),
            ("term_ignoring_descendant_kill_escalation", True),
        )
        for label, ignore_term in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                sup_pid_file = root / "supervisor.pid"
                worker_pgid_file = root / "worker.pgid"
                ready_file = root / "descendant.ready"
                term_marker = root / "descendant.term"
                live_marker = root / "live.ran"
                if ignore_term:
                    initramfs_body = (
                        "#!/bin/sh\n"
                        "trap '' TERM\n"
                        'ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"\n'
                        ': > "$READY_FILE"\n'
                        "while :; do sleep 30; done\n"
                    )
                else:
                    initramfs_body = (
                        "#!/bin/sh\n"
                        'trap \': > "$TERM_MARKER"; kill $! 2>/dev/null || true; exit 0\' TERM\n'
                        'ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"\n'
                        ': > "$READY_FILE"\n'
                        "sleep 30 &\n"
                        "wait\n"
                    )
                script, env = self._prepare_offline_stub_tree(
                    root,
                    initramfs_body=initramfs_body,
                    sudo_body='#!/bin/sh\n: > "$LIVE_MARKER"\nexit 0\n',
                    record_sup_pid=sup_pid_file,
                )
                compat_bin = root / "target/compat32-rust-driver"
                compat_bin.parent.mkdir(parents=True, exist_ok=True)
                _write_exec(compat_bin, "#!/bin/sh\nexit 0\n")
                env["WORKER_PGID_FILE"] = str(worker_pgid_file)
                env["READY_FILE"] = str(ready_file)
                env["TERM_MARKER"] = str(term_marker)
                env["LIVE_MARKER"] = str(live_marker)

                with self._isolated_session(
                    ["/bin/sh", str(script), "--jobs", "2"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                ) as proc:
                    modules_ok = root / f"target/validate-logs/.modules.ok.{proc.pid}"
                    sup_pid, worker_pgid, _ = self._wait_ready(
                        proc,
                        8.0,
                        sup_pid_file=sup_pid_file,
                        worker_pgid_file=worker_pgid_file,
                        markers=(ready_file, modules_ok),
                        early_exit_msg="validate_all.sh exited before supervisor was killed",
                    )

                    os.kill(sup_pid, signal.SIGKILL)
                    out, err = proc.communicate(timeout=6.0)
                    out_text = out.decode("utf-8", "replace")
                    err_text = err.decode("utf-8", "replace")
                    self.assertEqual(proc.returncode, 137, out_text + err_text)
                    if not ignore_term:
                        self.assertTrue(
                            term_marker.exists(),
                            f"cooperative cleanup did not send TERM before exit ({label})",
                        )
                    self.assertFalse(
                        self._is_pgid_alive(worker_pgid),
                        f"worker PGID {worker_pgid} survived supervisor failure before teardown ({label})",
                    )
                    self.assertFalse(live_marker.exists(), "live step ran after supervisor was killed")
                    self.assertNotIn("PASS live", out_text)
                    self.assertNotIn("FAIL live", out_text)
                    self.assertNotIn("tests passed", out_text)
                    self.assertFalse(modules_ok.exists(), ".modules.ok marker was not cleaned up")
                    self.assertFalse(
                        (root / f"target/validate-logs/.offline.done.{proc.pid}").exists(),
                        ".offline.done marker was not cleaned up",
                    )
                    self.assertFalse(
                        (root / f"target/validate-logs/.worker.pgid.{proc.pid}").exists(),
                        ".worker.pgid marker was not cleaned up",
                    )
                    self.assertFalse(
                        (root / f"target/validate-logs/.worker.pgid.{proc.pid}.tmp").exists(),
                        ".worker.pgid tmp marker was not cleaned up",
                    )

    def test_killed_compat32_supervisor_stops_worker_group(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            compat_sup_pid_file = root / "compat_sup.pid"
            compat_pgid_file = root / "compat_worker.pgid"
            compat_ready_file = root / "compat_worker.ready"
            live_marker = root / "live.ran"
            script, env = self._prepare_offline_stub_tree(
                root,
                sudo_body='#!/bin/sh\n: > "$LIVE_MARKER"\nexit 0\n',
                py_stub_body=(
                    "#!/bin/sh\n"
                    'if [ "${1:-}" = "-c" ]; then\n'
                    '  case "$*" in\n'
                    '    *build_compat32_probe.py*) printf "%s\\n" "$$" > "$COMPAT_SUP_PID_FILE" ;;\n'
                    "  esac\n"
                    '  exec "$REAL_PYTHON" "$@"\n'
                    "fi\n"
                    'case "${1:-}" in\n'
                    "  *build_compat32_probe.py*)\n"
                    "    trap '' TERM\n"
                    '    ps -o pgid= -p $$ | tr -d "[:space:]" > "$COMPAT_PGID_FILE"\n'
                    '    : > "$COMPAT_READY_FILE"\n'
                    "    sleep 30\n"
                    '    : > "$ROOT_DIR/target/compat32-rust-driver"\n'
                    "    exit 0\n"
                    "    ;;\n"
                    "esac\n"
                    "exit 0\n"
                ),
            )
            env["COMPAT_SUP_PID_FILE"] = str(compat_sup_pid_file)
            env["COMPAT_PGID_FILE"] = str(compat_pgid_file)
            env["COMPAT_READY_FILE"] = str(compat_ready_file)
            env["LIVE_MARKER"] = str(live_marker)

            with self._isolated_session(
                ["/bin/sh", str(script), "--jobs", "1"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                sup_pid, compat_pgid, _ = self._wait_ready(
                    proc,
                    8.0,
                    sup_pid_file=compat_sup_pid_file,
                    worker_pgid_file=compat_pgid_file,
                    markers=(compat_ready_file,),
                    early_exit_msg="validate_all.sh exited before compat32 supervisor was killed",
                )

                os.kill(sup_pid, signal.SIGKILL)
                out, err = proc.communicate(timeout=6.0)
                out_text = out.decode("utf-8", "replace")
                err_text = err.decode("utf-8", "replace")
                self.assertNotEqual(proc.returncode, 0, out_text + err_text)
                self.assertIn("FAIL compat32_build", out_text)
                self.assertIn("SKIP live (compat32 probe build failed)", out_text)
                self.assertFalse(
                    self._is_pgid_alive(compat_pgid),
                    f"compat32 worker PGID {compat_pgid} survived supervisor failure before teardown",
                )
                self.assertFalse(live_marker.exists(), "live step ran after compat32 supervisor died")
                self.assertFalse((root / "target/compat32-rust-driver").exists())
                self.assertFalse(
                    (root / f"target/validate-logs/.worker.pgid.{proc.pid}").exists(),
                    ".worker.pgid marker was not cleaned up after compat32_build",
                )
                self.assertFalse(
                    (root / f"target/validate-logs/.worker.pgid.{proc.pid}.tmp").exists(),
                    ".worker.pgid tmp marker was not cleaned up after compat32_build",
                )

    def test_surviving_descendant_drained_on_normal_failure_exit(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            stray_pid_file = root / "stray.pid"
            worker_pgid_file = root / "worker.pgid"
            script, env = self._prepare_offline_stub_tree(
                root,
                make_body=(
                    "#!/bin/sh\n"
                    'case "$*" in\n'
                    "  *modules)\n"
                    '    ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"\n'
                    '    /bin/sh -c \'trap "" TERM; sleep 30\' </dev/null >/dev/null 2>&1 &\n'
                    '    printf "%s\\n" "$!" > "$STRAY_PID_FILE"\n'
                    "    exit 1\n"
                    "    ;;\n"
                    "esac\n"
                    "exit 0\n"
                ),
            )
            env["STRAY_PID_FILE"] = str(stray_pid_file)
            env["WORKER_PGID_FILE"] = str(worker_pgid_file)

            with self._isolated_session(
                ["/bin/sh", str(script), "--offline", "--jobs", "2"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                out, err = proc.communicate(timeout=10.0)
                out_text = out.decode("utf-8", "replace")
                err_text = err.decode("utf-8", "replace")
                self.assertEqual(proc.returncode, 1, out_text + err_text)
                self.assertIn("FAIL modules", out_text)
                self.assertTrue(stray_pid_file.exists(), "stray descendant never started")
                stray_pid = int(stray_pid_file.read_text(encoding="utf-8").strip())
                worker_pgid = self._read_recorded_pgid(worker_pgid_file, proc.pid)
                self.assertIsNotNone(worker_pgid, "worker PGID never recorded")
                self.assertFalse(
                    self._is_pid_running(stray_pid),
                    f"stray descendant {stray_pid} survived offline exit",
                )
                self.assertFalse(
                    self._is_pgid_alive(worker_pgid),
                    f"worker PGID {worker_pgid} survived offline exit",
                )
                self.assertFalse(
                    (root / f"target/validate-logs/.worker.pgid.{proc.pid}").exists(),
                    ".worker.pgid marker was not cleaned up",
                )

    def test_no_find_proc_scan_and_tmp_pgid_cleanup(self):
        # 1. Without find in PATH (while cat is present), the per-file /proc
        # scanner must still detect and terminate a live worker PGID.
        with self.subTest(case="no_find_proc_scan"), tempfile.TemporaryDirectory() as work:
            root = Path(work)
            sup_pid_file = root / "supervisor.pid"
            worker_pgid_file = root / "worker.pgid"
            ready_file = root / "descendant.ready"
            script, env = self._prepare_offline_stub_tree(
                root,
                initramfs_body=(
                    "#!/bin/sh\n"
                    'ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"\n'
                    ': > "$READY_FILE"\n'
                    "sleep 30\n"
                ),
                record_sup_pid=sup_pid_file,
            )
            no_find_bin = root / "no_find_bin"
            _symlink_tools(
                no_find_bin,
                (
                    "sh", "awk", "ps", "tr", "rm", "mkdir", "mkfifo",
                    "rmdir", "grep", "tail", "sleep", "nproc", "getconf", "dirname",
                ),
            )
            real_cat = shutil.which("cat")
            _write_exec(
                no_find_bin / "cat",
                "#!/bin/sh\n"
                'if [ $# -gt 2 ]; then echo "cat: Argument list too long" >&2; exit 126; fi\n'
                f'exec "{real_cat}" "$@"\n',
            )
            env["PATH"] = f"{root / 'bin'}:{no_find_bin}"
            env["WORKER_PGID_FILE"] = str(worker_pgid_file)
            env["READY_FILE"] = str(ready_file)

            with self._isolated_session(
                ["/bin/sh", str(script), "--offline", "--jobs", "2"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                sup_pid, worker_pgid, _ = self._wait_ready(
                    proc,
                    8.0,
                    sup_pid_file=sup_pid_file,
                    worker_pgid_file=worker_pgid_file,
                    markers=(ready_file,),
                    early_exit_msg="validate_all.sh exited before supervisor was killed",
                )
                os.kill(sup_pid, signal.SIGKILL)
                out, err = proc.communicate(timeout=6.0)
                self.assertEqual(proc.returncode, 137, (out + err).decode("utf-8", "replace"))
                self.assertFalse(
                    self._is_pgid_alive(worker_pgid),
                    f"worker PGID {worker_pgid} survived no-find cleanup",
                )
                self.assertFalse((root / f"target/validate-logs/.worker.pgid.{proc.pid}").exists())
                self.assertFalse((root / f"target/validate-logs/.worker.pgid.{proc.pid}.tmp").exists())

        # 2. Forced cancellation, supervisor death, or outer-shell death while pre-exec child is stopped
        # after creating .worker.pgid.<runner>.tmp must not leave the stopped child or .tmp.
        for case_name, mode in (
            ("forced_startup_cancel_removes_tmp_pgid", "term_runner"),
            ("killed_supervisor_during_startup_kills_stopped_child", "kill_supervisor"),
            ("killed_outer_shell_during_startup_kills_stopped_child", "kill_outer"),
        ):
            with self.subTest(case=case_name), tempfile.TemporaryDirectory() as work:
                root = Path(work)
                stopped_pid_file = root / "stopped_child.pid"
                sup_pid_file = root / "sup.pid"
                hook_dir = root / "hook"
                hook_dir.mkdir()
                (hook_dir / "sitecustomize.py").write_text(
                    "import os, signal\n"
                    "_orig_replace = os.replace\n"
                    "def _hook_replace(src, dst, *args, **kwargs):\n"
                    '    if isinstance(src, str) and src.endswith(".tmp") and ".worker.pgid." in src:\n'
                    '        marker = os.environ.get("STOPPED_CHILD_PID_FILE")\n'
                    "        if marker:\n"
                    '            with open(marker, "w", encoding="ascii") as fh:\n'
                    '                fh.write(f"{os.getpid()}\\n")\n'
                    "        os.kill(os.getpid(), signal.SIGSTOP)\n"
                    "    return _orig_replace(src, dst, *args, **kwargs)\n"
                    "os.replace = _hook_replace\n",
                    encoding="utf-8",
                )
                need_sup_pid = mode in ("kill_supervisor", "kill_outer")
                script, env = self._prepare_offline_stub_tree(
                    root, record_sup_pid=sup_pid_file if need_sup_pid else None
                )
                env["PYTHONPATH"] = str(hook_dir)
                env["STOPPED_CHILD_PID_FILE"] = str(stopped_pid_file)

                with self._isolated_session(
                    ["/bin/sh", str(script), "--offline", "--jobs", "1"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                ) as proc:
                    tmp_record = root / f"target/validate-logs/.worker.pgid.{proc.pid}.tmp"
                    sup_pid, _, stopped_pid = self._wait_ready(
                        proc,
                        6.0,
                        sup_pid_file=sup_pid_file if need_sup_pid else None,
                        stopped_pid_file=stopped_pid_file,
                        markers=(tmp_record,),
                        early_exit_msg="validate_all.sh exited before pre-exec hook stopped",
                    )

                    if mode == "kill_supervisor":
                        self.assertIsNotNone(sup_pid, "supervisor PID never recorded")
                        os.kill(sup_pid, signal.SIGKILL)
                        out, err = proc.communicate(timeout=6.0)
                        self.assertEqual(proc.returncode, 137, (out + err).decode("utf-8", "replace"))
                    elif mode == "kill_outer":
                        self.assertIsNotNone(sup_pid, "supervisor PID never recorded")
                        proc.send_signal(signal.SIGKILL)
                        proc.wait(timeout=5.0)
                    else:
                        proc.send_signal(signal.SIGTERM)
                        out, err = proc.communicate(timeout=6.0)
                        self.assertEqual(proc.returncode, 143, (out + err).decode("utf-8", "replace"))
                    dead = _wait_until(
                        lambda: (
                            not self._is_pid_running(stopped_pid)
                            and (mode != "kill_outer" or not self._is_pid_running(sup_pid))
                        ),
                        4.0,
                        interval=0.01,
                    )
                    self.assertTrue(dead, f"processes survived {case_name}")
                    self.assertFalse(tmp_record.exists(), ".worker.pgid tmp record was left behind")
                    self.assertFalse((root / f"target/validate-logs/.worker.pgid.{proc.pid}").exists())

    def test_relay_write_error_fails_runner(self):
        def run_bounded(run_script, run_env, stdout_target, preexec_fn=None):
            with self._isolated_session(
                ["/bin/sh", str(run_script), "--offline", "--jobs", "1"],
                env=run_env,
                stdin=subprocess.DEVNULL,
                stdout=stdout_target,
                stderr=subprocess.PIPE,
                preexec_fn=preexec_fn,
            ) as proc:
                out_b, err_b = proc.communicate(timeout=10.0)
                return proc.returncode, out_b, err_b

        for label, fail_worker in (("worker_rc0", False), ("worker_rc1", True)):
            with self.subTest(case=label), tempfile.TemporaryDirectory() as work_base, tempfile.TemporaryDirectory() as work:
                py_body = (
                    "#!/bin/sh\n"
                    'if [ "${1:-}" = "-c" ]; then exec "$REAL_PYTHON" "$@"; fi\n'
                    'case "${1:-}" in *test_result_gate.py) exit 1 ;; esac\n'
                    "exit 0\n"
                    if fail_worker
                    else None
                )
                root_base = Path(work_base)
                base_script, base_env = self._prepare_offline_stub_tree(
                    root_base, py_stub_body=py_body
                )
                root = Path(work)
                script, env = self._prepare_offline_stub_tree(
                    root, py_stub_body=py_body
                )

                base_rc, base_out, base_err = run_bounded(
                    base_script, base_env, subprocess.PIPE
                )
                expected_base_rc = 1 if fail_worker else 0
                self.assertEqual(
                    base_rc,
                    expected_base_rc,
                    (base_out + base_err).decode("utf-8", "replace"),
                )
                self.assertTrue((root_base / "target/validate-logs/live.log").exists())
                offline_end = base_out.index(b"SKIP live")
                self.assertGreater(offline_end, 128)
                limit = offline_end - 4

                out_path = root / "truncated_stdout.log"

                def apply_fsize_limit():
                    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
                    resource.setrlimit(resource.RLIMIT_FSIZE, (limit, limit))

                with out_path.open("wb") as out_fh:
                    fault_rc, _out, fault_err = run_bounded(
                        script, env, out_fh, preexec_fn=apply_fsize_limit
                    )
                self.assertEqual(
                    fault_rc,
                    2,
                    f"expected relay write failure exit 2, got {fault_rc}: {fault_err.decode('utf-8', 'replace')}",
                )
                out_bytes = out_path.read_bytes()
                self.assertEqual(len(out_bytes), limit)
                self.assertEqual(out_bytes, base_out[:limit])
                self.assertNotIn(b"SKIP live", out_bytes)
                self.assertFalse(
                    (root / "target/validate-logs/live.log").exists(),
                    "runner entered live phase despite relay write failure",
                )

    def test_killed_outer_shell_cancels_supervisor_and_worker(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            sup_pid_file = root / "supervisor.pid"
            worker_pgid_file = root / "worker.pgid"
            ready_file = root / "descendant.ready"
            term_marker = root / "descendant.term"
            script, env = self._prepare_offline_stub_tree(
                root,
                initramfs_body=(
                    "#!/bin/sh\n"
                    'trap \': > "$TERM_MARKER"; kill $! 2>/dev/null || true; exit 0\' TERM\n'
                    'ps -o pgid= -p $$ | tr -d "[:space:]" > "$WORKER_PGID_FILE"\n'
                    ': > "$READY_FILE"\n'
                    "sleep 30 &\n"
                    "wait\n"
                ),
                record_sup_pid=sup_pid_file,
            )
            env["WORKER_PGID_FILE"] = str(worker_pgid_file)
            env["READY_FILE"] = str(ready_file)
            env["TERM_MARKER"] = str(term_marker)

            with self._isolated_session(
                ["/bin/sh", str(script), "--offline", "--jobs", "2"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                modules_ok = root / f"target/validate-logs/.modules.ok.{proc.pid}"
                sup_pid, worker_pgid, _ = self._wait_ready(
                    proc,
                    8.0,
                    sup_pid_file=sup_pid_file,
                    worker_pgid_file=worker_pgid_file,
                    markers=(ready_file, modules_ok),
                    early_exit_msg="validate_all.sh exited before outer shell was killed",
                )

                proc.send_signal(signal.SIGKILL)
                proc.wait(timeout=5.0)
                dead = _wait_until(
                    lambda: not self._is_pid_running(sup_pid) and not self._is_pgid_alive(worker_pgid),
                    4.0,
                )
                self.assertTrue(dead, f"supervisor {sup_pid} or worker PGID {worker_pgid} survived outer SIGKILL")
                self.assertTrue(term_marker.exists(), "cooperative TERM cleanup did not fire on outer SIGKILL")
                self.assertFalse(modules_ok.exists(), ".modules.ok marker was not cleaned up on outer SIGKILL")
                self.assertFalse((root / f"target/validate-logs/.offline.done.{proc.pid}").exists())
                self.assertFalse((root / f"target/validate-logs/.worker.pgid.{proc.pid}").exists())
                self.assertFalse((root / f"target/validate-logs/.sem.{proc.pid}").exists())

    def test_unreaped_dead_outer_shell_rejected_at_supervisor_startup(self):
        supervisor_code = _extract_pgid_supervisor()
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            ran_marker = root / "worker.ran"
            with self._isolated_session(
                ["/bin/sh", "-c", "sleep 30"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ) as outer:
                outer.send_signal(signal.SIGKILL)
                zombie_observed = _wait_until(
                    lambda: (st := _read_proc_stat(outer.pid)) is not None and st[0] == b"Z",
                    2.0,
                    interval=0.01,
                )
                self.assertTrue(zombie_observed, "killed outer shell did not become an unreaped zombie")

                env = _clean_env(
                    _NV_RS_W_RUN_PID=str(outer.pid),
                    RAN_MARKER=str(ran_marker),
                )
                with self._isolated_session(
                    [
                        sys.executable,
                        "-c",
                        supervisor_code,
                        "/bin/sh",
                        "-c",
                        ': > "$RAN_MARKER"; exit 0',
                    ],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                ) as sup:
                    out, err = sup.communicate(timeout=5.0)
                    self.assertEqual(
                        sup.returncode,
                        143,
                        f"expected exit 143 for zombie outer shell, got {sup.returncode}: {(out + err).decode('utf-8', 'replace')}",
                    )
                    self.assertFalse(ran_marker.exists(), "supervisor launched worker despite dead outer shell")

    def test_killed_outer_shell_stops_released_preexec_child_before_exec(self):
        supervisor_code = _extract_pgid_supervisor()
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            sup_pid_file = root / "sup.pid"
            stopped_pid_file = root / "stopped_child.pid"
            pgid_file = root / "worker.pgid"
            pgid_tmp = root / "worker.pgid.tmp"
            ran_marker = root / "worker.ran"
            sup_code_file = root / "sup.py"
            sup_code_file.write_text(supervisor_code, encoding="utf-8")
            hook_dir = root / "hook"
            hook_dir.mkdir()
            (hook_dir / "sitecustomize.py").write_text(
                "import os, signal\n"
                "_orig_open = os.open\n"
                "def _hook_open(path, *args, **kwargs):\n"
                '    if isinstance(path, str) and path.endswith("worker.pgid.tmp"):\n'
                '        marker = os.environ.get("STOPPED_CHILD_PID_FILE")\n'
                "        if marker:\n"
                '            with open(marker, "w", encoding="ascii") as fh:\n'
                '                fh.write(f"{os.getpid()}\\n")\n'
                "        os.kill(os.getpid(), signal.SIGSTOP)\n"
                "    return _orig_open(path, *args, **kwargs)\n"
                "os.open = _hook_open\n",
                encoding="utf-8",
            )
            outer_script = root / "outer.sh"
            _write_exec(
                outer_script,
                "#!/bin/sh\n"
                '_NV_RS_W_PGID_FILE="$WORKER_PGID_FILE" '
                '_NV_RS_W_RUN_PID="$$" '
                '"$REAL_PYTHON" "$SUP_CODE_FILE" /bin/sh -c \': > "$RAN_MARKER"; sleep 30\' </dev/null &\n'
                'printf "%s\\n" "$!" > "$SUP_PID_FILE"\n'
                "wait\n",
            )
            env = _clean_env(
                PYTHONPATH=str(hook_dir),
                REAL_PYTHON=sys.executable,
                SUP_CODE_FILE=str(sup_code_file),
                SUP_PID_FILE=str(sup_pid_file),
                STOPPED_CHILD_PID_FILE=str(stopped_pid_file),
                WORKER_PGID_FILE=str(pgid_file),
                RAN_MARKER=str(ran_marker),
            )

            with self._isolated_session(
                ["/bin/sh", str(outer_script)],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as outer:
                sup_pid, _, stopped_pid = self._wait_ready(
                    outer,
                    6.0,
                    sup_pid_file=sup_pid_file,
                    stopped_pid_file=stopped_pid_file,
                    early_exit_msg="outer shell exited before pre-exec child stopped",
                )
                self.assertFalse(pgid_file.exists(), "worker.pgid existed before open")
                self.assertFalse(pgid_tmp.exists(), "worker.pgid.tmp existed before open")

                stopped_fd = os.pidfd_open(stopped_pid)
                try:
                    st = _read_proc_stat(stopped_pid)
                    self.assertTrue(
                        st is not None and st[0] == b"T" and st[3] == outer.pid,
                        f"stopped pre-exec child {stopped_pid} missing or wrong state/session: {st!r}",
                    )
                    outer.send_signal(signal.SIGKILL)
                    outer.wait(timeout=5.0)
                    try:
                        signal.pidfd_send_signal(stopped_fd, signal.SIGCONT)
                    except ProcessLookupError:
                        pass
                finally:
                    os.close(stopped_fd)
                dead = _wait_until(
                    lambda: (
                        not self._is_pid_running(sup_pid)
                        and not self._is_pid_running(stopped_pid)
                        and not self._is_pgid_alive(stopped_pid)
                    ),
                    4.0,
                    interval=0.01,
                )
                self.assertTrue(dead, f"supervisor {sup_pid} or pre-exec child {stopped_pid} survived outer SIGKILL")
                self.assertFalse(pgid_file.exists(), "stale worker.pgid left behind after outer SIGKILL")
                self.assertFalse(pgid_tmp.exists(), "stale worker.pgid.tmp left behind after outer SIGKILL")
                self.assertFalse(ran_marker.exists(), "worker command ran despite outer SIGKILL during startup")

    def test_killed_outer_shell_clears_markers_when_only_zombie_remains(self):
        supervisor_code = _extract_pgid_supervisor()
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            sup_code_file = root / "sup.py"
            sup_code_file.write_text(supervisor_code, encoding="utf-8")
            worker_script = root / "worker.sh"
            _write_exec(
                worker_script,
                "#!/bin/sh\n"
                "trap 'exit 0' TERM\n"
                '/bin/sh -c \'trap "" TERM; while :; do sleep 30; done\' </dev/null >/dev/null 2>&1 &\n'
                'printf "%s\\n" "$!" > "$GC_PID_FILE"\n'
                'ps -o pgid= -p $$ | tr -d "[:space:]" > "$W_PGID_FILE"\n'
                ': > "$MODULES_OK"\n'
                ': > "$OFFLINE_DONE"\n'
                ': > "$READY_FILE"\n'
                "sleep 30 &\n"
                "wait\n",
            )
            outer_script = root / "outer.sh"
            _write_exec(
                outer_script,
                "#!/bin/sh\n"
                '_NV_RS_W_LOGS="$LOGS_DIR" '
                '_NV_RS_W_MODULES_OK="$MODULES_OK" '
                '_NV_RS_W_OFFLINE_DONE="$OFFLINE_DONE" '
                '_NV_RS_W_PGID_FILE="$PGID_FILE" '
                '_NV_RS_W_RUN_PID="$$" '
                '"$REAL_PYTHON" "$SUP_CODE_FILE" /bin/sh "$WORKER_SCRIPT" </dev/null &\n'
                'printf "%s\\n" "$!" > "$SUP_PID_FILE"\n'
                "wait\n",
            )

            subreaper_code = (
                "import ctypes, os, pathlib, signal, subprocess, sys, time\n"
                "def check(cond, msg):\n"
                "    if not cond:\n"
                "        raise AssertionError(msg)\n"
                "def read_first_int(path):\n"
                "    if not path.exists():\n"
                "        return None\n"
                "    try:\n"
                "        tokens = path.read_text(encoding='utf-8').split()\n"
                "    except OSError:\n"
                "        return None\n"
                "    if tokens and tokens[0].isdigit():\n"
                "        return int(tokens[0])\n"
                "    return None\n"
                "def read_stat(pid):\n"
                "    try:\n"
                "        raw = pathlib.Path(f'/proc/{pid}/stat').read_bytes()\n"
                "    except OSError:\n"
                "        return None\n"
                "    rp = raw.rfind(b')')\n"
                "    if rp < 0:\n"
                "        return None\n"
                "    fields = raw[rp + 2:].split()\n"
                "    if len(fields) < 4:\n"
                "        return None\n"
                "    try:\n"
                "        return fields[0], int(fields[2]), int(fields[3])\n"
                "    except ValueError:\n"
                "        return None\n"
                "libc = ctypes.CDLL(None)\n"
                "libc.prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]\n"
                "libc.prctl.restype = ctypes.c_int\n"
                "if libc.prctl(36, 1, 0, 0, 0) != 0:\n"
                "    raise OSError('PR_SET_CHILD_SUBREAPER failed')\n"
                "root = pathlib.Path(sys.argv[1])\n"
                "sup_pid_file = root / 'sup.pid'\n"
                "gc_pid_file = root / 'gc.pid'\n"
                "w_pgid_file = root / 'w.pgid'\n"
                "ready_file = root / 'ready'\n"
                "modules_ok = root / 'modules.ok'\n"
                "offline_done = root / 'offline.done'\n"
                "pgid_file = root / 'worker.pgid'\n"
                "outer = None\n"
                "sup_pid = None\n"
                "gc_pid = None\n"
                "worker_pgid = None\n"
                "try:\n"
                "    outer = subprocess.Popen(\n"
                "        ['/bin/sh', str(root / 'outer.sh')],\n"
                "        preexec_fn=lambda: os.setpgid(0, 0),\n"
                "        stdin=subprocess.DEVNULL,\n"
                "        stdout=subprocess.PIPE,\n"
                "        stderr=subprocess.PIPE,\n"
                "    )\n"
                "    dl = time.monotonic() + 6.0\n"
                "    while time.monotonic() < dl:\n"
                "        if sup_pid is None:\n"
                "            sup_pid = read_first_int(sup_pid_file)\n"
                "        if gc_pid is None:\n"
                "            gc_pid = read_first_int(gc_pid_file)\n"
                "        if worker_pgid is None:\n"
                "            worker_pgid = read_first_int(w_pgid_file)\n"
                "        if (\n"
                "            sup_pid\n"
                "            and gc_pid\n"
                "            and worker_pgid\n"
                "            and ready_file.exists()\n"
                "            and modules_ok.exists()\n"
                "            and offline_done.exists()\n"
                "            and pgid_file.exists()\n"
                "        ):\n"
                "            break\n"
                "        if outer.poll() is not None:\n"
                "            raise AssertionError('outer exited early')\n"
                "        time.sleep(0.02)\n"
                "    check(\n"
                "        sup_pid and gc_pid and worker_pgid and ready_file.exists()\n"
                "        and modules_ok.exists() and offline_done.exists() and pgid_file.exists(),\n"
                "        'fixture never reached ready state with all markers',\n"
                "    )\n"
                "    os.kill(outer.pid, signal.SIGKILL)\n"
                "    outer.wait(timeout=5.0)\n"
                "    # Poll and reap ONLY sup_pid (leaving gc_pid unreaped as a zombie Z!).\n"
                "    sup_dl = time.monotonic() + 8.0\n"
                "    sup_reaped = False\n"
                "    while time.monotonic() < sup_dl:\n"
                "        try:\n"
                "            wp, _ = os.waitpid(sup_pid, os.WNOHANG)\n"
                "            if wp == sup_pid:\n"
                "                sup_reaped = True\n"
                "                break\n"
                "        except ChildProcessError:\n"
                "            sup_reaped = True\n"
                "            break\n"
                "        time.sleep(0.02)\n"
                "    check(sup_reaped, 'supervisor never exited after outer SIGKILL')\n"
                "    gc_st = read_stat(gc_pid)\n"
                "    check(gc_st is not None and gc_st[0] == b'Z', f'expected zombie gc {gc_pid}, got {gc_st!r}')\n"
                "    os.killpg(worker_pgid, 0)\n"
                "    live_members = []\n"
                "    for entry in pathlib.Path('/proc').iterdir():\n"
                "        if not entry.name.isdigit():\n"
                "            continue\n"
                "        mst = read_stat(entry.name)\n"
                "        if mst is not None and mst[1] == worker_pgid and mst[0] not in (b'Z', b'X'):\n"
                "            live_members.append((entry.name, mst[0]))\n"
                "    check(not live_members, f'live worker_pgid {worker_pgid} members remained: {live_members}')\n"
                "    check(not modules_ok.exists(), '.modules.ok left behind with zombie group member')\n"
                "    check(not offline_done.exists(), '.offline.done left behind with zombie group member')\n"
                "    check(not pgid_file.exists(), 'worker.pgid left behind with zombie group member')\n"
                "finally:\n"
                "    if outer is not None and outer.poll() is None:\n"
                "        try:\n"
                "            os.killpg(outer.pid, signal.SIGKILL)\n"
                "        except OSError:\n"
                "            outer.kill()\n"
                "        try:\n"
                "            outer.wait(timeout=5.0)\n"
                "        except subprocess.TimeoutExpired:\n"
                "            pass\n"
                "    my_sid = os.getsid(0)\n"
                "    self_pid = os.getpid()\n"
                "    sweep_dl = time.monotonic() + 3.0\n"
                "    while time.monotonic() < sweep_dl:\n"
                "        found = False\n"
                "        for entry in pathlib.Path('/proc').iterdir():\n"
                "            if not entry.name.isdigit():\n"
                "                continue\n"
                "            p = int(entry.name)\n"
                "            if p == self_pid:\n"
                "                continue\n"
                "            st = read_stat(p)\n"
                "            if st is None or st[2] != my_sid or st[0] in (b'Z', b'X'):\n"
                "                continue\n"
                "            fd = None\n"
                "            try:\n"
                "                fd = os.pidfd_open(p)\n"
                "                st2 = read_stat(p)\n"
                "                if st2 is not None and st2[2] == my_sid and st2[0] not in (b'Z', b'X'):\n"
                "                    found = True\n"
                "                    signal.pidfd_send_signal(fd, signal.SIGKILL)\n"
                "            except OSError:\n"
                "                pass\n"
                "            finally:\n"
                "                if fd is not None:\n"
                "                    try:\n"
                "                        os.close(fd)\n"
                "                    except OSError:\n"
                "                        pass\n"
                "        if not found:\n"
                "            break\n"
                "        time.sleep(0.01)\n"
                "    reap_dl = time.monotonic() + 3.0\n"
                "    while time.monotonic() < reap_dl:\n"
                "        try:\n"
                "            p, _ = os.waitpid(-1, os.WNOHANG)\n"
                "            if p == 0:\n"
                "                time.sleep(0.01)\n"
                "        except ChildProcessError:\n"
                "            break\n"
                "    if outer is not None:\n"
                "        if outer.stdout is not None:\n"
                "            outer.stdout.close()\n"
                "        if outer.stderr is not None:\n"
                "            outer.stderr.close()\n"
            )
            env = _clean_env(
                REAL_PYTHON=sys.executable,
                SUP_CODE_FILE=str(sup_code_file),
                WORKER_SCRIPT=str(worker_script),
                LOGS_DIR=str(root),
                MODULES_OK=str(root / "modules.ok"),
                OFFLINE_DONE=str(root / "offline.done"),
                PGID_FILE=str(root / "worker.pgid"),
                SUP_PID_FILE=str(root / "sup.pid"),
                GC_PID_FILE=str(root / "gc.pid"),
                W_PGID_FILE=str(root / "w.pgid"),
                READY_FILE=str(root / "ready"),
            )
            with self._isolated_session(
                [sys.executable, "-c", subreaper_code, str(root)],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                out, err = proc.communicate(timeout=15.0)
                self.assertEqual(
                    proc.returncode,
                    0,
                    (out + err).decode("utf-8", "replace"),
                )


    def test_isolated_session_init_error_cleans_up_when_pidfd_and_waitid_fail(self):
        with tempfile.TemporaryDirectory() as work:
            gc_pid_file = Path(work) / "gc.pid"
            gc_code = (
                "import os, pathlib, sys, time\n"
                "os.setpgid(0, 0)\n"
                "pathlib.Path(sys.argv[1]).write_text(f'{os.getpid()}\\n', encoding='ascii')\n"
                "time.sleep(30)\n"
            )
            orig_pidfd_open = os.pidfd_open
            runner_pid = None
            gc_pid = None
            gc_pgid = None
            gc_fd = -1

            def faulty_pidfd_open(pid, flags=0):
                nonlocal runner_pid, gc_pid, gc_pgid, gc_fd
                if pid == os.getpid():
                    return orig_pidfd_open(pid, flags)
                if runner_pid is None:
                    runner_pid = pid
                    gc_pid = _wait_until(lambda: self._read_int_file(gc_pid_file), 5.0)
                    self.assertIsNotNone(gc_pid, "separate-PGID grandchild never wrote its PID")
                    st = _read_proc_stat(gc_pid)
                    self.assertIsNotNone(st)
                    self.assertNotIn(st[0], (b"Z", b"X"))
                    self.assertEqual(st[3], runner_pid)
                    self.assertNotEqual(st[2], runner_pid)
                    gc_pgid = st[2]
                    gc_fd = orig_pidfd_open(gc_pid)
                raise PermissionError(errno.EPERM, "simulated pidfd_open failure")

            def faulty_waitid(*_args, **_kwargs):
                raise OSError(errno.ENOSYS, "simulated waitid failure")

            try:
                with mock.patch("os.pidfd_open", side_effect=faulty_pidfd_open), mock.patch(
                    "os.waitid", side_effect=faulty_waitid
                ):
                    with self.assertRaises(PermissionError) as ctx:
                        self._isolated_session(
                            [
                                "/bin/sh",
                                "-c",
                                '"$1" -c "$2" "$3" </dev/null >/dev/null 2>&1 & wait',
                                "_",
                                sys.executable,
                                gc_code,
                                str(gc_pid_file),
                            ],
                            stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                        )
                self.assertIn("simulated pidfd_open failure", str(ctx.exception))
                self.assertIsNotNone(runner_pid)
                self.assertIsNotNone(gc_pid)
                self.assertIsNotNone(gc_pgid)
                dead = _wait_until(
                    lambda: (
                        not self._is_pid_running(runner_pid)
                        and not self._is_pid_running(gc_pid)
                        and not self._is_pgid_alive(gc_pgid)
                    ),
                    2.0,
                )
                self.assertTrue(
                    dead,
                    f"init-error cleanup left runner {runner_pid} or grandchild {gc_pid} (pgid {gc_pgid})",
                )
            finally:
                if gc_fd >= 0:
                    try:
                        signal.pidfd_send_signal(gc_fd, signal.SIGKILL)
                    except OSError:
                        pass
                    os.close(gc_fd)

    def test_isolated_session_exit_cleans_up_when_waitid_fails(self):
        with tempfile.TemporaryDirectory() as work:
            gc_pid_file = Path(work) / "gc.pid"
            gc_code = (
                "import os, pathlib, sys, time\n"
                "os.setpgid(0, 0)\n"
                "pathlib.Path(sys.argv[1]).write_text(f'{os.getpid()}\\n', encoding='ascii')\n"
                "time.sleep(30)\n"
            )
            leader_pid = None
            gc_pid = None
            gc_pgid = None
            gc_fd = -1

            def faulty_waitid(*_args, **_kwargs):
                raise OSError(errno.ENOSYS, "simulated waitid failure")

            patcher = mock.patch("os.waitid", side_effect=faulty_waitid)
            patched = False
            try:
                with self.assertRaises(RuntimeError) as ctx:
                    with self._isolated_session(
                        [
                            "/bin/sh",
                            "-c",
                            '"$1" -c "$2" "$3" </dev/null >/dev/null 2>&1 & wait',
                            "_",
                            sys.executable,
                            gc_code,
                            str(gc_pid_file),
                        ],
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                    ) as sess:
                        leader_pid = sess.pid
                        gc_pid = _wait_until(lambda: self._read_int_file(gc_pid_file), 5.0)
                        self.assertIsNotNone(gc_pid, "separate-PGID grandchild never wrote its PID")
                        st = _read_proc_stat(gc_pid)
                        self.assertIsNotNone(st)
                        self.assertNotIn(st[0], (b"Z", b"X"))
                        self.assertEqual(st[3], leader_pid)
                        self.assertNotEqual(st[2], leader_pid)
                        gc_pgid = st[2]
                        gc_fd = os.pidfd_open(gc_pid)
                        # Keep waitid failing across _IsolatedSession.__exit__.
                        patcher.start()
                        patched = True
                        raise RuntimeError("original body failure")
                self.assertEqual(str(ctx.exception), "original body failure")
                dead = _wait_until(
                    lambda: (
                        not self._is_pid_running(leader_pid)
                        and not self._is_pid_running(gc_pid)
                        and not self._is_pgid_alive(gc_pgid)
                    ),
                    2.0,
                )
                self.assertTrue(
                    dead,
                    f"exit cleanup left leader {leader_pid} or grandchild {gc_pid} (pgid {gc_pgid})",
                )
            finally:
                if patched:
                    patcher.stop()
                if gc_fd >= 0:
                    try:
                        signal.pidfd_send_signal(gc_fd, signal.SIGKILL)
                    except OSError:
                        pass
                    os.close(gc_fd)


if __name__ == "__main__":
    unittest.main()
