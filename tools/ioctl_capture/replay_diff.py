#!/usr/bin/env python3
"""Normalise, summarise and diff NVIDIA ioctl captures made by nv_ioctl_capture.so.

  replay_diff.py golden RAW.jsonl [RAW2.jsonl ...] -o captures/golden/stock-620.73.04.json [--keep-payload]
      Reduce raw captures of the stock driver to a handle-free, committed golden transcript.
  replay_diff.py diff GOLDEN.json WORKLOAD CANDIDATE.jsonl [--baseline ...] [--require-verdict] [--diff-payload] [--json-report OUT.json]
      Compare a candidate capture (nvidia_rs) with the golden transcript (or raw stock JSONL
      via --gold-raw), per workload step, with optional masked pout byte-level diffing and
      quantitative status/payload/latency parity metrics.
  replay_diff.py controls GOLDEN.json
      Print a deterministic control/size/status/count table.
  replay_diff.py score GOLDEN.json WORKLOAD:CANDIDATE.jsonl ... [--json-report OUT.json]
      Compute quantitative parity metrics across one or more captured workloads.

A step is (kind, key, status): RM_CONTROL keyed by command and params size, RM_ALLOC by class
and params size, RM_FREE, and every other ioctl keyed by node kind and request number.
Opaque handles, addresses and pids are never compared unless explicitly inspected via pout masks.
"""
import argparse
import ctypes
from collections import Counter
import difflib
import errno
import fcntl
import hashlib
import json
import os
import re
import secrets
import stat
import struct
import sys
from pathlib import Path

NODE = {
    "nvidiactl": "ctl", "nvidia-rs-rmapi-ctl": "ctl",
    "nvidia-uvm": "uvm", "nvidia-rs-uvm": "uvm",
    "nvidia-uvm-tools": "uvmtools",
}
# GET_INFOROM_OBJECT_VERSION: objectType[3], major, minor.
INFOROM_OBJECT_VERSION = 0x2080014B
GPU_NODE_RE = re.compile(r"^(?:nvidia|nvidia-rs-rmapi-gpu)\d+$")
DEFAULT_MASKS_PATH = Path(__file__).resolve().parent / "field_masks.json"


def node_kind(dev):
    base = dev.rsplit("/", 1)[-1]
    if base in NODE:
        return NODE[base]
    if GPU_NODE_RE.match(base):
        return "gpu"
    return base


def u32(b, off):
    return struct.unpack_from("<I", b, off)[0] if len(b) >= off + 4 else None


def load_field_masks(path=None):
    if path is None:
        target = DEFAULT_MASKS_PATH
        if not target.is_file():
            return {"controls": {}, "allocs": {}}
    else:
        if not str(path).strip():
            raise FileNotFoundError("field masks path must not be empty")
        target = Path(path)
        if not target.is_file():
            raise FileNotFoundError(f"field masks file not found: {target}")
    data = json.loads(target.read_text())
    return {
        kind: {int(k, 16): v for k, v in data.get(kind, {}).items()}
        for kind in ("controls", "allocs")
    }


def step_of(rec, *, keep_payload=False):
    top = bytes.fromhex(rec["out"])
    nr = int(rec["nr"], 16)
    kind = node_kind(rec["dev"])
    dur_ns = rec.get("dur_ns")
    if rec["rc"] < 0:
        step = {"kind": "ioctl", "node": kind, "nr": nr, "status": f"errno{rec['errno']}"}
    elif kind in ("ctl", "gpu") and int(rec["request"], 16) >> 8 & 0xFF == 0x46:
        if nr == 0x2A:
            step = {"kind": "control", "cmd": u32(top, 8), "size": u32(top, 24), "status": u32(top, 28)}
            if is_inforom_object(step):
                # Older or truncated captures may have no complete input buffer.
                try:
                    raw_input = bytes.fromhex(rec.get("pin", ""))
                except (TypeError, ValueError):
                    raw_input = b""
                if len(raw_input) == 5:
                    step["inforom_object"] = raw_input[:3].hex()
        elif nr == 0x2B:
            sz_off, st_off = (32, 40) if len(top) >= 48 else (24, 28)
            step = {"kind": "alloc", "class": u32(top, 12), "size": u32(top, sz_off), "status": u32(top, st_off)}
        elif nr == 0x29:
            step = {"kind": "free", "status": u32(top, 12)}
        else:
            step = {"kind": "ioctl", "node": kind, "nr": nr, "status": "ok"}
    else:
        step = {"kind": "ioctl", "node": kind, "nr": nr, "status": "ok"}
    # Linux ioctl success does not imply UVM's embedded RM status is successful.
    if kind == "uvm" and rec["rc"] >= 0 and "rm_status" in rec:
        step["rm_status"] = rec["rm_status"]
    if dur_ns is not None:
        step["dur_ns"] = int(dur_ns)
    if keep_payload and "pout" in rec and step["kind"] in ("control", "alloc"):
        step["pout"] = rec["pout"]
    return step


def is_inforom_object(step):
    return (step["kind"] == "control" and step.get("cmd") == INFOROM_OBJECT_VERSION
            and step.get("size") == 5)


def has_inforom_selector(step):
    selector = step.get("inforom_object")
    return isinstance(selector, str) and re.fullmatch(r"[0-9a-f]{6}", selector) is not None


def key(step, use_inforom_object=False):
    k = [step["kind"]]
    for f in ("node", "nr", "cmd", "class"):
        if f in step:
            k.append(f"{f}={step[f]:#x}" if isinstance(step[f], int) and f in ("cmd", "class") else f"{f}={step[f]}")
    if use_inforom_object and is_inforom_object(step):
        k.append(f"inforom_object={step['inforom_object']}")
    return " ".join(k)


