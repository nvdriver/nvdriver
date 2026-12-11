#!/usr/bin/env python3
"""Verify GV100 NVLink REA derivations against stock 580.178.04 nv-kernel.o_binary.

Checks:
  1. Exact binary size and SHA-256 provenance.
  2. All 36 cited ELF .text symbols (exact VA and byte size).
  3. Key objdump instruction fingerprints for PTOP discovery, IOCTRL walk,
     IOCTRL_DISABLE_RESET, IOCTRL_RESET PLL-master release, clkNvlinkInitPll,
     CE auto-config selector, and RM NVLink controls.
  4. .rodata RM control dispatch entries for 0x20803001/02/0c/0e/23.
  5. All 20 entries of DAT_00f8f4a0 (ELF .data + 0x10c20, stride 0xd4).

Usage:
  python3 reports/gv100-nvlink-rea/verify_nvlink_gv100_rea.py [--strict] [--dump-table] [binary]
"""

from __future__ import annotations

import argparse
import hashlib
import os
import struct
import subprocess
import sys
from pathlib import Path

EXPECTED_SIZE = 112_677_456
EXPECTED_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
DEFAULT_BINARY = Path("target/stock-580.178.04/nv-kernel.o_binary")

DAT_00F8F4A0_DATA_OFFSET = 0x10C20
DAT_00F8F4A0_ENTRIES = 20
DAT_00F8F4A0_STRIDE = 0xD4

EXPECTED_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv047218rm": (0x007DDAD0, 567),
    "_nv047224rm": (0x007E81A0, 2223),
    "_nv038017rm": (0x007E9140, 55),
    "_nv038504rm": (0x007E9180, 176),
    "_nv038431rm": (0x007E8EB0, 229),
    "_nv038406rm": (0x007E8DE0, 203),
    "_nv038145rm": (0x007EE900, 299),
    "_nv038279rm": (0x007EB860, 778),
    "_nv047367rm": (0x007E7CF0, 178),
    "_nv037939rm": (0x007E9020, 138),
    "_nv038543rm": (0x007DF6F0, 23),
    "_nv021147rm": (0x00240AD0, 792),
    "_nv038149rm": (0x007E8BD0, 255),
    "_nv038156rm": (0x007EFD70, 109),
    "_nv038282rm": (0x007EB060, 91),
    "_nv038296rm": (0x007EA2F0, 816),
    "_nv038151rm": (0x007E92F0, 405),
    "_nv038166rm": (0x007EC000, 693),
    "_nv038447rm": (0x007FA8C0, 617),
    "_nv037898rm": (0x007EF530, 297),
    "_nv038499rm": (0x007F8120, 3051),
    "_nv038539rm": (0x007E0E10, 2171),
    "_nv020159rm": (0x00222850, 161),
    "_nv020782rm": (0x00241170, 109),
    "_nv047698rm": (0x007E6F70, 301),
    "_nv039739rm": (0x0017AAF0, 758),
    "_nv039709rm": (0x0017AA20, 115),
    "_nv019124rm": (0x0016D1E0, 957),
    "_nv057428rm": (0x00BFFC70, 16),
    "_nv057429rm": (0x00842550, 23),
    "_nv047202rm": (0x00841FF0, 1369),
    "_nv057433rm": (0x008427B0, 3902),
    "_nv021657rm": (0x008425D0, 191),
    "_nv058344rm": (0x007D2C00, 398),
    "_nv058284rm": (0x007D2FB0, 430),
    "_nv058342rm": (0x007D5BB0, 504),
}

