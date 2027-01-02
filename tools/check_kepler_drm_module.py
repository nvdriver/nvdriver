#!/usr/bin/env python3
"""Check the built Kepler display module (pure C, no Rust object): no GOT relocations and no
SIMD/x87/NEON/FP code, the same module-loader rules tools/check_kernel_module.py applies to
nvidia_rs.ko. Skips quietly when the kernel configuration did not build the module."""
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


_RE_A64_INS = re.compile(r"^\s*([0-9a-f]+):\s+(?:(?:[0-9a-f]{2}\s+){4}|[0-9a-f]{8}\s+)(.+)$")
_RE_A64_STRIP = re.compile(r"\b[0-9a-f]+\s+<[^>]+>|<[^>]+>|//.*")
_RE_A64_BRANCH = re.compile(r"^(?:b(?:\.[a-z]+)?|bl|cbn?z|tbn?z|adrp?)$")
_RE_A64_REG = re.compile(r"\b[vqdsbh](?:[0-9]|[12][0-9]|3[01])\b")
_RE_X86_INS = re.compile(r"^\s*[0-9a-f]+:\s+(?:[0-9a-f]{2}\s+)+\t([^\n]+)$")
_RE_X86_PREFIX = re.compile(
    r"^(?:(?:rep[nez]?|lock|data16|addr16|data32|addr32|cs|ds|es|fs|gs|ss|notrack|bnd|rex(?:\.[WRXBwrxb]+)?|cs\.|ds\.)\s+)+"
)
_RE_X86_X87_OR_SIMD = re.compile(
    r"^(?:f\w*|emms|vzeroupper|vzeroall|ldmxcsr|stmxcsr)\b"
)
_RE_X86_SIMD_REG = re.compile(r"%(?:[xyz]mm\d+|mm\d|k[0-7]|st(?:\(\d+\))?)\b")

relocs = run("readelf", "-rW", str(module))
got = sorted(set(re.findall(r"R_X86_64_\w*GOT\w*|R_AARCH64_\w*GOT\w*", relocs)))
got_sections = sorted(
    set(re.findall(r"Relocation section '(\.rela?\.got(?:\.[^']*)?)'", relocs))
)
header = run("readelf", "-h", str(module))
disasm = run("objdump", "-d", str(module))
problems = []
if got:
    problems.append("GOT relocations " + ", ".join(got))
if got_sections:
    problems.append("GOT relocation sections " + ", ".join(got_sections))
if "AArch64" in header:
    for line in disasm.splitlines():
        m = _RE_A64_INS.match(line)
        if not m:
            continue
        cleaned = _RE_A64_STRIP.sub("", m.group(2)).strip()
        parts = cleaned.split(None, 1)
        if not parts or _RE_A64_BRANCH.match(parts[0]):
            continue
        if len(parts) > 1 and _RE_A64_REG.search(parts[1]):
            problems.append("AArch64 NEON/FP instruction near " + cleaned)
            break
else:
    for line in disasm.splitlines():
        m = _RE_X86_INS.match(line)
        if not m:
            continue
        ins = m.group(1).strip()
        if _RE_X86_SIMD_REG.search(ins):
            problems.append("SIMD/x87 instruction near " + ins)
            break
        stripped = _RE_X86_PREFIX.sub("", ins)
        if _RE_X86_X87_OR_SIMD.match(stripped):
            problems.append("SIMD/x87 instruction near " + ins)
            break
if problems:
    raise SystemExit(f"check_kepler_drm_module: {module.name}: " + "; ".join(problems))
print(f"check_kepler_drm_module: {module.name} ok")