def load_raw(path, *, keep_payload=False, expected_sha256=None):
    digest = hashlib.sha256() if expected_sha256 is not None else None
    steps = []
    with open(path, "rb") as handle:
        for line in handle:
            if digest is not None:
                digest.update(line)
            if line.strip():
                steps.append(step_of(json.loads(line), keep_payload=keep_payload))
    if digest is not None:
        actual_sha256 = digest.hexdigest()
        if actual_sha256 != expected_sha256:
            raise ValueError(
                f"candidate digest {actual_sha256} does not match verdict {expected_sha256}"
            )
    return steps


AT_FDCWD = -100
RENAME_NOREPLACE = 1
RENAME_EXCHANGE = 2


def _close_quietly(fd: int) -> None:
    try:
        os.close(fd)
    except OSError:
        pass


class _OutputIdentityError(OSError):
    """An output path changed identity while it was being published."""

    def __init__(self, message, preserved_temporary=None):
        super().__init__(message)
        self.preserved_temporary = preserved_temporary


def _renameat2(old_dir_fd, old_name, new_dir_fd, new_name, flags):
    """Call Linux renameat2 without silently weakening the publication policy."""
    try:
        libc = ctypes.CDLL(None, use_errno=True)
        renameat2 = libc.renameat2
    except (AttributeError, OSError) as exc:
        raise OSError(errno.ENOSYS, "renameat2 is required for atomic output publication") from exc
    renameat2.argtypes = [
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_uint,
    ]
    renameat2.restype = ctypes.c_int
    result = renameat2(
        old_dir_fd,
        os.fsencode(old_name),
        new_dir_fd,
        os.fsencode(new_name),
        flags,
    )
    if result != 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), old_name)


def _open_parent_directory(path):
    target = Path(path)
    name = target.name
    if name in ("", ".", ".."):
        raise ValueError(f"invalid output filename: {path}")
    parent = target.parent
    parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        metadata = os.fstat(fd)
    except BaseException:
        _close_quietly(fd)
        raise
    if metadata.st_uid != os.geteuid():
        os.close(fd)
        raise PermissionError(
            f"refusing output directory not owned by the updater: {parent}"
        )
    if metadata.st_mode & (stat.S_IWGRP | stat.S_IWOTH):
        os.close(fd)
        raise PermissionError(
            f"refusing group/world-writable output directory: {parent}"
        )
    return fd, name


def _paths_alias(first, second):
    """Return whether two paths name one file, failing closed on stat errors."""
    first_path = Path(first)
    second_path = Path(second)
    if os.path.realpath(first_path) == os.path.realpath(second_path):
        return True
    try:
        return os.path.samefile(first_path, second_path)
    except FileNotFoundError:
        return False
    except OSError as exc:
        raise OSError(
            f"cannot compare output paths {first_path} and {second_path}: {exc}"
        ) from exc


def _directory_is_case_insensitive(dir_fd):
    lower_name = f".nv-case-{secrets.token_hex(8)}"
    upper_name = lower_name.upper()
    try:
        fd = os.open(
            lower_name,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC,
            0o600,
            dir_fd=dir_fd,
        )
    except OSError:
        return False
    os.close(fd)
    try:
        lower_metadata = os.stat(lower_name, dir_fd=dir_fd, follow_symlinks=False)
        upper_metadata = os.stat(upper_name, dir_fd=dir_fd, follow_symlinks=False)
        return (
            lower_metadata.st_dev == upper_metadata.st_dev
            and lower_metadata.st_ino == upper_metadata.st_ino
        )
    except OSError:
        return False
    finally:
        try:
            os.unlink(lower_name, dir_fd=dir_fd)
        except FileNotFoundError:
            pass


def _path_identity(path):
    try:
        fd = os.open(
            path,
            os.O_RDONLY | os.O_CLOEXEC | getattr(os, "O_PATH", 0),
        )
    except FileNotFoundError:
        return None
    try:
        metadata = os.fstat(fd)
        return metadata.st_dev, metadata.st_ino
    finally:
        os.close(fd)


def _snapshot_output(dir_fd, name, *, reject_other_writers=False):
    """Pin an existing output entry without following its final symlink."""
    try:
        fd = os.open(
            name,
            os.O_RDONLY
            | os.O_CLOEXEC
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_PATH", 0),
            dir_fd=dir_fd,
        )
    except FileNotFoundError:
        return None, None
    try:
        metadata = os.fstat(fd)
    except BaseException:
        _close_quietly(fd)
        raise
    if not stat.S_ISREG(metadata.st_mode):
        os.close(fd)
        raise ValueError(f"refusing to replace non-regular output {name}")
    if metadata.st_nlink != 1:
        os.close(fd)
        raise ValueError(f"refusing to replace multiply-linked output {name}")
    if metadata.st_uid != os.geteuid():
        os.close(fd)
        raise PermissionError(
            f"refusing to replace output owned by another user: {name}"
        )
    if reject_other_writers and metadata.st_mode & (stat.S_IWGRP | stat.S_IWOTH):
        os.close(fd)
        raise PermissionError(
            f"refusing group/world-writable baseline: {name}"
        )
    return fd, metadata


def _access_acl(fd):
    source = f"/proc/self/fd/{fd}"
    try:
        return os.getxattr(source, "system.posix_acl_access")
    except OSError as exc:
        if exc.errno in (errno.ENODATA, errno.ENOTSUP):
            return None
        raise