# Substring fingerprints checked in `objdump -dr --disassemble=<sym>`.
EXPECTED_DISASM_PATTERNS: dict[str, list[str]] = {
    "_nv047218rm": [
        "0x22700(,%r15,4)",
        "cmp    $0x12,%edx",
        "and    $0xfff000,%esi",
    ],
    "_nv047224rm": [
        "cmpb   $0xb,0x1(%rbx)",
        "and    $0xfff000,%ecx",
    ],
    "_nv038017rm": [
        "lea    0x148(%rax),%ecx",
        "shr    $0x10,%eax",
        "and    $0x3f,%eax",
    ],
    "_nv038504rm": [
        "lea    0x148(%rax),%ecx",
        "and    $0xffc0ffff,%eax",
        "and    $0x3f0000,%edx",
    ],
    "_nv038431rm": [
        "lea    0x144(%rax),%ecx",
        "and    $0x3f,%ebx",
    ],
    "_nv038406rm": [
        "movzbl 0xd24(%r13,%rdx,1),%r15d",
        "lea    0x140(%rax),%ecx",
        "bts    %r9d,%eax",
        "bts    %r15d,%eax",
    ],
    "_nv038145rm": [
        "add    $0x18,%ecx",
        "or     $0x80000000,%eax",
    ],
    "_nv021147rm": [
        "mov    $0x132410,%ecx",
        "mov    $0x22424,%ecx",
        "and    $0xffffe3f8,%r8d",
        "and    $0xffffdfff,%r8d",
        "or     $0x10,%r8d",
        "add    $0x132420,%r15d",
        "add    $0x132424,%ecx",
    ],
    "_nv037939rm": [
        "lea    0x800(%rax),%ecx",
        "or     $0x40,%eax",
    ],
    "_nv047367rm": [
        "mov    $0x20,%eax",
        "mov    $0x21,%eax",
        "mov    $0x26,%eax",
    ],
    "_nv039739rm": [
        "mov    $0x14,%r8d",
        ".data+0x10c20",
        "imul   $0xd4,%rax,%rax",
        "or     $0x40000000,%edx",
        "cmp    $0xf,%esi",
    ],
    "_nv039709rm": [
        "add    $0xd4,%rcx",
        "mov    0xd0(%rcx),%edx",
    ],
    "_nv047202rm": [
        "movb   $0x1,0x10(%rbx)",
        "movb   $0x1,0x20(%rbx)",
        "movl   $0x2020202,0x4(%rbx)",
    ],
    "_nv058344rm": [
        "mov    0xc88(%rbx),%rdx",
        "bt     %r14,%rdx",
        "mov    $0x1f,%eax",
    ],
    "_nv058284rm": [
        "mov    0xc88(%r12),%rax",
        "bt     %r14,%rax",
        "mov    $0x1f,%eax",
    ],
    "_nv058342rm": [
        "mov    0xc88(%r12),%rdx",
        "bt     %rax,%rdx",
        "cmp    $0x6,%al",
    ],
}

# (rodata_entry_offset, cmd, param_size, handler_reloc_prefix)
EXPECTED_RMCTRL_ENTRIES: list[tuple[int, int, int, str]] = [
    (0x4DB0380, 0x20803001, 0x0030, ".text + bffc70"),
    (0x4DB03A0, 0x20803002, 0x3420, "_nv057433rm + 0"),
    (0x4DB0440, 0x2080300C, 0x0008, "_nv058344rm + 0"),
    (0x4DB0460, 0x2080300E, 0x0008, "_nv058284rm + 0"),
    (0x4DB0520, 0x20803023, 0x0008, "_nv058342rm + 0"),
]

