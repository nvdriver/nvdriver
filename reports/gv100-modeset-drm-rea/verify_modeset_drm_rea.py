#!/usr/bin/env python3
"""Verify Volta GV100 NvDisplay v03_00 modeset/DRM REA derivations against stock R580 binaries.

Checks [D] static disassembly provenance only (no live hardware access):
  1. Canonical stock R580.178.04 nv-kernel.o_binary:
     - Exact file size (112,677,456 bytes) and SHA-256 (5269a23f...).
     - Exact ELF .text VA (st_value) and byte size (st_size) of all 10 verified RM display
       user-area, channel-number, CHNSTATUS, INST_MEM0, and teardown symbols.
     - Required PRI register / formula immediates in objdump -d output + .rodata Volta
       display class IDs (0xc370, 0xc37d, 0xc37e, 0xc37b, 0xc37a).
  2. Stock R580 nv-modeset-kernel.o_binary (canonical R580.178.04 or bit-identical R580.196.07):
     - Exact file size and SHA-256 against known canonical/companion digests.
     - Exact ELF .text VA (st_value) and byte size (st_size) of all 13 verified _nv*kms
       Core (C37D), Window (C37E), WindowImm (C37B), CursorImm (C37A), and CRC symbols.
     - Required method header, bitmask, and shift patterns in objdump -d output + exact
       36-byte Window surface format LUT at .rodata+0x276c0 ([6]=0xd1 vs [7]=0x22).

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

KERNEL_EXPECTED_SIZE = 112_677_456
KERNEL_EXPECTED_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"

# Known stock R580 nv-modeset-kernel.o_binary digests (all 13 verified _nv*kms functions and
# .rodata+0x276c0 format LUT are bit-for-bit identical across 580.178.04 and 580.196.07).
MODESET_KNOWN_DIGESTS: dict[str, tuple[str, int]] = {
    "9a8640a8f49c88cfcc0773d728d6b2a28b877794c95ec63a5e950b2d8385a83d": ("580.178.04", 2_085_200),
    "c5fdd5e4f3baaafb969b302c4b89e5a0c2d8716a27834a390ea0e2efba4a2e35": ("580.196.07", 2_085_232),
}

# (580.178.04 symbol, VA, size, required regex patterns in objdump -d)
KERNEL_SYMBOL_CHECKS: tuple[tuple[str, int, int, tuple[str, ...]], ...] = (
    ("_nv040104rm", 0x002C60A0, 749, (r"0xc37d", r"0xc37e", r"0xc37b", r"0xc37a")),
    ("_nv040094rm", 0x002D1350, 358, (r"0x21", r"0x49", r"0x1f", r"0x7f")),
    ("_nv040100rm", 0x002D1500, 227, (r"0x50", r"0x68f", r"shl\s+\$0xc", r"0x680000", r"0x10000", r"0x1000")),
    ("_nv040096rm", 0x002D14C0, 27, (r"0x640000", r"0x1000")),
    ("_nv040103rm", 0x002D14E0, 27, (r"0x6f0000", r"0x1000")),
    ("_nv023283rm", 0x003AD7F0, 134, (r"0x610630", r"0x610664", r"0x6106e4", r"0x610784", r"0x1f", r"0x7")),
    ("_nv025114rm", 0x003AE6F0, 341, (r"0x610010", r"0x610014", r"0x7fffffff", r"0xffff")),
    ("_nv022650rm", 0x003AB060, 2358, (r"0x13", r"0x1f", r"shr\s+\$0x10")),
    ("_nv040163rm", 0x002D1DB0, 533, (r"0x6104e0", r"0x6104e4", r"0x610564", r"0x610604", r"0x4010")),
    ("_nv023625rm", 0x00421C90, 1357, (r"0x610630", r"0x610664", r"0x800000")),
)

KERNEL_RODATA_CLASS_IDS = (0xC370, 0xC37D, 0xC37E, 0xC37B, 0xC37A)

MODESET_SYMBOL_CHECKS: tuple[tuple[str, int, int, tuple[str, ...]], ...] = (
    ("_nv000365kms", 0x00016940, 805, (r"0x1004", r"0x10000", r"0x40000")),
    ("_nv002916kms", 0x00016C80, 1064, (r"0x100c", r"0x40000")),
    ("_nv000368kms", 0x0001B070, 1331, (r"0x3bff", r"0x7fff", r"0x1010")),
    ("_nv000370kms", 0x0001B6C0, 250, (r"0x120000", r"0x2030", r"0x40000", r"0x124")),
    ("_nv000371kms", 0x0001B5B0, 269, (r"0x10110000", r"0x2030", r"0x40000", r"0x4014")),
    ("_nv000307kms", 0x00024F50, 1254, (r"0x2088", r"0x2098", r"0x209c", r"0x20a0", r"0x100000", r"0x72ff", r"0x75ff", r"0x2ff")),
    ("_nv000381kms", 0x00027E40, 458, (r"0x2184",)),
    ("_nv000182kms", 0x000215B0, 2204, (r"0x4022c", r"0x80000", r"0x40200")),
    ("_nv000183kms", 0x0001C7D0, 2025, (r"0x40308", r"or\s+\$0x10,", r"0x100", r"0x1000", r"0x2000")),
    ("_nv002910kms", 0x00017440, 336, (r"shl\s+\$0x10", r"0x40208")),
    ("_nv000611kms", 0x0003F210, 105, (r"shl\s+\$0x10", r"0x208\(", r"0x200\(")),
    ("_nv000856kms", 0x0003F140, 136, (r"0x8\(", r"0x186a0", r"0x989680")),
    ("_nv000738kms", 0x0003F1D0, 63, (r"0x200\(", r"\$0x1,")),
)

MODESET_FORMAT_LUT_OFFSET = 0x276C0
MODESET_FORMAT_LUT_BYTES = bytes.fromhex(
    "1ee9e9e8cfe6d122d5f9cac60000000000000000000000000000000000000000000000ca"
)


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def git_common_repo_root() -> pathlib.Path | None:
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--git-common-dir"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return None
    if not out:
        return None
    p = pathlib.Path(out).resolve()
    return p.parent if p.name == ".git" else None


def resolve_kernel_binary(explicit: str | None) -> pathlib.Path | None:
    if explicit:
        p = pathlib.Path(explicit)
        return p if p.is_file() else None
    env_root = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if env_root:
        p = pathlib.Path(env_root) / "nv-kernel.o_binary"
        if p.is_file():
            return p
    candidates: list[pathlib.Path] = [
        pathlib.Path("target/stock-580.178.04/nv-kernel.o_binary"),
    ]
    common_root = git_common_repo_root()
    if common_root is not None:
        candidates.append(common_root / "target/stock-580.178.04/nv-kernel.o_binary")
    for cand in candidates:
        if cand.is_file():
            return cand
    return None


def resolve_modeset_binary(explicit: str | None) -> pathlib.Path | None:
    if explicit:
        p = pathlib.Path(explicit)
        return p if p.is_file() else None
    env_root = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if env_root:
        p = pathlib.Path(env_root) / "nv-modeset-kernel.o_binary"
        if p.is_file():
            return p
    candidates: list[pathlib.Path] = [
        pathlib.Path("target/stock-580.178.04/nv-modeset-kernel.o_binary"),
    ]
    common_root = git_common_repo_root()
    if common_root is not None:
        candidates.append(common_root / "target/stock-580.178.04/nv-modeset-kernel.o_binary")
    candidates.append(
        pathlib.Path("/usr/src/nvidia-srv-580.196.07/nvidia-modeset/nv-modeset-kernel.o_binary")
    )
    for cand in candidates:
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
        m = re.match(
            r"^\s*\[\s*\d+\]\s+\.rodata\s+\S+\s+[0-9a-f]+\s+([0-9a-f]+)\s+([0-9a-f]+)",
            line,
        )
        if m:
            off = int(m.group(1), 16)
            size = int(m.group(2), 16)
            with binary.open("rb") as f:
                f.seek(off)
                return f.read(size)
    raise RuntimeError(f".rodata section not found in {binary}")


def verify_symbol_table(
    binary: pathlib.Path,
    checks: tuple[tuple[str, int, int, tuple[str, ...]], ...],
    failures: list[str],
) -> int:
    syms = load_elf_symbols(binary)
    checked_patterns = 0
    for name, exp_va, exp_sz, patterns in checks:
        got = syms.get(name)
        if got is None:
            failures.append(
                f"{binary.name}: missing symbol {name} (expected VA 0x{exp_va:08x}, size {exp_sz})"
            )
            continue
        va, sz = got
        if va != exp_va or sz != exp_sz:
            failures.append(
                f"{binary.name}: {name} got (VA=0x{va:08x}, size={sz}), "
                f"expected (VA=0x{exp_va:08x}, size={exp_sz})"
            )
            continue
        if patterns:
            dis = subprocess.check_output(
                [
                    "objdump",
                    "-d",
                    f"--start-address={va}",
                    f"--stop-address={va + sz}",
                    str(binary),
                ],
                text=True,
            )
            for pat in patterns:
                checked_patterns += 1
                if re.search(pat, dis) is None:
                    failures.append(
                        f"{binary.name}: {name}@0x{va:08x}: expected pattern /{pat}/ not found"
                    )
    return checked_patterns


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Verify Volta GV100 NvDisplay v03_00 modeset/DRM REA derivation "
            "against stock R580 nv-kernel.o_binary and nv-modeset-kernel.o_binary."
        )
    )
    parser.add_argument(
        "--binary",
        help=(
            "Path to stock R580.178.04 nv-kernel.o_binary "
            "(defaults to target/stock-580.178.04/nv-kernel.o_binary)."
        ),
    )
    parser.add_argument(
        "--modeset-binary",
        help="Optional path to stock R580 nv-modeset-kernel.o_binary (580.178.04 or 580.196.07).",
    )
    parser.add_argument(
        "--require-binary",
        action="store_true",
        help="Fail with non-zero exit code if stock R580.178.04 nv-kernel.o_binary is absent.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON summary.",
    )
    args = parser.parse_args(argv)

    kbin = resolve_kernel_binary(args.binary)
    if kbin is None:
        msg = "stock R580.178.04 nv-kernel.o_binary not present; skipping binary REA check"
        if args.json:
            print(
                json.dumps(
                    {
                        "status": "skipped",
                        "reason": msg,
                        "kernel_symbols_defined": len(KERNEL_SYMBOL_CHECKS),
                        "modeset_symbols_defined": len(MODESET_SYMBOL_CHECKS),
                    }
                )
            )
        else:
            print(f"SKIP: {msg}")
        return 1 if args.require_binary else 0

    for tool in ("readelf", "objdump"):
        if shutil.which(tool) is None:
            print(f"ERROR: required tool {tool!r} not found in PATH", file=sys.stderr)
            return 1

    failures: list[str] = []
    k_size = kbin.stat().st_size
    k_digest = sha256_file(kbin)
    if k_size != KERNEL_EXPECTED_SIZE:
        failures.append(f"nv-kernel size mismatch: got {k_size}, expected {KERNEL_EXPECTED_SIZE}")
    if k_digest != KERNEL_EXPECTED_SHA256:
        failures.append(
            f"nv-kernel sha256 mismatch: got {k_digest}, expected {KERNEL_EXPECTED_SHA256}"
        )

    k_patterns = verify_symbol_table(kbin, KERNEL_SYMBOL_CHECKS, failures)
    k_rodata = load_rodata(kbin)
    for cls in KERNEL_RODATA_CLASS_IDS:
        k_patterns += 1
        if k_rodata.find(struct.pack("<I", cls)) == -1:
            failures.append(f"nv-kernel .rodata missing class ID 0x{cls:04x}")

    mbin = resolve_modeset_binary(args.modeset_binary)
    m_info: dict[str, object] = {"status": "skipped"}
    m_patterns = 0
    m_symbols_verified = 0
    if mbin is not None:
        m_size = mbin.stat().st_size
        m_digest = sha256_file(mbin)
        known = MODESET_KNOWN_DIGESTS.get(m_digest)
        if known is None:
            failures.append(f"nv-modeset unexpected sha256: {m_digest}")
            m_ver = "unknown"
        else:
            m_ver, exp_msz = known
            if m_size != exp_msz:
                failures.append(f"nv-modeset size mismatch: got {m_size}, expected {exp_msz}")
        m_patterns = verify_symbol_table(mbin, MODESET_SYMBOL_CHECKS, failures)
        m_symbols_verified = len(MODESET_SYMBOL_CHECKS)
        m_rodata = load_rodata(mbin)
        m_patterns += 1
        got_lut = m_rodata[
            MODESET_FORMAT_LUT_OFFSET : MODESET_FORMAT_LUT_OFFSET + len(MODESET_FORMAT_LUT_BYTES)
        ]
        if got_lut != MODESET_FORMAT_LUT_BYTES:
            failures.append(
                f"nv-modeset .rodata+0x{MODESET_FORMAT_LUT_OFFSET:x} format LUT mismatch: "
                f"got {got_lut.hex()}"
            )
        m_info = {
            "status": "checked",
            "version": m_ver,
            "binary": str(mbin),
            "size": m_size,
            "sha256": m_digest,
            "symbols_verified": m_symbols_verified,
            "patterns_verified": m_patterns,
        }
    elif args.modeset_binary:
        failures.append(f"explicit --modeset-binary not found: {args.modeset_binary}")

    total_symbols = len(KERNEL_SYMBOL_CHECKS) + m_symbols_verified
    total_patterns = k_patterns + m_patterns
    summary = {
        "status": "passed" if not failures else "failed",
        "evidence": "[D] static disassembly of R580 stock binaries only",
        "kernel_binary": str(kbin),
        "kernel_size": k_size,
        "kernel_sha256": k_digest,
        "kernel_symbols_verified": len(KERNEL_SYMBOL_CHECKS),
        "kernel_patterns_verified": k_patterns,
        "modeset": m_info,
        "total_symbols_verified": total_symbols,
        "total_patterns_verified": total_patterns,
        "failures": failures,
    }
    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        m_desc = (
            f" + {m_symbols_verified} modeset symbols/{m_patterns} checks "
            f"({m_info['version']}, {str(m_info['sha256'])[:16]}...)"
            if m_info["status"] == "checked"
            else " (nv-modeset-kernel.o_binary not present; RM-only)"
        )
        print(
            f"{summary['status'].upper()}: {len(KERNEL_SYMBOL_CHECKS)} RM symbols/"
            f"{k_patterns} checks ({k_digest[:16]}...){m_desc}"
        )
        for f in failures:
            print(f"  FAIL: {f}", file=sys.stderr)
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