def _acl_has_named_writer(acl):
    if acl is None:
        return False
    if len(acl) < 8 or (len(acl) - 4) % 8:
        raise ValueError("malformed POSIX access ACL")
    version = int.from_bytes(acl[:4], "little")
    if version != 2:
        raise ValueError(f"unsupported POSIX access ACL version {version}")
    entries = []
    for offset in range(4, len(acl), 8):
        tag = int.from_bytes(acl[offset:offset + 2], "little")
        permissions = int.from_bytes(acl[offset + 2:offset + 4], "little")
        entries.append((tag, permissions))
    mask_permissions = next(
        (permissions for tag, permissions in entries if tag == 0x10),
        0,
    )
    return any(
        tag in (0x02, 0x08)
        and permissions & 0x02
        and mask_permissions & 0x02
        for tag, permissions in entries
    )


def _clear_access_acl(fd):
    try:
        os.removexattr(fd, "system.posix_acl_access")
    except OSError as exc:
        if exc.errno not in (errno.ENODATA, errno.ENOTSUP):
            raise


def _copy_access_acl(old_fd, new_fd):
    acl = _access_acl(old_fd)
    _clear_access_acl(new_fd)
    if acl is not None:
        os.setxattr(new_fd, "system.posix_acl_access", acl)


def _write_all(fd, payload):
    written = 0
    while written < len(payload):
        try:
            count = os.write(fd, payload[written:])
        except InterruptedError:
            continue
        if count <= 0:
            raise OSError("short write while publishing JSON output")
        written += count


def _prepare_temporary(
    dir_fd,
    data,
    old_fd,
    old_metadata,
    *,
    reject_other_writers=False,
):
    temporary_name = f".nv-rs-json.{os.getpid()}.{secrets.token_hex(8)}"
    fd = os.open(
        temporary_name,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC,
        0o600,
        dir_fd=dir_fd,
    )
    try:
        payload = json.dumps(data, indent=0).encode("utf-8")
        _write_all(fd, payload)
        if old_metadata is None:
            os.fchmod(fd, 0o600)
        else:
            # fchown can clear set-id bits, so restore the exact mode afterwards.
            os.fchown(fd, old_metadata.st_uid, old_metadata.st_gid)
            if reject_other_writers and _acl_has_named_writer(_access_acl(old_fd)):
                raise PermissionError("refusing baseline with a named ACL writer")
            # Clear an inherited default ACL while the staging inode is still
            # mode 0600, then restore the intended mode and access ACL.
            _clear_access_acl(fd)
            os.fchmod(fd, stat.S_IMODE(old_metadata.st_mode))
            _copy_access_acl(old_fd, fd)
        os.fsync(fd)
        close_fd = fd
        fd = -1
        os.close(close_fd)
    except BaseException:
        if fd >= 0:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            os.unlink(temporary_name, dir_fd=dir_fd)
        except FileNotFoundError:
            pass
        raise
    return temporary_name


def _same_published_inode(metadata, expected):
    return (
        metadata.st_dev == expected.st_dev
        and metadata.st_ino == expected.st_ino
        and metadata.st_mode == expected.st_mode
        and metadata.st_nlink == expected.st_nlink
        and metadata.st_uid == expected.st_uid
        and metadata.st_gid == expected.st_gid
        and metadata.st_size == expected.st_size
        and metadata.st_mtime_ns == expected.st_mtime_ns
    )


def _stable_directory_entry_path(dir_fd, name, expected=None):
    try:
        directory = os.readlink(f"/proc/self/fd/{dir_fd}")
    except OSError:
        return None
    candidate = os.path.join(directory, name)
    try:
        metadata = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
        if expected is not None and (
            metadata.st_dev != expected[0] or metadata.st_ino != expected[1]
        ):
            return None
        flags = os.O_RDONLY | os.O_CLOEXEC | getattr(os, "O_NOFOLLOW", 0)
        flags |= getattr(os, "O_PATH", 0)
        candidate_fd = os.open(candidate, flags)
        try:
            candidate_metadata = os.fstat(candidate_fd)
            if (
                candidate_metadata.st_dev != metadata.st_dev
                or candidate_metadata.st_ino != metadata.st_ino
            ):
                return None
        finally:
            os.close(candidate_fd)
    except OSError:
        return None
    return candidate


