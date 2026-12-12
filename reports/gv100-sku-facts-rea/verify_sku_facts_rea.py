#!/usr/bin/env python3
"""Reproducible static REA verifier for PR #1269 (GV100 workstation SKU facts, ECC, VBIOS BIT, display fuse).

Inspects stock 580.178.04 `nv-kernel.o_binary` using standard-library ELF/struct parsing and
`readelf`/`objdump` to verify every symbol, section offset, instruction immediate, RM control
table entry, and GV100 PCI product table entry cited in `README.md`.

Exits 0 with a skip notice when `nv-kernel.o_binary` is absent unless `--require-binary` is passed.
"""

from __future__ import annotations

import argparse
import bisect
import hashlib
import os
import re
import struct
import subprocess
import sys
from pathlib import Path

EXPECTED_SIZE = 112_677_456
EXPECTED_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"

EXPECTED_TEXT_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv030372rm": (0x5F13E0, 0x2A),
    "_nv000892rm": (0x25A2A0, 0xD6),
    "_nv000890rm": (0x260DF0, 0x71),
    "_nv018541rm": (0x139AA0, 0xD1),
    "_nv030402rm": (0x5F06A0, 0x148),
    "_nv044322rm": (0x488150, 0xD0),
    "_nv045556rm": (0x4A9A70, 0x66),
    "_nv057871rm": (0xBFFE20, 0x10),
    "_nv057612rm": (0x5FBC10, 0x98),
    "_nv057607rm": (0x5FA6E0, 0x88),
    "_nv057610rm": (0x5FAF90, 0x293),
    "_nv029277rm": (0x601090, 0x1D3),
    "_nv058593rm": (0x958E50, 0x82),
    "_nv058592rm": (0x959540, 0x82),
    "_nv058596rm": (0x959E60, 0x65),
    "_nv058598rm": (0x95A140, 0xBB),
    "_nv058597rm": (0x959ED0, 0x268),
    "_nv058431rm": (0x85F2C0, 0x5A3),
    "_nv058555rm": (0x877F50, 0x6A),
    "_nv058554rm": (0x8780A0, 0x6A),
    "_nv058503rm": (0x87EC10, 0xF1),
    "_nv058504rm": (0x87ED10, 0x18B),
}

# (rodata_entry_offset, cmd_id, param_size, handler_symbol)
EXPECTED_RM_CONTROLS: list[tuple[int, int, int, str]] = [
    (0x4DAB920, 0x2080012F, 0x5B8, "_nv057871rm"),
    (0x4DB1140, 0x20803404, 0x2, "_nv057612rm"),
    (0x4DB3B60, 0x2080B400, 0x5A0, "_nv057607rm"),
    (0x4DB3BA0, 0x2080B402, 0x38, "_nv057610rm"),
    (0x4DAB280, 0xC3E10101, 0x610, "_nv029277rm"),
    (0x4DB3460, 0x2080A618, 0x21AC, "_nv058593rm"),
    (0x4DB34A0, 0x2080A61A, 0x1150, "_nv058592rm"),
    (0x4DB34E0, 0x2080A61D, 0xC, "_nv058596rm"),
    (0x4DB3500, 0x2080A61F, 0x8, "_nv058598rm"),
    (0x4DB43E0, 0x2080E61E, 0xC, "_nv058597rm"),
    (0x4DB2500, 0x2080A026, 0x214, "_nv058431rm"),
    (0x4DB2CE0, 0x2080A0A4, 0x10744, "_nv058555rm"),
    (0x4DB2D00, 0x2080A0A6, 0x87A0, "_nv058554rm"),
    (0x4DB2D20, 0x2080A0A7, 0x3A8C, "_nv058503rm"),
    (0x4DB2D40, 0x2080A0A8, 0x4D0C, "_nv058504rm"),
]

# (rodata_offset, device_id, subdevice_id, subvendor_id, expected_name)
EXPECTED_GV100_PRODUCTS: list[tuple[int, int, int, int, str]] = [
    (0x4DF7B10, 0x1D81, 0x0000, 0x0000, "NVIDIA TITAN V"),
    (0x4DF7B20, 0x1DB1, 0x0000, 0x0000, "Tesla V100-SXM2-16GB"),
    (0x4DF7B40, 0x1DB3, 0x0000, 0x0000, "Tesla V100-FHHL-16GB"),
    (0x4DF7B50, 0x1DB4, 0x0000, 0x0000, "Tesla V100-PCIE-16GB"),
    (0x4DF7B70, 0x1DB5, 0x0000, 0x0000, "Tesla V100-SXM2-32GB"),
    (0x4DF7B90, 0x1DB6, 0x0000, 0x0000, "Tesla V100-PCIE-32GB"),
    (0x4DF7BA0, 0x1DB7, 0x0000, 0x0000, "Tesla V100-DGXS-32GB"),
    (0x4DF7BB0, 0x1DB8, 0x0000, 0x0000, "Tesla V100-SXM3-32GB"),
    (0x4DF7BD0, 0x1DBA, 0x0000, 0x0000, "Quadro GV100"),
    (0x4DF7BE0, 0x1DBA, 0x12EB, 0x10DE, "NVIDIA TITAN V JHH Special Edition"),
    (0x4DF7C10, 0x1DF6, 0x0000, 0x0000, "Tesla V100S-PCIE-32GB"),
]