# All 20 entries of DAT_00f8f4a0:
# (sysmem, max_peer, num_peers, sym, sw, expose, pce[0..9], raw_grce[0..2])
EXPECTED_DAT_00F8F4A0: list[
    tuple[int, int, int, int, int, int, list[int], list[int]]
] = [
    (0, 0, 0, 1, 0, 0x00F, [15, 2, 3, 0, 1, 15, 15, 15, 15], [15, 15]),
    (2, 2, 2, 1, 0, 0x03F, [15, 2, 2, 3, 3, 4, 4, 5, 5], [2, 3]),
    (3, 3, 1, 1, 0, 0x03F, [15, 2, 2, 3, 3, 4, 4, 5, 5], [2, 3]),
    (3, 0, 0, 1, 0, 0x00F, [15, 1, 1, 2, 2, 3, 3, 15, 15], [1, 15]),
    (2, 0, 0, 1, 0, 0x00F, [15, 1, 1, 2, 2, 3, 3, 15, 15], [1, 15]),
    (0, 2, 1, 1, 0, 0x01F, [2, 3, 4, 4, 0, 1, 15, 15, 15], [15, 15]),
    (0, 3, 1, 1, 0, 0x03F, [2, 3, 4, 4, 4, 5, 5, 0, 1], [15, 15]),
    (0, 4, 1, 1, 0, 0x03F, [2, 2, 3, 4, 4, 4, 4, 5, 5], [2, 3]),
    (0, 6, 1, 1, 0, 0x03F, [2, 3, 4, 4, 4, 4, 4, 5, 5], [5, 3]),
    (0, 3, 2, 1, 0, 0x03F, [2, 3, 4, 5, 0, 4, 5, 0, 15], [15, 0]),
    (0, 4, 2, 0, 0, 0x03F, [2, 3, 4, 4, 4, 4, 5, 5, 0], [15, 0]),
    (0, 2, 3, 1, 0, 0x07F, [2, 3, 4, 4, 5, 5, 6, 6, 0], [15, 0]),
    (0, 2, 3, 0, 0, 0x07F, [2, 3, 4, 4, 5, 5, 6, 6, 0], [15, 0]),
    (0, 2, 4, 0, 0, 0x0FF, [2, 3, 4, 4, 5, 5, 6, 7, 15], [4, 5]),
    (0, 1, 255, 1, 1, 0x01F, [2, 3, 4, 0, 1, 15, 15, 15, 15], [15, 15]),
    (0, 2, 255, 1, 1, 0x01F, [2, 3, 4, 4, 0, 1, 15, 15, 15], [15, 15]),
    (0, 3, 255, 1, 1, 0x03F, [2, 3, 4, 4, 4, 5, 5, 0, 1], [15, 15]),
    (0, 4, 255, 1, 1, 0x03F, [2, 3, 4, 4, 4, 4, 5, 5, 0], [15, 0]),
    (0, 5, 255, 1, 1, 0x03F, [2, 3, 4, 4, 4, 4, 4, 5, 5], [5, 3]),
    (0, 6, 255, 1, 1, 0x03F, [2, 3, 4, 4, 4, 4, 4, 5, 5], [5, 3]),
]


def parse_sections(binary: Path) -> dict[str, tuple[int, int, int]]:
    out = subprocess.check_output(["readelf", "-WS", str(binary)], text=True)
    secs: dict[str, tuple[int, int, int]] = {}
    for line in out.splitlines():
        if "]" in line and line.strip().startswith("["):
            parts = line.split("]", 1)[1].split()
            if len(parts) >= 5 and parts[0].startswith("."):
                secs[parts[0]] = (int(parts[2], 16), int(parts[3], 16), int(parts[4], 16))
    return secs


def verify_provenance(binary: Path) -> None:
    size = binary.stat().st_size
    if size != EXPECTED_SIZE:
        raise AssertionError(f"size mismatch: got {size}, expected {EXPECTED_SIZE}")
    h = hashlib.sha256()
    with binary.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    digest = h.hexdigest()
    if digest != EXPECTED_SHA256:
        raise AssertionError(f"SHA-256 mismatch: got {digest}, expected {EXPECTED_SHA256}")


def verify_symbols(binary: Path) -> None:
    out = subprocess.check_output(["readelf", "-Ws", str(binary)], text=True)
    found: dict[str, tuple[int, int]] = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 8 and parts[7] in EXPECTED_SYMBOLS and parts[6] == "1":
            found[parts[7]] = (int(parts[1], 16), int(parts[2], 0))
    for name, expected in EXPECTED_SYMBOLS.items():
        if name not in found:
            raise AssertionError(f"missing ELF .text symbol {name}")
        if found[name] != expected:
            raise AssertionError(
                f"{name}: got (0x{found[name][0]:08x}, {found[name][1]}), "
                f"expected (0x{expected[0]:08x}, {expected[1]})"
            )


def verify_disasm(binary: Path) -> None:
    for sym, patterns in EXPECTED_DISASM_PATTERNS.items():
        dis = subprocess.check_output(
            ["objdump", "-dr", f"--disassemble={sym}", str(binary)], text=True
        )
        for pat in patterns:
            if pat not in dis:
                raise AssertionError(f"{sym}: missing expected pattern {pat!r}")