def _publish_temporary(
    dir_fd,
    name,
    temporary_name,
    old_metadata,
):
    def recovery_text(expected=None):
        recovery_path = _stable_directory_entry_path(
            dir_fd,
            temporary_name,
            expected,
        )
        if recovery_path:
            return f"at {recovery_path}"
        return (
            f"as basename {temporary_name}; no stable directory path is available"
        )
    if old_metadata is None:
        _renameat2(
            dir_fd,
            temporary_name,
            dir_fd,
            name,
            RENAME_NOREPLACE,
        )
        published = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
        return published.st_dev, published.st_ino
    staged_metadata = os.stat(
        temporary_name,
        dir_fd=dir_fd,
        follow_symlinks=False,
    )
    _renameat2(
        dir_fd,
        temporary_name,
        dir_fd,
        name,
        RENAME_EXCHANGE,
    )
    try:
        displaced = os.stat(
            temporary_name,
            dir_fd=dir_fd,
            follow_symlinks=False,
        )
    except OSError as exc:
        raise _OutputIdentityError(
            f"output {name} changed during publication; displaced baseline retained "
            f"{recovery_text()}",
            preserved_temporary=(dir_fd, temporary_name),
        ) from exc
    if _same_published_inode(displaced, old_metadata):
        os.unlink(temporary_name, dir_fd=dir_fd)
        published = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
        return published.st_dev, published.st_ino

    # The destination changed after it was inspected. Exchange the displaced
    # version back, then inspect what was at the destination. If that was the
    # staged inode, the displaced version was restored. Otherwise a newer
    # writer won the race; exchange once more so that newer version remains
    # installed and retain the displaced version for recovery.
    try:
        _renameat2(
            dir_fd,
            temporary_name,
            dir_fd,
            name,
            RENAME_EXCHANGE,
        )
    except OSError as exc:
        raise _OutputIdentityError(
            f"output {name} changed during publication; displaced baseline retained "
            f"{recovery_text((displaced.st_dev, displaced.st_ino))}",
            preserved_temporary=(dir_fd, temporary_name),
        ) from exc
    try:
        prior_destination = os.stat(
            temporary_name,
            dir_fd=dir_fd,
            follow_symlinks=False,
        )
    except OSError as exc:
        try:
            _renameat2(
                dir_fd,
                temporary_name,
                dir_fd,
                name,
                RENAME_EXCHANGE,
            )
        except OSError:
            pass
        raise _OutputIdentityError(
            f"output {name} changed during publication; displaced baseline retained "
            f"{recovery_text((displaced.st_dev, displaced.st_ino))}",
            preserved_temporary=(dir_fd, temporary_name),
        ) from exc
    if _same_published_inode(prior_destination, staged_metadata):
        os.unlink(temporary_name, dir_fd=dir_fd)
        raise _OutputIdentityError(f"output {name} changed during publication")
    try:
        _renameat2(
            dir_fd,
            temporary_name,
            dir_fd,
            name,
            RENAME_EXCHANGE,
        )
    except OSError as exc:
        raise _OutputIdentityError(
            f"output {name} changed during publication; recovery copy retained "
            f"{recovery_text((prior_destination.st_dev, prior_destination.st_ino))}",
            preserved_temporary=(dir_fd, temporary_name),
        ) from exc
    raise _OutputIdentityError(
        f"output {name} changed during publication; displaced baseline retained "
        f"{recovery_text((displaced.st_dev, displaced.st_ino))}",
        preserved_temporary=(dir_fd, temporary_name),
    )


