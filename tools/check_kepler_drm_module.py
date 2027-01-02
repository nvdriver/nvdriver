#!/usr/bin/env python3
"""Check the built Kepler display module (pure C, no Rust object): no GOT relocations and no
SIMD/x87 code, the same module-loader rules tools/check_kernel_module.py applies to nvidia_rs.ko.
Skips quietly when the kernel configuration did not build the module."""
import os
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

tools = {}
for name in ("readelf", "objdump"):
    path = shutil.which(name)
    if path is None:
        raise SystemExit(f"check_kepler_drm_module: {name} is required")
    tools[name] = path

env = dict(os.environ)
env["LC_ALL"] = "C"


def run(tool, *args):
    return subprocess.check_output([tools[tool], *args], text=True, env=env)


relocs = run("readelf", "-rW", str(module))
got = sorted(set(re.findall(r"R_X86_64_\w*GOT\w*|R_AARCH64_\w*GOT\w*", relocs)))
got_sections = sorted(
    set(re.findall(r"Relocation section '(\.rela?\.got(?:\.[^']*)?)'", relocs))
)
simd = re.search(
    r"%(?:[xyz]mm\d+|mm\d|st(?:\(\d+\))?)\b|\bf(?:ld|st|add|sub|mul|div)\w*\s",
    run("objdump", "-d", str(module)),
)
problems = []
if got:
    problems.append("GOT relocations " + ", ".join(got))
if got_sections:
    problems.append("GOT relocation sections " + ", ".join(got_sections))
if simd:
    problems.append("SIMD/x87 instruction near " + simd.group(0).strip())
if problems:
    raise SystemExit(f"check_kepler_drm_module: {module.name}: " + "; ".join(problems))
print(f"check_kepler_drm_module: {module.name} ok")
