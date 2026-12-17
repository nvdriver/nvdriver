#!/usr/bin/env python3
"""Open capture run files and publish snapshots through validated directories."""
from __future__ import annotations

import errno
import os
from pathlib import Path
import secrets
import signal
import stat
import sys


class InstalledDurabilityUnconfirmed(Exception):
    """The destination was renamed, but its directory entry was not synced."""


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


def _close_inherited_lock(lock_path: str) -> None:
    inherited = "/proc/self/fd/8"
    if not os.path.exists(inherited):
        return
    inherited_metadata = os.stat(inherited)
    lock_metadata = os.stat(lock_path)
    if (
        inherited_metadata.st_dev != lock_metadata.st_dev
        or inherited_metadata.st_ino != lock_metadata.st_ino
    ):
        raise PermissionError("capture lock descriptor was replaced before launch")
    os.close(8)


def launch(args: list[str]) -> int:
    if len(args) < 11:
        raise ValueError("launch requires run, channel, environment, and command arguments")
    run_dir = args[0]
    uid = int(args[1])
    lock_path, shim, transcript, status, pci_bus_id, library_path = args[2:8]
    run_id = args[8]
    sigpipe_disposition = args[9]
    command = args[10:]
    if not command:
        raise ValueError("launch requires a command")
    _validated_directory(run_dir, uid)
    directory_fd = os.open(
        run_dir,
        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
    )
    failure_fd = -1
    fork_fd = -1
    try:
        try:
            os.setpgid(0, 0)
        except OSError:
            if os.getpgrp() != os.getpid():
                raise
        _write_run_file(directory_fd, "process-group", str(os.getpgrp()))
        failure_fd = _open_channel(directory_fd, "failure", uid)
        fork_fd = _open_channel(directory_fd, "forks", uid)
        os.set_inheritable(failure_fd, True)
        os.set_inheritable(fork_fd, True)
        _close_inherited_lock(lock_path)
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
        signal.signal(
            signal.SIGPIPE,
            signal.SIG_IGN if sigpipe_disposition == "ignore" else signal.SIG_DFL,
        )
        try:
            os.execvpe(command[0], command, environment)
        except OSError as exc:
            if exc.errno != errno.ENOEXEC:
                raise
            os.execve(
                "/bin/sh",
                ["/bin/sh", command[0], *command[1:]],
                environment,
            )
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
    if len(args) != 2:
        raise ValueError("publish requires source and destination paths")
    source_path, destination_path = args
    uid = os.getuid()
    destination = Path(destination_path)
    if destination.name in ("", ".", ".."):
        raise ValueError(f"invalid capture destination: {destination_path}")
    parent = _validated_directory(str(destination.parent), uid)
    parent_fd = os.open(
        parent,
        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
    )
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


def validate_root(args: list[str]) -> int:
    if len(args) != 2:
        raise ValueError("validate-root requires a path and invoking uid")
    _validated_directory(args[0], int(args[1]))
    return 0


def main(argv: list[str] | None = None) -> int:
    arguments = list(sys.argv[1:] if argv is None else argv)
    if not arguments:
        print("usage: capture_fs.py launch|publish|validate-root ...", file=sys.stderr)
        return 2
    command = arguments.pop(0)
    try:
        if command == "launch":
            return launch(arguments)
        if command == "publish":
            return publish(arguments)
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