def atomic_write_json_outputs(
    outputs,
    *,
    forbidden_paths=(),
    strict_writer_paths=(),
):
    """Publish one or more JSON outputs under pinned, locked destinations."""
    outputs = list(outputs)
    if not outputs:
        return
    strict_writer_paths = {
        os.path.realpath(path) for path in strict_writer_paths
    }
    for index, (path, _) in enumerate(outputs):
        for other_path, _ in outputs[index + 1:]:
            if _paths_alias(path, other_path):
                raise ValueError(
                    f"output paths must name different files: {path} and {other_path}"
                )
        for forbidden in forbidden_paths:
            if _paths_alias(path, forbidden):
                raise ValueError(
                    f"refusing output path {path} because it aliases {forbidden}"
                )

    directory_fds = []
    destinations = []
    snapshots = []
    temporary_names = []
    published_identities = []
    try:
        by_identity = {}
        recovery_directories = {}
        for path, _ in outputs:
            strict_output = os.path.realpath(path) in strict_writer_paths
            dir_fd, name = _open_parent_directory(path)
            metadata = os.fstat(dir_fd)
            identity = metadata.st_dev, metadata.st_ino
            if identity not in by_identity:
                by_identity[identity] = dir_fd
                directory_fds.append(dir_fd)
                try:
                    recovery_directories[identity] = os.readlink(
                        f"/proc/self/fd/{dir_fd}"
                    )
                except OSError:
                    recovery_directories[identity] = None
            else:
                os.close(dir_fd)
                dir_fd = by_identity[identity]
            destinations.append((
                path,
                dir_fd,
                name,
                strict_output,
                recovery_directories[identity],
            ))
        for _, dir_fd in sorted(
            ((os.fstat(fd).st_dev, os.fstat(fd).st_ino), fd)
            for fd in directory_fds
        ):
            try:
                fcntl.flock(dir_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as exc:
                metadata = os.fstat(dir_fd)
                current_identity = metadata.st_dev, metadata.st_ino
                raise OSError(
                    "output directory lock is already held: "
                    f"{recovery_directories.get(current_identity)}"
                ) from exc
        for dir_fd in directory_fds:
            metadata = os.fstat(dir_fd)
            if metadata.st_uid != os.geteuid() or metadata.st_mode & (
                stat.S_IWGRP | stat.S_IWOTH
            ):
                raise PermissionError("output directory trust changed during locking")

        pinned_entries = set()
        for path, dir_fd, name, _, _ in destinations:
            metadata = os.fstat(dir_fd)
            entry = metadata.st_dev, metadata.st_ino, name
            if entry in pinned_entries:
                raise ValueError(
                    f"output paths share one directory entry: {path}"
                )
            pinned_entries.add(entry)

        case_sensitive = {}
        for path, dir_fd, name, _, _ in destinations:
            metadata = os.fstat(dir_fd)
            directory_identity = metadata.st_dev, metadata.st_ino
            if directory_identity not in case_sensitive:
                case_sensitive[directory_identity] = (
                    not _directory_is_case_insensitive(dir_fd)
                )
        for index, (path, dir_fd, name, _, _) in enumerate(destinations):
            metadata = os.fstat(dir_fd)
            directory_identity = metadata.st_dev, metadata.st_ino
            if case_sensitive[directory_identity]:
                continue
            for other_path, other_dir_fd, other_name, _, _ in destinations[index + 1:]:
                other_metadata = os.fstat(other_dir_fd)
                other_identity = other_metadata.st_dev, other_metadata.st_ino
                if (
                    other_identity == directory_identity
                    and other_name.casefold() == name.casefold()
                ):
                    raise ValueError(
                        "output paths alias on a case-insensitive filesystem: "
                        f"{path} and {other_path}"
                    )

        for path, dir_fd, name, strict_output, _ in destinations:
            old_fd, old_metadata = _snapshot_output(
                dir_fd,
                name,
                reject_other_writers=strict_output,
            )
            snapshots.append((old_fd, old_metadata))
            if old_metadata is not None:
                identity = old_metadata.st_dev, old_metadata.st_ino
                for other_fd, other_metadata in snapshots[:-1]:
                    if other_metadata is not None and (
                        other_metadata.st_dev,
                        other_metadata.st_ino,
                    ) == identity:
                        raise ValueError(
                            f"output paths must name different files: {path}"
                        )
                for forbidden in forbidden_paths:
                    forbidden_identity = _path_identity(forbidden)
                    if forbidden_identity == identity:
                        raise ValueError(
                            f"refusing output path {path} because it aliases {forbidden}"
                        )

        for index, (
            (path, dir_fd, name, strict_output, _),
            (old_fd, old_metadata),
        ) in enumerate(zip(destinations, snapshots)):
            temporary_names.append(
                (
                    dir_fd,
                    _prepare_temporary(
                        dir_fd,
                        outputs[index][1],
                        old_fd,
                        old_metadata,
                        reject_other_writers=strict_output,
                    ),
                )
            )
        for index, (
            (path, dir_fd, name, _, _),
            (_, old_metadata),
        ) in enumerate(zip(destinations, snapshots)):
            temporary_name = temporary_names[index][1]
            published_identities.append(
                _publish_temporary(
                    dir_fd,
                    name,
                    temporary_name,
                    old_metadata,
                )
            )
        for dir_fd in directory_fds:
            try:
                os.fsync(dir_fd)
            except OSError:
                pass
        locations = {}
        for (path, dir_fd, name, _, _), identity in zip(
            destinations,
            published_identities,
        ):
            locations[path] = _stable_directory_entry_path(
                dir_fd,
                name,
                identity,
            )
        return locations
    except BaseException as exc:
        preserved = getattr(exc, "preserved_temporary", None)
        for dir_fd, temporary_name in temporary_names:
            if preserved == (dir_fd, temporary_name):
                continue
            try:
                os.unlink(temporary_name, dir_fd=dir_fd)
            except FileNotFoundError:
                pass
        raise
    finally:
        for old_fd, _ in snapshots:
            if old_fd is not None:
                os.close(old_fd)
        for dir_fd in directory_fds:
            try:
                fcntl.flock(dir_fd, fcntl.LOCK_UN)
            except OSError:
                pass
            os.close(dir_fd)


def atomic_write_json(
    path,
    data,
    *,
    preserve_identity=True,
    reject_other_writers=False,
):
    """Publish JSON atomically, preserving the old file if any write fails."""
    if not preserve_identity:
        raise ValueError("strict output identity is required")
    return atomic_write_json_outputs(
        [(path, data)],
        strict_writer_paths=[path] if reject_other_writers else [],
    )


def cmd_golden(a):
    workloads = {}
    for p in a.raw:
        name = p.rsplit("/", 1)[-1].removesuffix(".jsonl")
        workloads[name] = load_raw(p, keep_payload=a.keep_payload)
    with open(a.output, "w") as fh:
        json.dump({"driver": a.driver, "workloads": workloads}, fh, indent=0)
    print(a.output, {k: len(v) for k, v in workloads.items()})


def control_table(golden):
    counts = Counter()
    for workload, steps in golden["workloads"].items():
        for step in steps:
            if step["kind"] != "control":
                continue
            fields = (step.get("cmd"), step.get("size"), step.get("status"))
            if any(type(field) is not int or field < 0 for field in fields):
                raise ValueError(f"{workload}: incomplete RM control record")
            counts[fields] += 1
    rows = ["# cmd\tparams_size\tstatus\tcount"]
    rows.extend(
        f"{cmd:#x}\t{size}\t{status:#x}\t{count}"
        for (cmd, size, status), count in sorted(counts.items())
    )
    return "\n".join(rows) + "\n"


def cmd_controls(a):
    try:
        with open(a.golden) as fh:
            table = control_table(json.load(fh))
    except (OSError, ValueError, KeyError, TypeError) as exc:
        print(f"error: {a.golden}: {exc}", file=sys.stderr)
        return 1
    sys.stdout.write(table)
    return 0


def has_uvm_status(step):
    return step.get("node") == "uvm" and step["status"] == "ok" and "rm_status" in step


def sig(step, use_inforom_object=False):
    return key(step, use_inforom_object) + f" status={step['status']}"


def _mask_rule_for(step, masks):
    if step["kind"] == "control" and step.get("cmd") is not None:
        return masks["controls"].get(step["cmd"], {})
    if step["kind"] == "alloc" and step.get("class") is not None:
        return masks["allocs"].get(step["class"], {})
    return {}


def _apply_ignore_ranges(buf: bytearray, ranges):
    masked = [False] * len(buf)
    for pair in ranges:
        off, length = int(pair[0]), int(pair[1])
        for idx in range(max(0, off), min(len(buf), off + length)):
            buf[idx] = 0
            masked[idx] = True
    return masked


def compare_step_payload(gs, cs, masks):
    """Compare masked `pout` buffers between golden and candidate steps.

    Returns `(compared_bytes, matching_bytes, strict_byte_diffs, volatile_byte_diffs)`.
    """
    gp_hex = gs.get("pout")
    cp_hex = cs.get("pout")
    if not gp_hex or not cp_hex or gs.get("status") != 0 or cs.get("status") != 0:
        return 0, 0, [], []
    gb = bytearray.fromhex(gp_hex)
    cb = bytearray.fromhex(cp_hex)
    n = min(len(gb), len(cb))
    if n == 0 and len(gb) == len(cb):
        return 0, 0, [], []
    rule = _mask_rule_for(gs, masks)
    ignored = _apply_ignore_ranges(gb, rule.get("ignore_ranges", []))
    _apply_ignore_ranges(cb, rule.get("ignore_ranges", []))
    volatile_mask = [False] * n
    for pair in rule.get("volatile_ranges", []):
        off, length = int(pair[0]), int(pair[1])
        for idx in range(max(0, off), min(n, off + length)):
            volatile_mask[idx] = True

    compared = 0
    matched = 0
    strict_diffs = []
    vol_diffs = []
    for idx in range(n):
        if ignored[idx]:
            continue
        if volatile_mask[idx]:
            if gb[idx] != cb[idx]:
                vol_diffs.append({"offset": idx, "stock": f"{gb[idx]:02x}", "ours": f"{cb[idx]:02x}"})
            continue
        compared += 1
        if gb[idx] == cb[idx]:
            matched += 1
        else:
            strict_diffs.append({"offset": idx, "stock": f"{gb[idx]:02x}", "ours": f"{cb[idx]:02x}"})
    if len(gb) != len(cb):
        strict_diffs.append({"offset": n, "stock_len": len(gb), "ours_len": len(cb)})
    return compared, matched, strict_diffs, vol_diffs


def _percentile(sorted_vals, pct):
    if not sorted_vals:
        return None
    idx = min(len(sorted_vals) - 1, max(0, int(round((pct / 100.0) * (len(sorted_vals) - 1)))))
    return sorted_vals[idx]


def analyze_workload(name, gold, cand, *, masks=None, diff_payload=False):
    """Diff two workloads and return `(issues, metrics)`."""
    masks = masks or {"controls": {}, "allocs": {}}
    # Preserve legacy alignment and divergence labels if either trace lacks
    # complete selectors for any of its InfoROM object queries.
    use_inforom_object = all(
        has_inforom_selector(step)
        for steps in (gold, cand)
        for step in steps
        if is_inforom_object(step)
    )
    # Parameter size is part of the RM control/alloc identity.
    def alignment_key(step):
        return key(step, use_inforom_object), step.get("size")

    gk = [alignment_key(s) for s in gold]
    ck = [alignment_key(s) for s in cand]
    def unmatched_sig(step):
        signature = sig(step, use_inforom_object)
        # An accepted divergence must keep its identity even when another
        # size disappears, and must never accept an unrecorded size.
        if step["kind"] in ("control", "alloc"):
            signature += f" size={step.get('size')}"
        if has_uvm_status(step):
            signature += f" rm_status={step['rm_status']}"
        return signature

    sm = difflib.SequenceMatcher(None, gk, ck, autojunk=False)
    issues = []
    payload_issues = []
    payload_mismatches = []

    matched_steps = 0
    status_matches = 0
    not_supported_fallbacks = 0
    payload_checked_steps = 0
    payload_exact_matches = 0
    payload_bytes_compared = 0
    payload_bytes_matched = 0
    volatile_payload_steps = 0

    for op, g0, g1, c0, c1 in sm.get_opcodes():
        if op == "equal":
            for gs, cs, (label, _) in zip(gold[g0:g1], cand[c0:c1], gk[g0:g1]):
                matched_steps += 1
                if gs["status"] == cs["status"]:
                    if has_uvm_status(gs) and gs["rm_status"] != cs.get("rm_status"):
                        issues.append(f"{name}: {key(gs)}: stock UVM rm_status={gs['rm_status']} "
                                      f"ours rm_status={cs.get('rm_status', 'unrecorded')}")
                    else:
                        status_matches += 1
                elif gs["status"] == 0 and cs["status"] == 0x56:
                    not_supported_fallbacks += 1
                if gs["status"] != cs["status"] or gs.get("size") != cs.get("size"):
                    issues.append(f"{name}: {label}: stock status={gs['status']} size={gs.get('size')} "
                                  f"ours status={cs['status']} size={cs.get('size')}")
                elif diff_payload:
                    if gs.get("status") == 0 and cs.get("status") == 0 and gs.get("pout") and not cs.get("pout"):
                        payload_checked_steps += 1
                        issue = f"{name}: {label}: missing candidate payload"
                        payload_issues.append(issue)
                        payload_mismatches.append({
                            "issue": issue,
                            "first_diff": {"offset": 0, "stock_len": len(gs["pout"]) // 2, "ours_len": 0},
                            "differing_bytes": len(gs["pout"]) // 2,
                            "compared_bytes": 0,
                        })
                        continue
                    cmp_b, mat_b, s_diffs, v_diffs = compare_step_payload(gs, cs, masks)
                    if cmp_b > 0 or s_diffs:
                        payload_checked_steps += 1
                        payload_bytes_compared += cmp_b
                        payload_bytes_matched += mat_b
                        if not s_diffs:
                            payload_exact_matches += 1
                        else:
                            issue = f"{name}: {label}: payload mismatch"
                            payload_issues.append(issue)
                            payload_mismatches.append({
                                "issue": issue,
                                "first_diff": s_diffs[0],
                                "differing_bytes": len(s_diffs),
                                "compared_bytes": cmp_b,
                            })
                    if v_diffs:
                        volatile_payload_steps += 1
        else:
            for gs in gold[g0:g1]:
                issues.append(f"{name}: missing in ours: {unmatched_sig(gs)}")
            for cs in cand[c0:c1]:
                issues.append(f"{name}: extra in ours: {unmatched_sig(cs)}")

    gold_durs = sorted(s["dur_ns"] for s in gold if "dur_ns" in s)
    cand_durs = sorted(s["dur_ns"] for s in cand if "dur_ns" in s)
    metrics = {
        "workload": name,
        "stock_steps": len(gold),
        "ours_steps": len(cand),
        "matched_steps": matched_steps,
        "status_matches": status_matches,
        "status_match_rate_pct": round(100.0 * status_matches / matched_steps, 2) if matched_steps else 100.0,
        "not_supported_fallbacks": not_supported_fallbacks,
        "payload_checked_steps": payload_checked_steps,
        "payload_exact_matches": payload_exact_matches,
        "payload_step_match_rate_pct": (
            round(100.0 * payload_exact_matches / payload_checked_steps, 2) if payload_checked_steps else None
        ),
        "payload_byte_match_rate_pct": (
            round(100.0 * payload_bytes_matched / payload_bytes_compared, 2) if payload_bytes_compared else None
        ),
        "volatile_payload_steps": volatile_payload_steps,
        "payload_mismatches": payload_mismatches,
        "latency_ns": {
            "stock_p50": _percentile(gold_durs, 50),
            "stock_p99": _percentile(gold_durs, 99),
            "ours_p50": _percentile(cand_durs, 50),
            "ours_p99": _percentile(cand_durs, 99),
        },
    }
    return issues + payload_issues, metrics


def _load_baseline(path):
    baseline_path = Path(path)
    try:
        parent_fd = os.open(
            baseline_path.parent,
            os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC,
        )
    except FileNotFoundError:
        return set()
    try:
        fcntl.flock(parent_fd, fcntl.LOCK_SH)
        try:
            baseline_fd = os.open(
                baseline_path.name,
                os.O_RDONLY | os.O_CLOEXEC | getattr(os, "O_NOFOLLOW", 0),
                dir_fd=parent_fd,
            )
        except FileNotFoundError:
            return set()
        try:
            with os.fdopen(baseline_fd, "r", closefd=False) as handle:
                entries = json.load(handle)
        finally:
            try:
                os.close(baseline_fd)
            except OSError:
                pass
        return {
            item.split(": payload mismatch at +", 1)[0] + ": payload mismatch"
            if ": payload mismatch at +" in item
            else item
            for item in entries
        }
    finally:
        try:
            fcntl.flock(parent_fd, fcntl.LOCK_UN)
        except OSError:
            pass
        os.close(parent_fd)


def cmd_diff(a):
    if a.update_baseline and not a.baseline:
        print("error: --update-baseline requires --baseline", file=sys.stderr)
        return 2
    mask_target = DEFAULT_MASKS_PATH if a.masks is None else Path(a.masks)
    output_paths = [Path(path) for path in (a.json_report, a.baseline) if path]
    try:
        for path in output_paths:
            if _paths_alias(path, mask_target):
                print(
                    f"error: refusing output path {path} because it aliases masks file {mask_target}",
                    file=sys.stderr,
                )
                return 2
        if a.baseline and a.json_report and _paths_alias(a.baseline, a.json_report):
            print("error: --json-report and --baseline must name different files", file=sys.stderr)
            return 2
    except OSError as exc:
        print(f"error: cannot validate output destinations: {exc}", file=sys.stderr)
        return 2
    expected_sha256 = None
    expected_records = None
    if a.require_verdict:
        candidate_path = Path(a.candidate)
        verdict_path = candidate_path.with_suffix(".verdict")
        try:
            verdict_line = next(
                (line.strip() for line in verdict_path.read_text().splitlines() if line.strip()),
                "",
            )
        except OSError as exc:
            print(f"error: cannot read companion verdict {verdict_path}: {exc}", file=sys.stderr)
            return 2
        verdict_match = re.fullmatch(
            r"exit=0 records=([0-9]+) capture=complete sha256=([0-9a-f]{64})",
            verdict_line,
        )
        if verdict_match is None:
            print(
                f"error: companion verdict {verdict_path} does not report a successful digest-bound result",
                file=sys.stderr,
            )
            return 2
        expected_sha256 = verdict_match.group(2)
        try:
            expected_records = int(verdict_match.group(1))
        except ValueError:
            print(
                f"error: companion verdict {verdict_path} does not report a successful digest-bound result",
                file=sys.stderr,
            )
            return 2
        if not candidate_path.is_file() or candidate_path.stat().st_size == 0:
            print(f"error: candidate capture is missing or empty: {candidate_path}", file=sys.stderr)
            return 2
    masks = load_field_masks(a.masks)
    if a.gold_raw:
        gold = load_raw(a.golden, keep_payload=True)
    else:
        with open(a.golden) as fh:
            golden = json.load(fh)["workloads"]
        if a.workload not in golden:
            print(f"error: workload {a.workload!r} not found in golden (available: {sorted(golden)})", file=sys.stderr)
            return 1
        gold = golden[a.workload]

    name = a.workload
    has_gold_payload = any("pout" in s for s in gold)
    diff_payload = bool(a.diff_payload or (a.gold_raw and has_gold_payload))
    try:
        cand = load_raw(
            a.candidate,
            keep_payload=diff_payload or has_gold_payload,
            expected_sha256=expected_sha256,
        )
    except (OSError, ValueError, TypeError, json.JSONDecodeError) as exc:
        print(f"error: {a.candidate}: {exc}", file=sys.stderr)
        return 2
    if expected_records is not None and len(cand) != expected_records:
        print(
            f"error: {a.candidate}: contains {len(cand)} records, verdict reports {expected_records}",
            file=sys.stderr,
        )
        return 2
    issues, metrics = analyze_workload(name, gold, cand, masks=masks, diff_payload=diff_payload)

    if a.baseline and not a.update_baseline:
        try:
            baseline = _load_baseline(a.baseline)
        except (OSError, ValueError, TypeError) as exc:
            print(f"error: cannot read baseline {a.baseline}: {exc}", file=sys.stderr)
            return 2
    else:
        baseline = set()
    new = [i for i in issues if i not in baseline]
    fixed = baseline - set(issues)
    payload_info = ""
    if metrics["payload_checked_steps"]:
        payload_info = (
            f", payload {metrics['payload_exact_matches']}/{metrics['payload_checked_steps']} "
            f"({metrics['payload_byte_match_rate_pct']}% bytes)"
        )
    print(f"{name}: stock {len(gold)} steps, ours {len(cand)}, status {metrics['status_match_rate_pct']}%{payload_info}, "
          f"divergences {len(issues)} (new {len(new)}, fixed {len(fixed)})")
    for i in new[: a.limit]:
        print("  NEW", i)
    outputs = []
    published_locations = {}
    if a.json_report:
        report = {"metrics": metrics, "divergences": issues, "new": new, "fixed": sorted(fixed)}
        outputs.append((a.json_report, report))
    if a.update_baseline:
        outputs.append((a.baseline, sorted(issues)))
    if outputs:
        try:
            published_locations = atomic_write_json_outputs(
                outputs,
                forbidden_paths=[mask_target],
                strict_writer_paths=[path for path, _ in outputs],
            )
        except (OSError, ValueError) as exc:
            print(f"error: could not atomically publish output: {exc}", file=sys.stderr)
            return 2
    if a.update_baseline:
        published_baseline = published_locations.get(a.baseline)
        if published_baseline is None:
            print("baseline written (location could not be verified)")
        else:
            print("baseline written", published_baseline)
        return 0
    return 1 if new else 0


def cmd_score(a):
    with open(a.golden) as fh:
        golden = json.load(fh)["workloads"]
    masks = load_field_masks(a.masks)
    results = []
    for spec in a.pairs:
        if ":" not in spec:
            print(f"error: expected WORKLOAD:CANDIDATE.jsonl, got {spec!r}", file=sys.stderr)
            return 2
        wname, cpath = spec.split(":", 1)
        if wname not in golden:
            print(f"error: workload {wname!r} not in golden", file=sys.stderr)
            return 1
        gold = golden[wname]
        has_payload = any("pout" in s for s in gold)
        cand = load_raw(cpath, keep_payload=a.diff_payload or has_payload)
        issues, metrics = analyze_workload(wname, gold, cand, masks=masks, diff_payload=a.diff_payload or has_payload)
        results.append({"metrics": metrics, "divergence_count": len(issues)})
    summary = {"workloads": results}
    if a.json_report:
        mask_target = (DEFAULT_MASKS_PATH if a.masks is None else Path(a.masks)).resolve()
        if Path(a.json_report).resolve() == mask_target:
            print(f"error: refusing to overwrite masks file {mask_target} with --json-report", file=sys.stderr)
            return 2
        Path(a.json_report).parent.mkdir(parents=True, exist_ok=True)
        Path(a.json_report).write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary, indent=2))
    return 0


