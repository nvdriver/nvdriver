#!/usr/bin/env python3
"""Reproducible static REA verifier for PR #1313 (GV100 VBIOS-driven PMU VOLT, PWR_POLICY v3x, THERM_CHANNEL, and P0 boost).

Inspects stock 580.178.04 `nv-kernel.o_binary` using standard-library ELF/struct parsing and
`readelf`/`objdump` to verify every symbol, `.rodata` lookup table, super-surface offset,
RPC opcode/payload size, and hardware register immediate cited in `README.md`.

Exits 0 with a skip notice when `nv-kernel.o_binary` is absent unless `--require-binary` is passed.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import subprocess
import sys
from pathlib import Path

EXPECTED_SIZE = 112_677_456
EXPECTED_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"

EXPECTED_TEXT_SYMBOLS: dict[str, tuple[int, int]] = {
    # VBIOS BIT 'P' v2 / VOLT parsers
    "_nv000915rm": (0x2A5290, 0x51A),
    "_nv000275rm": (0x2A9290, 0x103E),
    "_nv000276rm": (0x2AA2D0, 0x993),
    "_nv013060rm": (0x266CB0, 0x3533),
    # VOLT rail registration, serialization, super-surface constructors & RPCs
    "_nv016645rm": (0x9CA5F0, 0x12F),
    "_nv060754rm": (0x9CEAF0, 0x21E),
    "_nv060756rm": (0x9CDC00, 0x9),
    "_nv060968rm": (0x9CAEA0, 0x2E5),
    "_nv060941rm": (0x9D0340, 0x3DE),
    "_nv060945rm": (0x9D4410, 0x3B4),
    "_nv060702rm": (0x9D7220, 0xD3),
    "_nv060955rm": (0x9CBB30, 0x178),
    "_nv060973rm": (0x9C6060, 0x17E),
    "_nv060974rm": (0x9C5F20, 0x133),
    # PWR_POLICY v3x, BOARDOBJGRP, PMGR RPCs & FBQ execute
    "_nv013039rm": (0x296400, 0x319B),
    "_nv053485rm": (0x95BC20, 0x31A),
    "_nv053467rm": (0x954CC0, 0x1ED),
    "_nv053437rm": (0x953A50, 0x335),
    "_nv053570rm": (0x980B80, 0x169),
    "_nv053495rm": (0x95A570, 0x4B0),
    "_nv051622rm": (0x94EFD0, 0x186),
    "_nv051627rm": (0x94EA90, 0x17E),
    "_nv017941rm": (0x940EB0, 0xD2),
    "_nv012207rm": (0x941C80, 0x265),
    "_nv052461rm": (0xA06450, 0x3F1),
    "_nv052441rm": (0xA06A70, 0x8FC),
    # UNIT_THERM super-surface constructors & VBIOS
    "_nv059036rm": (0xA78D70, 0x24E),
    "_nv058901rm": (0xA74970, 0x26E),
    "_nv059910rm": (0x2B6AB0, 0x4C9),
    # Hardware VID0_PWM / LDIV / NAFLL accessors
    "_nv059252rm": (0xA883D0, 0x14C),
    "_nv059259rm": (0xA88520, 0x18A),
    "_nv020461rm": (0x221320, 0xBA),
    "_nv060155rm": (0x2C4790, 0xA4C),
}

# Required disassembly substrings per function symbol
EXPECTED_DISASM_PATTERNS: dict[str, list[str]] = {
    "_nv000915rm": ["cmp    $0xd,%edx", "cmp    $0xc,%edx", "cmp    $0x7,%edx"],
    "_nv000275rm": [
        "cmp    $0x3ffffff,%eax",
        "shl    $0xa,%eax",
        "sar    $0x1f,%eax",
        "shl    $0x16,%eax",
        "cmp    $0x1f,%r8d",
    ],
    "_nv000276rm": ["cmp    $0x10,%al", "cmp    $0x20,%al", ".rodata+0x4c4c250"],
    "_nv013060rm": ["cmp    $0x48,%al", "cmp    $0x68,%al", "cmp    $0x6c,%al"],
    "_nv016645rm": [
        "cmp    $0x1,%r8b",
        "cmp    $0x3,%r8b",
        "cmp    $0x4,%r8b",
        "cmpb   $0xff,0x2c(%rdx)",
        "cmpb   $0xff,0x2d(%rdx)",
        "lea    0x54(%rbx),%rdi",
    ],
    "_nv060754rm": [
        "mov    %al,0x11(%rbx)",
        "mov    %al,0x12(%rbx)",
        "mov    %eax,0x38(%rbx)",
        "mov    %al,0x3c(%rbx)",
        "mov    %al,0x3d(%rbx)",
    ],
    "_nv060968rm": ["movb   $0xe,0xa0(%r15)", "movb   $0x12,0x3(%rax)", "push   $0x1e5770", "push   $0x1e6da0"],
    "_nv060941rm": [
        "movb   $0xe,0xa0(%r12)",
        "movb   $0x13,0x3(%rax)",
        "mov    $0x40,%r8d",
        "mov    $0x810,%r9d",
        "push   $0x1e4b50",
    ],
    "_nv060945rm": ["movb   $0xe,0xa0(%r12)", "movb   $0x14,0x3(%rax)", "push   $0x1e5360", "push   $0x1e6190"],
    "_nv060702rm": ["mov    $0xe00,%eax", "movb   $0x3,0x2(%rbp)", "mov    $0x10,%ecx", "_nv052461rm"],
    "_nv060955rm": ["mov    $0xe00,%eax", "movb   $0x4,0x2(%rbp)", "mov    $0x18,%ecx", "_nv052461rm"],
    "_nv060973rm": ["mov    $0xe00,%ecx", "movb   $0x5,0x2(%rbp)", "mov    $0xd8,%ecx", "_nv052461rm"],
    "_nv060974rm": ["mov    $0xe00,%eax", "movb   $0x2,0x2(%rbp)", "mov    $0xd8,%ecx", "_nv052461rm"],
    "_nv013039rm": ["sub    $0x30,%eax"],
    "_nv053485rm": ["movb   $0x18,0xa0(%r15)", "movb   $0x29,0x3(%rax)", "mov    $0x1e0,%r8d", "push   $0x1bcf0"],
    "_nv053467rm": ["movb   $0x18,0xa0(%r14)", "movb   $0x26,0x3(%rax)", "push   $0x1b0d0"],
    "_nv053437rm": ["movb   $0x18,0xa0(%r15)", "movb   $0x27,0x3(%rax)", "push   $0x132b0"],
    "_nv053570rm": ["mov    %rax,0x8(%rbx)", "mov    %rax,0x1c(%rbx)", "mov    %rax,0x68(%rbx)", "mov    %rax,0xb4(%rbx)"],
    "_nv053495rm": ["mov    $0xfe,%r8d", "mov    %eax,0x138(%rbx)", "mov    %eax,0x184(%rbx)"],
    "_nv051622rm": ["mov    $0x1800,%eax", "movb   $0x8,0x2(%rbp)", "mov    $0x294,%ecx", "_nv052461rm"],
    "_nv051627rm": ["mov    $0x1800,%eax", "movb   $0x2,0x2(%rbp)", "mov    $0x14,%ecx", "_nv052461rm"],
    "_nv017941rm": ["mov    %dl,(%rbx)", "mov    %dl,0x1(%rbx)", "mov    %dl,0x2(%rbx)", "cmp    $0xffff,%dx"],
    "_nv012207rm": ["mov    $0x14,%ecx"],
    "_nv059036rm": [
        "movb   $0x14,0xa0(%r14)",
        "movb   $0x22,0x3(%rax)",
        "mov    $0x20,%r8d",
        "mov    $0x410,%r9d",
        "push   $0x3c4b0",
    ],
    "_nv058901rm": [
        "movb   $0x14,0xa0(%r14)",
        "movb   $0x23,0x3(%rax)",
        "mov    $0x30,%ecx",
        "mov    $0x30,%r8d",
        "mov    $0x3000,%r9d",
        "push   $0x394b0",
    ],
    "_nv059252rm": ["$0x20340,%ecx", "$0x20344,%ecx", "and    $0xfff,%eax", "shr    $0x1f,%eax"],
    "_nv020461rm": ["0x1371d0(,%rsi,4)"],
    "_nv060155rm": ["$0x132a00"],
}

# (rodata_offset, expected_bytes)
EXPECTED_RODATA_BYTES: list[tuple[int, bytes]] = [
    (0x4C4C250, bytes([0x07, 0x05, 0x08, 0x01])),
]


def find_binary(explicit: str | None) -> Path | None:
    if explicit:
        path = Path(explicit)
        return path if path.is_file() else None
    candidates: list[Path] = []
    env_bin = os.environ.get("NV_RS_STOCK_KERNEL_BINARY")
    if env_bin:
        candidates.append(Path(env_bin))
    repo_root = Path(__file__).resolve().parents[2]
    candidates.append(repo_root / "target/stock-580.178.04/nv-kernel.o_binary")
    candidates.append(Path("/fast-data/src/nvdriver/target/stock-580.178.04/nv-kernel.o_binary"))
    for path in candidates:
        if path.is_file():
            return path
    return None


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def parse_sections(binary: Path) -> dict[str, tuple[int, int, int]]:
    out = subprocess.check_output(["readelf", "-WS", str(binary)], text=True)
    sections: dict[str, tuple[int, int, int]] = {}
    for line in out.splitlines():
        m = re.match(
            r"\s*\[\s*(\d+)\]\s+(\S+)\s+\S+\s+[0-9a-f]+\s+([0-9a-f]+)\s+([0-9a-f]+)",
            line,
        )
        if m:
            sections[m.group(2)] = (
                int(m.group(1)),
                int(m.group(3), 16),
                int(m.group(4), 16),
            )
    return sections


def parse_symbols(binary: Path) -> dict[str, tuple[int, int, str]]:
    out = subprocess.check_output(["readelf", "-Ws", str(binary)], text=True)
    by_name: dict[str, tuple[int, int, str]] = {}
    for line in out.splitlines():
        m = re.match(
            r"\s*\d+:\s+([0-9a-f]+)\s+(\d+|0x[0-9a-f]+)\s+\w+\s+\w+\s+\w+\s+(\d+|\w+)\s+(\S+)",
            line,
        )
        if not m:
            continue
        by_name[m.group(4)] = (int(m.group(1), 16), int(m.group(2), 0), m.group(3))
    return by_name


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", help="Path to stock 580.178.04 nv-kernel.o_binary")
    parser.add_argument(
        "--require-binary",
        action="store_true",
        help="Fail instead of skipping if nv-kernel.o_binary is unavailable",
    )
    args = parser.parse_args()

    binary = find_binary(args.binary)
    if binary is None:
        if args.require_binary:
            print("FAIL: stock 580.178.04 nv-kernel.o_binary not found", file=sys.stderr)
            return 1
        print("SKIP: stock 580.178.04 nv-kernel.o_binary not present")
        return 0

    size = binary.stat().st_size
    if size != EXPECTED_SIZE:
        print(f"FAIL: size {size} != expected {EXPECTED_SIZE}", file=sys.stderr)
        return 1
    digest = sha256_file(binary)
    if digest != EXPECTED_SHA256:
        print(f"FAIL: sha256 {digest} != expected {EXPECTED_SHA256}", file=sys.stderr)
        return 1

    sections = parse_sections(binary)
    _, ro_off, ro_sz = sections[".rodata"]
    by_name = parse_symbols(binary)

    # 1. Verify all cited .text function symbols exist at exact offsets/sizes.
    for sym, (exp_off, exp_sz) in EXPECTED_TEXT_SYMBOLS.items():
        got = by_name.get(sym)
        if got is None:
            print(f"FAIL: missing symbol {sym}", file=sys.stderr)
            return 1
        val, sz, shndx = got
        if shndx != "1" or val != exp_off or sz != exp_sz:
            print(
                f"FAIL: {sym} got (shndx={shndx}, off={val:#x}, sz={sz:#x}), "
                f"expected (1, {exp_off:#x}, {exp_sz:#x})",
                file=sys.stderr,
            )
            return 1

    # 2. Verify disassembly immediates for every derived parser, super-surface, RPC, and HW accessor.
    for sym, patterns in EXPECTED_DISASM_PATTERNS.items():
        st, sz = EXPECTED_TEXT_SYMBOLS[sym]
        disasm = subprocess.check_output(
            [
                "objdump",
                "-d",
                "-r",
                "--no-show-raw-insn",
                f"--start-address={st:#x}",
                f"--stop-address={st + sz:#x}",
                str(binary),
            ],
            text=True,
        )
        for pat in patterns:
            if pat not in disasm:
                print(f"FAIL: {sym} disassembly missing {pat!r}", file=sys.stderr)
                return 1

    # 3. Verify cited .rodata tables.
    with binary.open("rb") as fh:
        for rel_off, exp_bytes in EXPECTED_RODATA_BYTES:
            if rel_off + len(exp_bytes) > ro_sz:
                print(f"FAIL: .rodata+{rel_off:#x} exceeds section size", file=sys.stderr)
                return 1
            fh.seek(ro_off + rel_off)
            got_bytes = fh.read(len(exp_bytes))
            if got_bytes != exp_bytes:
                print(
                    f"FAIL: .rodata+{rel_off:#x} got {got_bytes.hex()}, expected {exp_bytes.hex()}",
                    file=sys.stderr,
                )
                return 1

    print(
        f"PASS: verified {binary.name} ({size} bytes, sha256={digest[:16]}...): "
        f"{len(EXPECTED_TEXT_SYMBOLS)} .text symbols, {len(EXPECTED_DISASM_PATTERNS)} disasm checks, "
        f"{len(EXPECTED_RODATA_BYTES)} .rodata table check(s)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