# Required disassembly substrings per function symbol
EXPECTED_DISASM_PATTERNS: dict[str, list[str]] = {
    "_nv030372rm": ["$0x21c04", "not    %eax", "and    $0x1,%eax"],
    "_nv000892rm": ["$0xb8ff", "$0x544942", "_nv000890rm"],
    "_nv000890rm": ["0x8(%rsi),%esi", "test   %r12b,%r12b", "$0xffff,%eax"],
    "_nv018541rm": ["$0x22430", "$0x22434", "$0x22438"],
    "_nv030402rm": ["$0x2243c"],
    "_nv044322rm": ["$0x9a0470", "shr    $0x6,%eax", "and    $0x1,%eax"],
    "_nv045556rm": ["$0x9a052c", "andb   $0x1,(%r12)"],
    "_nv029277rm": ["$0x610", "0xc(%rbx),%ecx", "$0x2f"],
    "_nv057607rm": ["$0x5a0", "$0x56"],
    "_nv057612rm": ["0x1f81(%r12)", "0x1f82(%r12)", "$0x56"],
}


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


def parse_symbols(
    binary: Path,
) -> tuple[dict[int, tuple[int, int, str, str]], dict[str, tuple[int, int, str]], list[tuple[int, int, str]]]:
    out = subprocess.check_output(["readelf", "-Ws", str(binary)], text=True)
    by_idx: dict[int, tuple[int, int, str, str]] = {}
    by_name: dict[str, tuple[int, int, str]] = {}
    text_funcs: list[tuple[int, int, str]] = []
    for line in out.splitlines():
        m = re.match(
            r"\s*(\d+):\s+([0-9a-f]+)\s+(\d+|0x[0-9a-f]+)\s+(\w+)\s+\w+\s+\w+\s+(\d+|\w+)\s+(\S+)",
            line,
        )
        if not m:
            continue
        idx = int(m.group(1))
        val = int(m.group(2), 16)
        size = int(m.group(3), 0)
        typ = m.group(4)
        shndx = m.group(5)
        name = m.group(6)
        by_idx[idx] = (val, size, shndx, name)
        by_name[name] = (val, size, shndx)
        if typ == "FUNC" and shndx == "1":
            text_funcs.append((val, size, name))
    text_funcs.sort()
    return by_idx, by_name, text_funcs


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
    _, rro_off, rro_sz = sections[".rela.rodata"]
    by_idx, by_name, text_funcs = parse_symbols(binary)
    func_starts = [f[0] for f in text_funcs]

    def sym_at_text(off: int) -> str | None:
        pos = bisect.bisect_right(func_starts, off) - 1
        if pos >= 0:
            st, sz, nm = text_funcs[pos]
            if st <= off < st + sz:
                return nm
        return None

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

    # 2. Verify disassembly immediates for key hardware/control functions.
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

    # 3. Verify .rodata + .rela.rodata RM control table and GV100 PCI product table.
    with binary.open("rb") as fh:
        fh.seek(ro_off)
        ro = fh.read(ro_sz)
        fh.seek(rro_off)
        rb = fh.read(rro_sz)

    rela_ro: dict[int, tuple[int, int]] = {}
    for pos in range(0, len(rb), 24):
        r_off, r_info, r_add = struct.unpack_from("<QQq", rb, pos)
        rela_ro[r_off] = (r_info >> 32, r_add)

    for entry_off, exp_cmd, exp_psz, exp_handler in EXPECTED_RM_CONTROLS:
        cmd, psz = struct.unpack_from("<II", ro, entry_off + 0x10)
        if cmd != exp_cmd or psz != exp_psz:
            print(
                f"FAIL: RM ctrl @ .rodata+{entry_off:#x} got ({cmd:#x}, {psz:#x}), "
                f"expected ({exp_cmd:#x}, {exp_psz:#x})",
                file=sys.stderr,
            )
            return 1
        rel = rela_ro.get(entry_off)
        if rel is None:
            print(f"FAIL: missing handler reloc @ .rodata+{entry_off:#x}", file=sys.stderr)
            return 1
        rsym, radd = rel
        _, _, _, sname = by_idx[rsym]
        resolved = sym_at_text(radd) if sname == ".text" else sname
        if resolved != exp_handler:
            print(
                f"FAIL: RM ctrl {exp_cmd:#x} handler {resolved!r} != {exp_handler!r}",
                file=sys.stderr,
            )
            return 1

    for entry_off, exp_dev, exp_subdev, exp_subven, exp_name in EXPECTED_GV100_PRODUCTS:
        dev, subdev, subven, _ = struct.unpack_from("<4H", ro, entry_off)
        if (dev, subdev, subven) != (exp_dev, exp_subdev, exp_subven):
            print(
                f"FAIL: PCI entry @ .rodata+{entry_off:#x} got "
                f"({dev:#x}, {subdev:#x}, {subven:#x})",
                file=sys.stderr,
            )
            return 1
        rel = rela_ro.get(entry_off + 8)
        if rel is None:
            print(f"FAIL: missing product string reloc @ .rodata+{entry_off + 8:#x}", file=sys.stderr)
            return 1
        rsym, radd = rel
        if by_idx[rsym][3] != ".rodata":
            print(f"FAIL: unexpected product string section @ .rodata+{entry_off + 8:#x}", file=sys.stderr)
            return 1
        end = ro.find(b"\x00", radd)
        got_name = ro[radd:end].decode("ascii")
        if got_name != exp_name:
            print(
                f"FAIL: PCI {exp_dev:#x} name {got_name!r} != {exp_name!r}",
                file=sys.stderr,
            )
            return 1

    print(
        f"PASS: verified {binary.name} ({size} bytes, sha256={digest[:16]}...): "
        f"{len(EXPECTED_TEXT_SYMBOLS)} .text symbols, {len(EXPECTED_DISASM_PATTERNS)} disasm checks, "
        f"{len(EXPECTED_RM_CONTROLS)} RM control entries, {len(EXPECTED_GV100_PRODUCTS)} GV100 PCI entries"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