def main(argv=None):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("golden")
    g.add_argument("raw", nargs="+")
    g.add_argument("-o", "--output", required=True)
    g.add_argument("--driver", default="stock 620.73.04 (open modules, kernel 7.3.6, RTX 4060 Laptop)")
    g.add_argument("--keep-payload", action="store_true", help="Include pout hex payloads on control/alloc steps")
    g.set_defaults(fn=cmd_golden)
    c = sub.add_parser("controls", help="Summarize RM control counts as TSV")
    c.add_argument("golden")
    c.set_defaults(fn=cmd_controls)
    d = sub.add_parser("diff")
    d.add_argument("golden")
    d.add_argument("workload")
    d.add_argument("candidate")
    d.add_argument("--baseline")
    d.add_argument("--update-baseline", action="store_true")
    d.add_argument(
        "--require-verdict",
        action="store_true",
        help="Require the candidate's companion .verdict to report exit=0",
    )
    d.add_argument("--limit", type=int, default=40)
    d.add_argument("--gold-raw", action="store_true", help="Treat GOLDEN argument as a raw .jsonl capture instead of golden JSON")
    d.add_argument("--diff-payload", action="store_true", help="Compare masked pout byte payloads for matched OK steps")
    d.add_argument("--masks", default=None, help="Path to field_masks.json")
    d.add_argument(
        "--json-report",
        default=None,
        help=(
            "Write structured metrics & divergence report JSON; the parent "
            "directory must be updater-owned and not group/world-writable"
        ),
    )
    d.set_defaults(fn=cmd_diff)
    s = sub.add_parser("score")
    s.add_argument("golden")
    s.add_argument("pairs", nargs="+", metavar="WORKLOAD:CANDIDATE.jsonl")
    s.add_argument("--diff-payload", action="store_true")
    s.add_argument("--masks", default=None)
    s.add_argument("--json-report", default=None)
    s.set_defaults(fn=cmd_score)
    a = ap.parse_args(argv)
    return a.fn(a) or 0


if __name__ == "__main__":
    sys.exit(main())
