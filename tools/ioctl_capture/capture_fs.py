#!/usr/bin/env python3
"""Supervise capture workloads and publish snapshots through validated directories."""
from __future__ import annotations

import ctypes
import errno
import os
from pathlib import Path
import secrets
import shutil
import signal
import stat
import sys
import time

if __package__:
    from .capture_paths import capture_lock_path
else:
    from capture_paths import capture_lock_path


class InstalledDurabilityUnconfirmed(Exception):
    """The destination was renamed, but its directory entry was not synced."""


PR_SET_CHILD_SUBREAPER = 36
TERMINATION_GRACE_SECONDS = 1.0


def _enable_child_subreaper() -> None:
    """Make orphaned workload descendants reparent to this supervisor."""
    try:
        prctl = ctypes.CDLL(None, use_errno=True).prctl
    except (AttributeError, OSError) as exc:
        raise OSError(errno.ENOSYS, "child-subreaper support is required") from exc
    prctl.argtypes = [
        ctypes.c_int,
        ctypes.c_ulong,
        ctypes.c_ulong,
        ctypes.c_ulong,
        ctypes.c_ulong,
    ]
    prctl.restype = ctypes.c_int
    if prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0:
        error = ctypes.get_errno()
        raise OSError(error, "could not enable the child subreaper")


def _child_pids(pid: int) -> list[int]:
    """Return every thread's direct children without trusting process groups."""
    task_directory = Path(f"/proc/{pid}/task")
    try:
        tasks = list(task_directory.iterdir())
    except FileNotFoundError:
        return []
    children = []
    for task in tasks:
        children_path = task / "children"
        try:
            contents = children_path.read_text(encoding="ascii")
        except FileNotFoundError:
            continue
        for field in contents.split():
            try:
                children.append(int(field))
            except ValueError as exc:
                raise OSError(
                    f"invalid child PID in {children_path}: {field}"
                ) from exc
    return children


def _descendant_pids(root_pid: int) -> list[int]:
    """Return the live descendant tree rooted at one supervisor process."""
    descendants = []
    pending = [root_pid]
    visited = {root_pid}
    while pending:
        parent = pending.pop()
        for child in _child_pids(parent):
            if child in visited:
                continue
            visited.add(child)
            descendants.append(child)
            pending.append(child)
    return descendants


def _signal_descendants(root_pid: int, signal_number: int) -> None:
    for pid in _descendant_pids(root_pid):
        try:
            os.kill(pid, signal_number)
        except ProcessLookupError:
            pass


def _wait_status_code(status: int) -> int:
    if os.WIFEXITED(status):
        return os.WEXITSTATUS(status)
    if os.WIFSIGNALED(status):
        return 128 + os.WTERMSIG(status)
    return 2


def _supervise_workload(workload_pid: int) -> int:
    """Wait for the workload and every descendant, forwarding termination signals."""
    supervisor_pid = os.getpid()
    termination = {"requested": False, "signal": signal.SIGTERM, "started": None}
    terminated_pids = set()

    def request_termination(signal_number, _frame):
        if not termination["requested"]:
            termination["requested"] = True
            termination["signal"] = signal_number
            termination["started"] = time.monotonic()

    for termination_signal in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(termination_signal, request_termination)

    workload_status = None
    while True:
        if termination["requested"]:
            for pid in _descendant_pids(supervisor_pid):
                if pid in terminated_pids:
                    continue
                terminated_pids.add(pid)
                try:
                    os.kill(pid, termination["signal"])
                except ProcessLookupError:
                    pass
            elapsed = time.monotonic() - termination["started"]
            if elapsed >= TERMINATION_GRACE_SECONDS:
                _signal_descendants(supervisor_pid, signal.SIGKILL)

        try:
            waited_pid, status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            break
        except InterruptedError:
            continue
        if waited_pid == 0:
            time.sleep(0.02)
            continue
        if waited_pid == workload_pid:
            workload_status = status

    if workload_status is None:
        return 2
    return _wait_status_code(workload_status)


