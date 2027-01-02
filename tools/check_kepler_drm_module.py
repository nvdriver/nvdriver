#!/usr/bin/env python3
"""Check the built Kepler display module (pure C, no Rust object): no GOT relocations and no
SIMD/x87 code, the same module-loader rules tools/check_kernel_module.py applies to nvidia_rs.ko.
Skips quietly when the kernel configuration did not build the module."""
import re
import shutil
import subprocess
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[1]
module = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "kernel-open/nvidia_rs_kepler_drm.ko"
if not module.exists():
    print(f"check_kepler_drm_module: {module.name} not built on this kernel; skipped")
    raise SystemExit(0)
for tool in ("readelf", "objdump"):
    if shutil.which(tool) is None:
        raise SystemExit(f"check_kepler_drm_module: {tool} is required")


def run(*args):
    return subprocess.check_output(args, text=True, env={"LC_ALL": "C"})


relocs = run("readelf", "-rW", str(module))
got = sorted(set(re.findall(r"R_X86_64_\w*GOT\w*|R_AARCH64_\w*GOT\w*", relocs)))
simd = re.search(r"%(?:[xyz]mm\d+|mm\d)\b|\bf(?:ld|st|add|mul)\w*\s", run("objdump", "-d", str(module)))
problems = []
if got:
    problems.append("GOT relocations " + ", ".join(got))
if simd:
    problems.append("SIMD/x87 instruction near " + simd.group(0).strip())
if problems:
    raise SystemExit(f"check_kepler_drm_module: {module.name}: " + "; ".join(problems))
print(f"check_kepler_drm_module: {module.name} ok")
