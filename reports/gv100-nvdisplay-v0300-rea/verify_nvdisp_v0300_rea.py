#!/usr/bin/env python3
"""Verify Volta GV100 NvDisplay v03_00 REA derivations against stock R580.178.04 nv-kernel.o_binary.

Checks [D] static disassembly provenance only (no live hardware access):
  1. Exact file size and SHA-256 of canonical stock-580.178.04 nv-kernel.o_binary.
  2. Exact ELF .text VA (st_value) and byte size (st_size) of all 68 verified symbols.
  3. Expected PRI register immediates, bitmasks, shifts, and magic constants in objdump -d
     output for each function, plus Volta display class IDs (0xc370/0xc37d/0xc37e/0xc37b/0xc37a).

Exits 0 with a skip notice when the stock binary is absent unless --require-binary is set,
so offline CI environments without proprietary binaries remain green.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import struct
import subprocess
import sys

EXPECTED_SIZE = 112_677_456
EXPECTED_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"

DEFAULT_BINARY_CANDIDATES = (
    pathlib.Path("target/stock-580.178.04/nv-kernel.o_binary"),
)

# (580.178.04 symbol, VA, size, 580.196.07 comment ID or "", required regex patterns in objdump -d)
SYMBOL_CHECKS: tuple[tuple[str, int, int, str, tuple[str, ...]], ...] = (
    # 3.1 Init & SW Capability Mirroring
    ("_nv024512rm", 0x00435C00, 1546, "_nv024514rm", (r"0x640000", r"0x640004", r"0x640144", r"0x640608")),
    ("_nv022949rm", 0x00407290, 1515, "_nv022951rm", (r"0x610054", r"0x62e00c", r"0x62e010", r"0x62e014", r"0x640020")),
    ("_nv024766rm", 0x0040F400, 78, "_nv024768rm", (r"0x6405e8",)),
    ("_nv023967rm", 0x003B8280, 125, "_nv023969rm", (r"0x610078",)),
    # 3.2 Display Instance Memory
    ("_nv025114rm", 0x003AE6F0, 341, "_nv025116rm", (r"0x610010", r"0x610014", r"0x7fffffff", r"0xffff")),
    ("_nv037474rm", 0x002CE3A0, 7, "_nv037480rm", ()),
    ("_nv037477rm", 0x002CE380, 27, "_nv037483rm", (r"0x10000", r"0x2000")),
    ("_nv037483rm", 0x002CE3B0, 23, "_nv037489rm", (r"0x2000", r"0xdffe")),
    ("_nv037480rm", 0x002CE3D0, 149, "_nv037486rm", (r"0x3fc", r"0x3c0", r"0x3ff")),
    ("_nv037471rm", 0x002CE470, 30, "_nv037477rm", (r"0x3fff", r"0x1ffc000", r"shl\s+\$0x19")),
    ("_nv037463rm", 0x002CE490, 775, "_nv037469rm", (r"0x100000",)),
    # 3.3 Channel Lifecycle & Class IDs
    ("_nv040104rm", 0x002C60A0, 749, "", (r"0xc37d", r"0xc37e", r"0xc37b", r"0xc37a")),
    ("_nv022650rm", 0x003AB060, 2358, "_nv022652rm", (r"0xffff",)),
    ("_nv024778rm", 0x003AE590, 217, "_nv024780rm", ()),
    ("_nv025144rm", 0x003AE680, 82, "_nv025146rm", (r"0x610b2c", r"0x3fff")),
    ("_nv040163rm", 0x002D1DB0, 533, "_nv040169rm", (r"0x6104e0", r"0x4010", r"0x6104e4", r"0x610564", r"0x610604")),
    ("_nv023378rm", 0x003AE8C0, 126, "_nv023380rm", (r"0x611020", r"0x611024")),
    ("_nv040092rm", 0x002D0450, 154, "_nv040098rm", (r"0xffff",)),
    ("_nv040094rm", 0x002D1350, 358, "_nv040100rm", ()),
    # 3.4 PDISP & PMC Interrupts / Head Timing
    ("_nv041492rm", 0x002CED80, 50, "_nv041500rm", (r"0x611d80", r"shr\s+\$1,%eax")),
    ("_nv041484rm", 0x002D1800, 163, "_nv041492rm", (r"0x611ec0", r"0x611c00")),
    ("_nv041475rm", 0x002CEED0, 623, "", (r"0x611800",)),
    ("_nv023440rm", 0x003B41D0, 190, "_nv023442rm", (r"0x611d80", r"0x611da4", r"0x611dac")),
    ("_nv024677rm", 0x003B07C0, 919, "_nv024679rm", (r"0x611ec0", r"0x611c30", r"0x611c34")),
    ("_nv023894rm", 0x00434200, 531, "_nv023896rm", (r"0x611900", r"0x611960", r"0x611848", r"0xffffffff")),
    ("_nv023625rm", 0x00421C90, 1357, "_nv023627rm", (r"0x612080", r"0x611848", r"0x611870", r"0x611874")),
    ("_nv037641rm", 0x007A4DB0, 262, "_nv037647rm", ()),
    # 3.5 Supervisor State Machine
    ("_nv024210rm", 0x003B15A0, 431, "_nv024212rm", (r"0x6107a8", r"0x6107ac")),
    ("_nv022941rm", 0x003AF120, 387, "_nv022943rm", (r"0x6107a8", r"0x6107ac", r"0x80000000")),
    # 3.6 VPLL + VPLL_CFG2[11] All-Head Errata & CMGR
    ("_nv020580rm", 0x00236800, 76, "_nv020582rm", (r"0x614140",)),
    ("_nv020603rm", 0x00221BB0, 648, "_nv020605rm", (r"0x61412c", r"0x614140")),
    ("_nv020857rm", 0x00227590, 832, "_nv020859rm", (r"0x61414c", r"test\s+\$0x8,%ah", r"and\s+\$0xf7,%ah", r"0x614144", r"0x614150", r"0x614154")),
    ("_nv021039rm", 0x00228A60, 575, "_nv021041rm", (r"0x614144", r"0x61412c")),
    ("_nv024313rm", 0x00367350, 192, "", (r"0x612200",)),
    ("_nv056946rm", 0x0037BFC0, 263, "", (r"0x612300",)),
    ("_nv022896rm", 0x003D7220, 298, "_nv022898rm", (r"0x612304",)),
    ("_nv024560rm", 0x0039D8D0, 106, "", (r"0x612308",)),
    # 3.7 IHUB / IMP Mempool & Hidden Critical Watermarks
    ("_nv038986rm", 0x003BE430, 1127, "_nv038992rm", (r"0x62e000", r"shr\s+\$0x1e", r"\$0x20,%eax", r"0x628000", r"0x62c000")),
    ("_nv038802rm", 0x003E5090, 90, "_nv038808rm", (r"0x62e024", r"0x40000000")),
    ("_nv038805rm", 0x003D6350, 499, "_nv038811rm", (r"0x62e000", r"0x612078", r"0x628034", r"0x2a80", r"0x18f", r"0x60000000", r"0x62e018", r"0x80000000")),
    ("_nv039027rm", 0x003C0200, 1530, "_nv039033rm", (r"0x628000", r"0x62c000", r"0x62e018", r"0x80000000")),
    ("_nv039035rm", 0x003D5090, 1280, "_nv039041rm", (r"0x628030", r"0x628034", r"0x62c030", r"0x62c034", r"0x1fffffff")),
    ("_nv039037rm", 0x003E6720, 260, "_nv039043rm", (r"0x628034", r"0x62c034", r"0x1fffffff")),
    # 3.8 SOR & SF DP 1.4 / HDMI 2.0
    ("_nv057056rm", 0x003E9B40, 471, "_nv057062rm", (r"0x61c040", r"0x8000", r"0x61c060", r"0x28000", r"0x61c030", r"0x61c004", r"0x80000001")),
    ("_nv056929rm", 0x003EA190, 222, "_nv056935rm", (r"0x61c00c", r"0xf0f0f0ff", r"0x5050300")),
    ("_nv057078rm", 0x003E2810, 335, "_nv057084rm", (r"0x61c1b8", r"0x61c144")),
    ("_nv056911rm", 0x003E8C80, 316, "_nv056917rm", (r"0x61c014", r"0x4000008", r"0x61c130", r"0x61c034")),
    ("_nv025986rm", 0x003F77D0, 904, "_nv025988rm", (r"0x61c014", r"0x4000008", r"0x61c130", r"0x61c034")),
    ("_nv056975rm", 0x003916D0, 622, "_nv056981rm", (r"0x61c118", r"0x61c120", r"shr\s+\$0x10")),
    ("_nv057193rm", 0x003EA2E0, 564, "", (r"0x61c14c",)),
    ("_nv024704rm", 0x003922B0, 1316, "", (r"0x61c110",)),
    ("_nv057135rm", 0x0037AFA0, 143, "", (r"0x61c140",)),
    ("_nv025748rm", 0x00425AA0, 504, "_nv025750rm", (r"0x616540", r"0x61c10c", r"0xbf00fffa", r"0x61c5e4")),
    ("_nv056555rm", 0x003C5E00, 330, "", (r"0x616540",)),
    ("_nv056413rm", 0x003C7DB0, 184, "", (r"0x61654c",)),
    ("_nv056510rm", 0x00380360, 234, "", (r"0x616550",)),
    ("_nv056446rm", 0x003C7E80, 70, "_nv056452rm", (r"0x616554",)),
    ("_nv056524rm", 0x003C6820, 145, "", (r"0x6165c0",)),
    ("_nv035093rm", 0x003A0D50, 286, "", (r"0x61c5bc",)),
    # 3.9 DP AUX, Hybrid Pad, PMGR AUX IRQ & GPIO HPD
    ("_nv026153rm", 0x009BD5E0, 1787, "_nv026155rm", (r"0xe4c0", r"0xe4e0", r"0xe4e4", r"0xe4e8", r"0x80000000", r"0x10000")),
    ("_nv026154rm", 0x009BE780, 2054, "", (r"0xd930", r"0xd950", r"0xd954", r"0xd958")),
    ("_nv026192rm", 0x009BC9A0, 88, "_nv026194rm", (r"0xe50c",)),
    ("_nv026271rm", 0x009BCF50, 480, "_nv026273rm", (r"0xe500",)),
    ("_nv026288rm", 0x009BD580, 86, "_nv026290rm", (r"0xe4f8", r"0xe638")),
    ("_nv026401rm", 0x009BBB90, 757, "_nv026403rm", (r"0xdc60", r"0xdc68", r"0xe4e8", r"0x10000000")),
    ("_nv029948rm", 0x009E87C0, 917, "_nv029950rm", (r"0xd610", r"shr\s+\$0x12")),
    ("_nv029986rm", 0x009E93E0, 29, "_nv029988rm", (r"0xd604",)),
    ("_nv030125rm", 0x009E74C0, 381, "_nv030127rm", (r"0xd73c",)),
)

RODATA_CLASS_IDS = (0xC370, 0xC37D, 0xC37E, 0xC37B, 0xC37A)


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def resolve_binary(explicit: str | None) -> pathlib.Path | None:
    if explicit:
        p = pathlib.Path(explicit)
        return p if p.is_file() else None
    env_root = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if env_root:
        p = pathlib.Path(env_root) / "nv-kernel.o_binary"
        if p.is_file():
            return p
    for cand in DEFAULT_BINARY_CANDIDATES:
        if cand.is_file():
            return cand
    return None


def load_elf_symbols(binary: pathlib.Path) -> dict[str, tuple[int, int]]:
    out = subprocess.check_output(["readelf", "-Ws", str(binary)], text=True)
    syms: dict[str, tuple[int, int]] = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 8 and parts[3] == "FUNC" and parts[6] == "1":
            syms[parts[7]] = (int(parts[1], 16), int(parts[2], 0))
    return syms


def load_rodata(binary: pathlib.Path) -> bytes:
    sec = subprocess.check_output(["readelf", "-SW", str(binary)], text=True)
    for line in sec.splitlines():
        m = re.match(r"^\s*\[\s*\d+\]\s+\.rodata\s+\S+\s+[0-9a-f]+\s+([0-9a-f]+)\s+([0-9a-f]+)", line)
        if m:
            off = int(m.group(1), 16)
            size = int(m.group(2), 16)
            with binary.open("rb") as f:
                f.seek(off)
                return f.read(size)
    raise RuntimeError(".rodata section not found")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify Volta GV100 NvDisplay v03_00 REA derivation against stock R580.178.04 nv-kernel.o_binary."
    )
    parser.add_argument(
        "--binary",
        help="Path to stock R580.178.04 nv-kernel.o_binary (defaults to target/stock-580.178.04/nv-kernel.o_binary).",
    )
    parser.add_argument(
        "--require-binary",
        action="store_true",
        help="Fail with non-zero exit code if the stock binary is not available on disk.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON summary.",
    )
    args = parser.parse_args(argv)

    binary = resolve_binary(args.binary)
    if binary is None:
        msg = "stock R580.178.04 nv-kernel.o_binary not present; skipping binary REA check"
        if args.json:
            print(json.dumps({"status": "skipped", "reason": msg, "symbols_defined": len(SYMBOL_CHECKS)}))
        else:
            print(f"SKIP: {msg}")
        return 1 if args.require_binary else 0

    for tool in ("readelf", "objdump"):
        if shutil.which(tool) is None:
            print(f"ERROR: required tool {tool!r} not found in PATH", file=sys.stderr)
            return 1

    failures: list[str] = []
    size = binary.stat().st_size
    digest = sha256_file(binary)
    if size != EXPECTED_SIZE:
        failures.append(f"size mismatch: got {size}, expected {EXPECTED_SIZE}")
    if digest != EXPECTED_SHA256:
        failures.append(f"sha256 mismatch: got {digest}, expected {EXPECTED_SHA256}")

    syms = load_elf_symbols(binary)
    checked_patterns = 0
    for name, exp_va, exp_sz, _c196, patterns in SYMBOL_CHECKS:
        got = syms.get(name)
        if got is None:
            failures.append(f"missing symbol {name} (expected VA 0x{exp_va:08x}, size {exp_sz})")
            continue
        va, sz = got
        if va != exp_va or sz != exp_sz:
            failures.append(
                f"{name}: got (VA=0x{va:08x}, size={sz}), expected (VA=0x{exp_va:08x}, size={exp_sz})"
            )
            continue
        if patterns:
            dis = subprocess.check_output(
                ["objdump", "-d", f"--start-address={va}", f"--stop-address={va + sz}", str(binary)],
                text=True,
            )
            for pat in patterns:
                checked_patterns += 1
                if re.search(pat, dis) is None:
                    failures.append(f"{name}@0x{va:08x}: expected disassembly pattern /{pat}/ not found")

    rodata = load_rodata(binary)
    for cls in RODATA_CLASS_IDS:
        checked_patterns += 1
        if rodata.find(struct.pack("<I", cls)) == -1:
            failures.append(f".rodata missing class ID 0x{cls:04x}")

    summary = {
        "status": "passed" if not failures else "failed",
        "evidence": "[D] static disassembly of nv-kernel.o_binary only",
        "binary": str(binary),
        "size": size,
        "sha256": digest,
        "symbols_verified": len(SYMBOL_CHECKS),
        "patterns_verified": checked_patterns,
        "failures": failures,
    }
    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"{summary['status'].upper()}: {summary['symbols_verified']} symbols, "
            f"{summary['patterns_verified']} disassembly/rodata checks against "
            f"{binary.name} ({digest[:16]}...)"
        )
        for f in failures:
            print(f"  FAIL: {f}", file=sys.stderr)
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