def verify_rmctrl_table(binary: Path, secs: dict[str, tuple[int, int, int]]) -> None:
    _, ro_off, _ = secs[".rodata"]
    rel_out = subprocess.check_output(["readelf", "-r", str(binary)], text=True)
    ro_rels: dict[int, str] = {}
    in_ro = False
    for line in rel_out.splitlines():
        if line.startswith("Relocation section '"):
            in_ro = "'.rela.rodata'" in line
        elif in_ro:
            parts = line.split()
            if len(parts) >= 5:
                try:
                    ro_rels[int(parts[0], 16)] = " ".join(parts[4:])
                except ValueError:
                    pass
    with binary.open("rb") as f:
        for entry_off, exp_cmd, exp_size, exp_handler in EXPECTED_RMCTRL_ENTRIES:
            f.seek(ro_off + entry_off + 0x10)
            cmd, param_size = struct.unpack("<II", f.read(8))
            if cmd != exp_cmd or param_size != exp_size:
                raise AssertionError(
                    f".rodata+0x{entry_off:x}: got (0x{cmd:08x}, 0x{param_size:x}), "
                    f"expected (0x{exp_cmd:08x}, 0x{exp_size:x})"
                )
            rel = ro_rels.get(entry_off, "")
            if rel != exp_handler:
                raise AssertionError(
                    f".rodata+0x{entry_off:x} handler reloc: got {rel!r}, expected {exp_handler!r}"
                )


def verify_dat_00f8f4a0(
    binary: Path, secs: dict[str, tuple[int, int, int]], dump: bool
) -> None:
    _, data_off, _ = secs[".data"]
    with binary.open("rb") as f:
        f.seek(data_off + DAT_00F8F4A0_DATA_OFFSET)
        raw = f.read(DAT_00F8F4A0_ENTRIES * DAT_00F8F4A0_STRIDE)
    for idx, exp in enumerate(EXPECTED_DAT_00F8F4A0):
        e = raw[idx * DAT_00F8F4A0_STRIDE : (idx + 1) * DAT_00F8F4A0_STRIDE]
        sysmem, max_peer, num_peers = struct.unpack_from("<III", e, 0x00)
        bsym, bsw = struct.unpack_from("<BB", e, 0x0C)
        pce = list(struct.unpack_from("<9I", e, 0x10))
        grce = list(struct.unpack_from("<2I", e, 0x70))
        (expose,) = struct.unpack_from("<I", e, 0xD0)
        got = (sysmem, max_peer, num_peers, bsym, bsw, expose, pce, grce)
        if dump:
            print(
                f"[{idx:2d}] sys={sysmem} maxP={max_peer} nP={num_peers:3d} "
                f"sym={bsym} sw={bsw} expose=0x{expose:03x} pce={pce} grce={grce}"
            )
        if got != exp:
            raise AssertionError(f"DAT_00f8f4a0[{idx}] mismatch:\n  got={got}\n  exp={exp}")


def resolve_binary(cli_path: str | None) -> Path:
    if cli_path:
        return Path(cli_path)
    env_path = os.environ.get("NV_RS_STOCK_BINARY")
    if env_path:
        return Path(env_path)
    return DEFAULT_BINARY


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "binary",
        nargs="?",
        help="Path to stock 580.178.04 nv-kernel.o_binary (default: $NV_RS_STOCK_BINARY or target/stock-580.178.04/nv-kernel.o_binary)",
    )
    ap.add_argument(
        "--strict",
        action="store_true",
        help="Fail with non-zero exit status if the stock binary is absent.",
    )
    ap.add_argument(
        "--dump-table",
        action="store_true",
        help="Print all 20 decoded DAT_00f8f4a0 entries.",
    )
    args = ap.parse_args()

    binary = resolve_binary(args.binary)
    if not binary.is_file():
        msg = f"skip: stock binary not found at {binary}"
        if args.strict:
            print(f"ERROR: {msg}", file=sys.stderr)
            return 1
        print(msg)
        return 0

    verify_provenance(binary)
    secs = parse_sections(binary)
    verify_symbols(binary)
    verify_disasm(binary)
    verify_rmctrl_table(binary, secs)
    verify_dat_00f8f4a0(binary, secs, dump=args.dump_table)
    print(
        f"OK: verified {binary.name} ({EXPECTED_SHA256[:12]}...), "
        f"{len(EXPECTED_SYMBOLS)} symbols, {len(EXPECTED_DISASM_PATTERNS)} disasm checks, "
        f"{len(EXPECTED_RMCTRL_ENTRIES)} RM ctrl entries, and {DAT_00F8F4A0_ENTRIES} DAT_00f8f4a0 entries."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
