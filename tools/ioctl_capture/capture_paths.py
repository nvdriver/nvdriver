"""Shared private lock paths for capture and replay tools."""
from __future__ import annotations

import hashlib
import os
from pathlib import Path
import stat


def private_lock_directory(prefix: str, uid: int) -> Path:
    runtime = Path(f"/run/user/{uid}")
    if not runtime.is_dir():
        runtime = Path("/tmp")
    lock_directory = runtime / f"{prefix}-{uid}"
    lock_directory.mkdir(exist_ok=True, mode=0o700)
    metadata = os.lstat(lock_directory)
    if not stat.S_ISDIR(metadata.st_mode):
        raise PermissionError(f"lock path is not a directory: {lock_directory}")
    if metadata.st_uid != uid:
        raise PermissionError(f"lock directory has the wrong owner: {lock_directory}")
    if stat.S_IMODE(metadata.st_mode) & 0o077:
        raise PermissionError(f"lock directory is not private: {lock_directory}")
    if not metadata.st_mode & stat.S_IWUSR:
        raise PermissionError(f"lock directory is not writable: {lock_directory}")
    return lock_directory


def capture_lock_path(destination: str, uid: int) -> Path:
    lock_directory = private_lock_directory("nvdriver-capture-locks", uid)
    canonical = os.path.realpath(destination)
    digest = hashlib.sha256(os.fsencode(canonical)).hexdigest()
    return lock_directory / f"{digest}.lock"