def _validated_directory(path: str, uid: int) -> Path:
    candidate = Path(path)
    if not candidate.is_absolute():
        candidate = Path.cwd() / candidate
    current = Path(candidate.anchor)
    for component in candidate.parts[1:]:
        if component in (".", ".."):
            raise ValueError(f"capture directory chain is not canonical: {candidate}")
        current /= component
        metadata = os.lstat(current)
        if stat.S_ISLNK(metadata.st_mode):
            raise PermissionError(f"capture directory chain contains a symlink: {current}")
        if not stat.S_ISDIR(metadata.st_mode):
            raise NotADirectoryError(f"capture directory chain is not a directory: {current}")
        if metadata.st_uid not in (0, uid):
            raise PermissionError(f"capture directory has the wrong owner: {current}")
        if metadata.st_mode & (stat.S_IWGRP | stat.S_IWOTH):
            sticky_root = metadata.st_uid == 0 and metadata.st_mode & stat.S_ISVTX
            if not sticky_root:
                raise PermissionError(f"capture directory is group/world-writable: {current}")
    return current


def _open_channel(directory_fd: int, name: str, uid: int) -> int:
    fd = os.open(
        name,
        os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC,
        dir_fd=directory_fd,
    )
    try:
        metadata = os.fstat(fd)
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1:
            raise ValueError(f"capture channel is not a regular singly linked file: {name}")
        if metadata.st_uid not in (0, uid):
            raise PermissionError(f"capture channel has the wrong owner: {name}")
        os.fchmod(fd, 0o600)
        return fd
    except BaseException:
        os.close(fd)
        raise


def _write_run_file(directory_fd: int, name: str, contents: str) -> None:
    fd = os.open(
        name,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
        0o600,
        dir_fd=directory_fd,
    )
    try:
        payload = contents.encode("ascii")
        written = 0
        while written < len(payload):
            written += os.write(fd, payload[written:])
        os.fsync(fd)
    finally:
        os.close(fd)


def launch(args: list[str]) -> int:
    if len(args) < 10:
        raise ValueError("launch requires run, channel, environment, and command arguments")
    run_dir = args[0]
    uid = int(args[1])
    shim, transcript, status, pci_bus_id, library_path = args[2:7]
    run_id = args[7]
    sigpipe_disposition = args[8]
    command = args[9:]
    if not command:
        raise ValueError("launch requires a command")
    _validated_directory(run_dir, uid)
    directory_fd = os.open(
        run_dir,
        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
    )
    failure_fd = -1
    fork_fd = -1
    workload_pid = -1
    try:
        _enable_child_subreaper()
        # Stay in GNU timeout's supervised process group. The supervisor, not a
        # process-group membership test, accounts for descendants that create
        # a separate group.
        _write_run_file(directory_fd, "process-group", str(os.getpgrp()))
        _write_run_file(directory_fd, "supervisor-pid", str(os.getpid()))
        failure_fd = _open_channel(directory_fd, "failure", uid)
        fork_fd = _open_channel(directory_fd, "forks", uid)
        os.set_inheritable(failure_fd, True)
        os.set_inheritable(fork_fd, True)
        environment = dict(os.environ)
        environment["LD_PRELOAD"] = shim
        environment["NV_CAPTURE_OUT"] = transcript
        environment["NV_CAPTURE_STATUS"] = status
        environment["NV_CAPTURE_RUN_ID"] = run_id
        environment["NV_CAPTURE_PCI_BUS_ID"] = pci_bus_id
        environment["NV_CAPTURE_FAILURE_FD"] = str(failure_fd)
        environment["NV_CAPTURE_FORK_FD"] = str(fork_fd)
        if library_path:
            environment["LD_LIBRARY_PATH"] = library_path

        workload_pid = os.fork()
        if workload_pid == 0:
            try:
                signal.signal(
                    signal.SIGPIPE,
                    signal.SIG_IGN if sigpipe_disposition == "ignore" else signal.SIG_DFL,
                )
                try:
                    os.execvpe(command[0], command, environment)
                except OSError as exc:
                    if exc.errno != errno.ENOEXEC:
                        raise
                    resolved = shutil.which(command[0]) or command[0]
                    os.execve(
                        "/bin/sh",
                        ["/bin/sh", resolved, *command[1:]],
                        environment,
                    )
            except BaseException as exc:
                print(f"could not launch capture workload: {exc}", file=sys.stderr)
                os._exit(127 if isinstance(exc, FileNotFoundError) else 126)

        os.close(failure_fd)
        failure_fd = -1
        os.close(fork_fd)
        fork_fd = -1
        result = _supervise_workload(workload_pid)
        _write_run_file(directory_fd, "descendants", "exited\n")
        return result
    except BaseException as exc:
        print(f"could not launch capture workload: {exc}", file=sys.stderr)
        if isinstance(exc, FileNotFoundError):
            return 127
        return 126
    finally:
        if failure_fd >= 0:
            os.close(failure_fd)
        if fork_fd >= 0:
            os.close(fork_fd)
        os.close(directory_fd)


