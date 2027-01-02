# SPDX-License-Identifier: MIT
"""Source revision check shared by host benchmark scripts."""

import hashlib
from pathlib import Path
import subprocess

from _bench_subprocess import GIT_TIMEOUT

ROOT = Path(__file__).resolve().parents[1]


def verify_source(root, revision, path):
    """Return the SHA-256 of root/path, or raise ValueError if it differs from revision."""
    raw = (root / path).read_bytes()
    if raw != subprocess.check_output(["git", "show", f"{revision}:{path}"], cwd=ROOT, timeout=GIT_TIMEOUT):
        raise ValueError(f"benchmark source differs from {revision}:{path}")
    return hashlib.sha256(raw).hexdigest()
