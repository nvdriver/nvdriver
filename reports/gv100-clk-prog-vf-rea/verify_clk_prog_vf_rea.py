#!/usr/bin/env python3
"""Reproducible static REA verifier for PR #1316 (GV100 workstation CLK_PROG 1.0 slave fabric clocks & static-NAFLL V/F guardband).

Inspects stock 580.178.04 `nv-kernel.o_binary` using standard-library ELF/struct parsing and
`readelf`/`objdump` to verify every symbol, VBIOS format string, RM control table ID,
`RM_PMU_UNIT_CLK` super-surface offset, `CLK_PROG_1X_MASTER_RATIO` scaling sequence, and
4-domain GV100 NAFLL `SW_FREQ_REQ` register immediate cited in `README.md`.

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
    # VBIOS BIT 'C' v2 token parser & OBJVBIOS table-pointer accessors
    "_nv037435rm": (0x2610E0, 0x2A68),
    "_nv059986rm": (0x25CE00, 0x4A),
    "_nv059981rm": (0x25CE50, 0x4A),
    "_nv060047rm": (0x25CEA0, 0x4A),
    # CLK_PROG version dispatcher, CLK_PROG 1.0/3.5 VBIOS parsers & object constructor
    "_nv000187rm": (0x272010, 0xF5),
    "_nv013018rm": (0x26D720, 0x5AD),
    "_nv013019rm": (0x26CE20, 0x8F4),
    "_nv019995rm": (0x1A6390, 0x13D),
    # CLK_PROG_1X_MASTER_RATIO / MASTER_TABLE slave scaling & NAFLL quantization
    "_nv012735rm": (0x1AAF60, 0x153),
    "_nv012738rm": (0x1AAEB0, 0xA4),
    "_nv012742rm": (0x1AAE30, 0x7F),
    "_nv012736rm": (0x1AC220, 0xFF),
    "_nv012743rm": (0x1AC1B0, 0x67),
    "_nv020730rm": (0x1A71D0, 0x1A6),
    "_nv012729rm": (0x1A74F0, 0x158),
    "_nv012730rm": (0x1A7650, 0x25F),
    "_nv020729rm": (0x1A8CE0, 0x3AE),
    "_nv020627rm": (0x1CD300, 0xC6),
    "_nv020628rm": (0x1CD3D0, 0xE6),
    # RM_PMU_UNIT_CLK (0x0d) BOARDOBJGRP super-surface constructors & RPCs
    "_nv019531rm": (0x1904C0, 0x1BB),
    "_nv020005rm": (0x1A6090, 0x296),
    "_nv020041rm": (0x1AED50, 0x36D),
    "_nv019994rm": (0x1C6D90, 0x4B2),
    "_nv020677rm": (0x1A51C0, 0x316),
    "_nv012751rm": (0x1A7CD0, 0x13E),
    "_nv012583rm": (0x1929C0, 0x15D),
    "_nv020698rm": (0x1C5F90, 0x12D),
    # GV100 4-domain hardware NAFLL SW_FREQ_REQ / CTRL accessors
    "_nv020631rm": (0x247E40, 0x118),
    "_nv020635rm": (0x249DB0, 0xF8),
    "_nv060155rm": (0x2C4790, 0xA4C),
    # RM control handlers (CLK_PROGS / CLK_NAFLL / VOLT_RAILS / VOLT_DEVICES)
    "_nv057561rm": (0x1A66D0, 0xDC),
    "_nv057536rm": (0x1C7520, 0x11E),
    "_nv058693rm": (0x9D8750, 0x19B),
    "_nv058682rm": (0x9D8570, 0xE9),
}

# Required disassembly substrings per function symbol
EXPECTED_DISASM_PATTERNS: dict[str, list[str]] = {
    "_nv037435rm": [
        "cmp    $0x43,%edx",
        "cmp    $0x2,%edx",
        ".rodata+0x4c4a5d9",
        "mov    %rax,0x374(%r12)",
        "mov    %rax,0x37c(%r12)",
    ],
    "_nv059986rm": ["mov    0x374(%rdi),%eax"],
    "_nv059981rm": ["mov    0x378(%rdi),%eax"],
    "_nv060047rm": ["mov    0x37c(%rdi),%eax"],
    "_nv000187rm": [
        "_nv059981rm",
        "_nv060166rm",
        "cmp    $0x10,%al",
        "cmp    $0x35,%al",
        ".text+0x26d71c",
        ".text+0x26ce1c",
    ],
    "_nv013018rm": [
        ".rodata+0x4c4aea5",
        ".rodata+0x4c4aea8",
        ".rodata+0x4c4aeb1",
        ".rodata+0x4c4aeb8",
        ".rodata+0x4c4aebe",
        "cmp    $0x7,%edx",
        "cmp    $0xc,%edx",
        "cmp    $0x4,%edx",
        "cmp    $0x2,%edx",
        "cmp    $0x3,%dl",
        "mov    %al,0x9b0(%r14)",
        "mov    %dl,0x9b1(%r14)",
        "movb   $0x3,0xb8(%rbp)",
        "movb   $0x4,0xb8(%rbp)",
        "movb   $0x1,0xb8(%rbp)",
        "and    $0x3fff,%ax",
        "_nv019995rm",
    ],
    "_nv012735rm": [
        "movzbl 0x9b0(%rdx),%edx",
        "add    $0x2,%rbx",
        "movzbl 0x1(%rbx),%edx",
        "imul   $0x51eb851f,%rax,%rax",
        "shr    $0x25,%rax",
    ],
    "_nv012742rm": [
        "movzbl 0x9b0(%rax),%r9d",
        "add    $0x2,%rax",
        "movzbl 0x1(%rax),%edx",
        "imul   $0x51eb851f,%rdx,%rdx",
        "shr    $0x25,%rdx",
    ],
    "_nv012738rm": [
        "movzbl 0x1(%rax),%ecx",
        "imul   $0x64,%eax,%eax",
        "lea    -0x1(%rcx,%rax,1),%eax",
        "div    %ecx",
    ],
    "_nv012736rm": [
        "add    $0x4,%rbx",
        "movzwl 0x2(%rbx),%eax",
    ],
    "_nv012743rm": [
        "cmp    %r8w,0x2(%rax)",
    ],
    "_nv020730rm": ["cmp    $0x2,%sil", "_nv020628rm"],
    "_nv012729rm": ["cmp    $0x2,%dl", "_nv020627rm"],
    "_nv012730rm": ["cmpb   $0x2,0x60(%rsi)", "_nv020627rm"],
    "_nv019531rm": [
        "movb   $0xd,0xa0(%r12)",
        "movb   $0xf,0x3(%rax)",
        "push   $0x26e570",
        "push   $0x276520",
    ],
    "_nv020005rm": [
        "movb   $0xd,0xa0(%r14)",
        "movb   $0x2,0x3(%rax)",
        "mov    $0xb0,%r8d",
        "mov    $0xaf80,%r9d",
        "push   $0x7f3f0",
        "push   $0x159280",
    ],
    "_nv020041rm": [
        "movb   $0xd,0xa0(%r14)",
        "movb   $0x5,0x3(%rax)",
        "push   $0x8a370",
        "push   $0xb8c50",
    ],
    "_nv019994rm": [
        "movb   $0xd,0xa0(%r14)",
        "movb   $0x6,0x3(%rax)",
        "mov    $0xe0,%r8d",
        "push   $0x7cfa0",
        "push   $0xab1d0",
    ],
    "_nv020677rm": [
        "movb   $0xd,0xa0(%r14)",
        "movb   $0x7,0x3(%rax)",
        "push   $0xaa590",
    ],
    "_nv012751rm": ["mov    $0xd00,%ecx", "movb   $0x6,0x12(%rbp)", "_nv052461rm"],
    "_nv012583rm": [
        "mov    $0xd00,%eax",
        "movb   $0xa,0x2(%rbp)",
        "movb   $0x5,0x10(%rbp)",
        "mov    $0x20,%ecx",
        "_nv052461rm",
    ],
    "_nv020698rm": [
        "mov    $0xd00,%eax",
        "movb   $0xa,0x2(%rbp)",
        "movb   $0x6,0x10(%rbp)",
        "mov    $0x20,%ecx",
        "_nv052461rm",
    ],
    "_nv020631rm": [
        "mov    $0x136e58,%ecx",
        "mov    $0x136458,%ecx",
        "mov    $0x136658,%ecx",
        "mov    $0x132a58,%ecx",
        "shr    $0x2,%eax",
        "and    $0x3,%eax",
    ],
    "_nv020635rm": [
        "mov    $0x136e58,%ecx",
        "mov    $0x136458,%ecx",
        "mov    $0x136658,%ecx",
        "mov    $0x132a58,%ecx",
        "shr    $0x2,%eax",
        "and    $0x3,%eax",
    ],
    "_nv060155rm": [
        "mov    $0x136e00,%ecx",
        "mov    $0x132a00,%ecx",
    ],
}

# Verified .rodata format strings & RM control table command IDs
EXPECTED_RODATA_BYTES: list[tuple[int, bytes]] = [
    # VBIOS BIT 'C' v2 & CLK_PROG 1.0 biosReadStructure format strings
    (0x4C4A5D9, b"11d\x00"),
    (0x4C4AEA5, b"8b\x00"),
    (0x4C4AEA8, b"1b1w2b2d\x00"),
    (0x4C4AEB1, b"1b1w2b\x00"),
    (0x4C4AEB8, b"2b\x00"),
    (0x4C4AEBE, b"1b1w\x00"),
    # RM control table command IDs (little-endian u32 at entry+0x10)
    (0x4DB1C90, (0x2080901D).to_bytes(4, "little")),  # CLK_PROGS_GET_INFO
    (0x4DB1D50, (0x20809025).to_bytes(4, "little")),  # CLK_NAFLL_DEVICES_GET_INFO
    (0x4DB39F0, (0x2080B202).to_bytes(4, "little")),  # VOLT_RAILS_GET_STATUS
    (0x4DB3A10, (0x2080B205).to_bytes(4, "little")),  # VOLT_DEVICES_GET_INFO
]


def find_binary(explicit: str | None) -> Path | None:
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    else:
        env_bin = os.environ.get("NV_RS_STOCK_KERNEL_BINARY")
        if env_bin:
            candidates.append(Path(env_bin))
        root = Path(__file__).resolve().parents[2]
        candidates.extend(
            [
                root / "target/stock-580.178.04/nv-kernel.o_binary",
                Path("/fast-data/src/nvdriver/target/stock-580.178.04/nv-kernel.o_binary"),
            ]
        )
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

    # 2. Verify disassembly immediates for every derived parser, ratio math, super-surface, RPC, and HW accessor.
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

    # 3. Verify cited .rodata format strings & RM control table command IDs.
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
        f"{len(EXPECTED_RODATA_BYTES)} .rodata checks"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