def publish(args: list[str]) -> int:
    if len(args) not in (2, 4):
        raise ValueError("publish requires source and destination paths")
    source_path, destination_path = args[:2]
    expected_directory = None
    if len(args) == 4:
        expected_directory = int(args[2]), int(args[3])
    uid = os.getuid()
    destination = Path(destination_path)
    if destination.name in ("", ".", ".."):
        raise ValueError(f"invalid capture destination: {destination_path}")
    parent = _validated_directory(str(destination.parent), uid)
    parent_fd = os.open(
        parent,
        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
    )
    if expected_directory is not None:
        metadata = os.fstat(parent_fd)
        if (metadata.st_dev, metadata.st_ino) != expected_directory:
            os.close(parent_fd)
            raise PermissionError("capture output directory identity changed")
    temporary_name = f".nv-capture.{os.getpid()}.{secrets.token_hex(6)}"
    source_fd = -1
    temporary_fd = -1
    temporary_exists = False
    try:
        source_fd = os.open(
            source_path,
            os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC,
        )
        temporary_fd = os.open(
            temporary_name,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
            0o600,
            dir_fd=parent_fd,
        )
        temporary_exists = True
        try:
            os.removexattr(temporary_fd, "system.posix_acl_access")
        except OSError:
            pass
        while True:
            chunk = os.read(source_fd, 1024 * 1024)
            if not chunk:
                break
            written = 0
            while written < len(chunk):
                written += os.write(temporary_fd, chunk[written:])
        os.fchmod(temporary_fd, 0o600)
        os.fsync(temporary_fd)
        os.close(temporary_fd)
        temporary_fd = -1
        os.replace(
            temporary_name,
            destination.name,
            src_dir_fd=parent_fd,
            dst_dir_fd=parent_fd,
        )
        temporary_exists = False
        try:
            os.fsync(parent_fd)
        except OSError as exc:
            raise InstalledDurabilityUnconfirmed(
                "capture output was installed but directory durability is unconfirmed"
            ) from exc
        try:
            pinned_metadata = os.fstat(parent_fd)
            current_metadata = os.stat(parent, follow_symlinks=False)
            if (
                current_metadata.st_dev != pinned_metadata.st_dev
                or current_metadata.st_ino != pinned_metadata.st_ino
            ):
                raise OSError(errno.ESTALE, "capture output directory path changed")
        except OSError as exc:
            raise InstalledDurabilityUnconfirmed(
                "capture output was installed but its directory path changed"
            ) from exc
    finally:
        if temporary_fd >= 0:
            os.close(temporary_fd)
        if temporary_exists:
            try:
                os.unlink(temporary_name, dir_fd=parent_fd)
            except FileNotFoundError:
                pass
        if source_fd >= 0:
            os.close(source_fd)
        os.close(parent_fd)
    return 0


def lock_path(args: list[str]) -> int:
    if len(args) != 2:
        raise ValueError("lock-path requires a destination and invoking uid")
    print(capture_lock_path(args[0], int(args[1])))
    return 0


def directory_identity(args: list[str]) -> int:
    if len(args) != 2:
        raise ValueError("directory-identity requires a path and invoking uid")
    directory = _validated_directory(args[0], int(args[1]))
    fd = os.open(
        directory,
        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
    )
    try:
        metadata = os.fstat(fd)
        print(f"{metadata.st_dev} {metadata.st_ino}")
    finally:
        os.close(fd)
    return 0


def validate_root(args: list[str]) -> int:
    if len(args) != 2:
        raise ValueError("validate-root requires a path and invoking uid")
    _validated_directory(args[0], int(args[1]))
    return 0


def main(argv: list[str] | None = None) -> int:
    arguments = list(sys.argv[1:] if argv is None else argv)
    if not arguments:
        print(
            "usage: capture_fs.py launch|publish|lock-path|directory-identity|validate-root ...",
            file=sys.stderr,
        )
        return 2
    command = arguments.pop(0)
    try:
        if command == "launch":
            return launch(arguments)
        if command == "publish":
            return publish(arguments)
        if command == "lock-path":
            return lock_path(arguments)
        if command == "directory-identity":
            return directory_identity(arguments)
        if command == "validate-root":
            return validate_root(arguments)
        raise ValueError(f"unknown capture filesystem command: {command}")
    except InstalledDurabilityUnconfirmed as exc:
        print(f"capture filesystem operation completed with uncertainty: {exc}", file=sys.stderr)
        return 3
    except (OSError, ValueError) as exc:
        print(f"capture filesystem operation failed: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
