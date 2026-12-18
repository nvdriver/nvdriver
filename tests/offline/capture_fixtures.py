"""Shared fixtures for offline capture-wrapper tests."""
from __future__ import annotations

from pathlib import Path
import shutil


CAPTURE_TOOL_NAMES = (
    "capture_stock.sh",
    "capture_fs.py",
    "capture_paths.py",
    "nv_ioctl_capture.c",
)


def copy_capture_tools(root: Path, source_root: Path) -> Path:
    """Copy the capture wrapper and helpers into an isolated test checkout."""
    tools = root / "tools/ioctl_capture"
    tools.mkdir(parents=True)
    for name in CAPTURE_TOOL_NAMES:
        shutil.copyfile(source_root / "tools/ioctl_capture" / name, tools / name)
    return tools


def fake_capture_writer(root: Path) -> Path:
    """Create a workload that emits the capture writer registration protocol."""
    writer = root / "fake-capture-writer.sh"
    writer.write_text(
        "#!/bin/sh\n"
        "pid=$$\n"
        "printf 'started pid=%s instance=fake\\n' \"$pid\" > "
        "\"$NV_CAPTURE_STATUS.started.$pid.fake\"\n"
        "printf 'complete=1 pid=%s instance=fake\\n' \"$pid\" > "
        "\"$NV_CAPTURE_STATUS.done.$pid.fake\"\n"
        "exec \"$@\"\n"
    )
    writer.chmod(0o755)
    return writer
