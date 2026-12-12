#!/usr/bin/env python3
"""Verify static disassembly ([D]) claims in reports/gv100-fan-cooler-rea/README.md
against NVIDIA proprietary 580.178.04 nv-kernel.o_binary.

Offline CI safe: when the proprietary binary is absent and --require-binary is
not passed, exits 0 with a SKIP message.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import struct
import subprocess
import sys

EXPECTED_SHA256 = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
EXPECTED_SIZE = 112_677_456

# (symbol_name, expected_va, expected_size)
EXPECTED_SYMBOLS: list[tuple[str, int, int]] = [
    ("_nv051586rm", 0x0096DAA0, 0x153),
    ("_nv051329rm", 0x00933360, 0xEC),
    ("_nv051334rm", 0x00933450, 0x112),
    ("_nv051339rm", 0x00933570, 0x6A),
    ("_nv051635rm", 0x0096CC30, 0x12C),
    ("_nv051639rm", 0x0096D270, 0x18B),
    ("_nv059254rm", 0x00A8BF50, 0x20E),
    ("_nv059261rm", 0x00A8C160, 0x2A2),
    ("_nv059077rm", 0x00A88A00, 0xD6),
    ("_nv059078rm", 0x00A89B00, 0xA0),
    ("_nv059084rm", 0x00A8A610, 0x1C),
    ("_nv030016rm", 0x009E3480, 0x6A),
    ("_nv059910rm", 0x002B6AB0, 0x4C9),
    ("_nv059991rm", 0x0025C080, 0x55),
    ("_nv059992rm", 0x0025C0E0, 0x55),
    ("_nv000199rm", 0x002B5010, 0xBB),
    ("_nv000200rm", 0x002B50D0, 0x110),
    ("_nv013029rm", 0x002B40F0, 0x4E7),
    ("_nv013030rm", 0x002B45E0, 0x51F),
    ("_nv027034rm", 0x00464B70, 0xE5),
    ("_nv027163rm", 0x0046DDB0, 0xF7),
    ("_nv013269rm", 0x00466140, 0x2C9),
    ("_nv013270rm", 0x00466720, 0xF5),
    ("_nv013271rm", 0x00466820, 0xF5),
    ("_nv027097rm", 0x0046A300, 0x112),
    ("_nv027099rm", 0x0046A420, 0x112),
    ("_nv027100rm", 0x0046A110, 0xAA),
    ("_nv027107rm", 0x004676A0, 0x94),
    ("_nv027108rm", 0x00468C50, 0xD2),
    ("_nv057637rm", 0x00463940, 0x25D),
    ("_nv057638rm", 0x00463730, 0x14A),
    ("_nv057639rm", 0x00463880, 0xB6),
    ("_nv057640rm", 0x00463BA0, 0x1DE),
    ("_nv057643rm", 0x004683E0, 0x25F),
    ("_nv057644rm", 0x00468180, 0x198),
    ("_nv057645rm", 0x00468320, 0xB6),
    ("_nv057646rm", 0x00468640, 0x1F5),
]

# Disassembly substrings verified inside each symbol's objdump -dr output.
DISASM_CHECKS: list[tuple[str, list[str]]] = [
    (
        "_nv051586rm",
        [
            "cmp    $0x5c,%al",
            "cmp    $0x5d,%al",
            "cmp    $0x5e,%al",
            "cmp    $0x57,%al",
            "cmp    $0x59,%al",
            "mov    $0x118f10,%ecx",
            "cmp    $0x10,%r14d",
            "cmpb   $0x1,0xe(%rbp)",
            "cmpb   $0x1,0xf(%rbp)",
            "test   $0x8000000,%eax",
            "mov    $0xa,%eax",
        ],
    ),
    (
        "_nv051329rm",
        [
            "cmp    $0xa,%edx",
            "mov    $0x118f10,%ecx",
            "mov    $0x118f14,%ecx",
            "and    $0x1fff,%eax",
            "and    $0x1fff,%edx",
            "shr    $0x1f,%eax",
        ],
    ),
    (
        "_nv051334rm",
        [
            "cmp    $0xa,%edx",
            "mov    $0x118f10,%ecx",
            "mov    $0x118f14,%ecx",
            "and    $0xffffe000,%eax",
            "and    $0x7fffffff,%eax",
            "or     $0x80000000,%ebx",
        ],
    ),
    (
        "_nv051339rm",
        [
            "cmp    $0xa,%edx",
            "mov    $0x118f10,%ecx",
            "shr    $0x18,%eax",
        ],
    ),
    (
        "_nv051635rm",
        [
            "mov    $0xe11c,%ecx",
            "mov    $0xe120,%ecx",
            "mov    $0xe114,%ecx",
            "mov    $0xe118,%ecx",
            "and    $0xffffff,%eax",
            "shr    $0x1f,%eax",
        ],
    ),
    (
        "_nv051639rm",
        [
            "mov    $0xe11c,%ecx",
            "mov    $0xe120,%ecx",
            "mov    $0xe114,%ecx",
            "mov    $0xe118,%ecx",
            "or     $0x40000000,%ebx",
        ],
    ),
    (
        "_nv059254rm",
        [
            "cmp    $0x3,%edx",
            "mov    $0x200d8,%ecx",
            "mov    $0x200dc,%ecx",
            "and    $0x1fff,%eax",
            "lea    0x20340(,%rax,8),%ecx",
        ],
    ),
    (
        "_nv059261rm",
        [
            "cmp    $0x3,%edx",
            "mov    $0x200d8,%ecx",
            "mov    $0x200dc,%ecx",
            "and    $0xffffe000,%r8d",
            "or     $0x40000000,%r8d",
        ],
    ),
    (
        "_nv059078rm",
        [
            "mov    $0x20350,%ecx",
            "mov    $0xf4240,%edx",
            "shr    $0x19,%ecx",
            "and    $0x3,%ecx",
            "and    $0x7ffff,%eax",
            "cmp    $0x7ffff,%eax",
        ],
    ),
    (
        "_nv059084rm",
        [
            "mov    $0x204b0,%ecx",
        ],
    ),
    (
        "_nv030016rm",
        [
            "cmpb   $0x0,0x75f(%rdi,%rax,1)",
            "sete   %r10b",
        ],
    ),
    (
        "_nv059910rm",
        [
            "test   $0x40,%al",
        ],
    ),
    (
        "_nv059991rm",
        [
            "mov    0x430(%rdi),%eax",
        ],
    ),
    (
        "_nv059992rm",
        [
            "mov    0x434(%rdi),%eax",
        ],
    ),
    (
        "_nv013029rm",
        [
            ".rodata+0x4c4c3b4",
            ".rodata+0x4c4c3af",
            "imul   $0x51eb851f,%rdx,%rdx",
            "cmp    $0x32,%eax",
        ],
    ),
    (
        "_nv013030rm",
        [
            ".rodata+0x4c4c3d1",
            ".rodata+0x4c4c3bf",
            ".rodata+0x4c4c3c7",
            "and    $0x7fff8,%eax",
        ],
    ),
    (
        "_nv027034rm",
        [
            "cmp    $0xff,%eax",
            "movb   $0x0,0x90(%rbx)",
        ],
    ),
    (
        "_nv027163rm",
        [
            "_nv027043rm",
            "_nv027079rm",
            "movb   $0x1,0x139(%rbx)",
        ],
    ),
    (
        "_nv013269rm",
        [
            "shl    $0x10,%eax",
            "div    %ecx",
            "shr    $1,%ecx",
            "seta   %dl",
        ],
    ),
    (
        "_nv013270rm",
        [
            "mov    %eax,0x28(%rbx)",
            "mov    %eax,0x2c(%rbx)",
            "mov    %al,0x30(%rbx)",
            "mov    %eax,0x34(%rbx)",
        ],
    ),
    (
        "_nv027097rm",
        [
            "mov    %eax,0x4(%rbx)",
            "mov    %al,0x10(%rbx)",
            "mov    %al,0x11(%rbx)",
            "mov    %al,0x40(%rbx)",
            "mov    %eax,0x54(%rbx)",
        ],
    ),
    (
        "_nv027108rm",
        [
            "mov    %al,0x4(%rbx)",
            "mov    %ax,0x6(%rbx)",
        ],
    ),
]

# Expected .rodata RM control export table entries:
# (rodata_offset, cmd_id, params_size, flags, handler_symbol)
EXPECTED_RM_CONTROLS: list[tuple[int, int, int, int, str]] = [
    (0x04DB17C0, 0x2080852E, 528, 0x48, "_nv057638rm"),
    (0x04DB17E0, 0x2080852F, 776, 0x48, "_nv057639rm"),
    (0x04DB1800, 0x20808530, 912, 0x48, "_nv057637rm"),
    (0x04DB3CA0, 0x2080C531, 912, 0x44, "_nv057640rm"),
    (0x04DB1820, 0x20808532, 336, 0x48, "_nv057644rm"),
    (0x04DB1840, 0x20808533, 584, 0x48, "_nv057645rm"),
    (0x04DB1860, 0x20808534, 1488, 0x48, "_nv057643rm"),
    (0x04DB3CC0, 0x2080C535, 1488, 0x44, "_nv057646rm"),
]

# Expected .rodata VBIOS unpacker format strings referenced by _nv013029rm, _nv013030rm, _nv037435rm
EXPECTED_RODATA_STRINGS: list[tuple[int, str]] = [
    (0x04C4C3B9, "2b"),
    (0x04C4C3AC, "4b"),
    (0x04C4C3A3, "6b"),
    (0x04C4C3A9, "8b"),
    (0x04C4C3A6, "9b"),
    (0x04C4C3B4, "2b5d"),
    (0x04C4C3AF, "2b6d"),
    (0x04C4C3BC, "5b"),
    (0x04C4C3D1, "3b1w7d"),
    (0x04C4C3BF, "3b1w12d"),
    (0x04C4C3C7, "3b1w12d1b"),
    (0x04C4A6AE, "24d"),
    (0x04C4A6B2, "22d"),
]


def locate_binary(explicit: str | None) -> pathlib.Path | None:
    if explicit:
        p = pathlib.Path(explicit)
        return p if p.is_file() else None
    env_path = os.environ.get("NV_RS_STOCK_NV_KERNEL_O")
    if env_path:
        p = pathlib.Path(env_path)
        if p.is_file():
            return p
    repo_root = pathlib.Path(__file__).resolve().parents[2]
    candidates = [
        repo_root / "target" / "stock-580.178.04" / "nv-kernel.o_binary",
        repo_root / "target" / "stock-580-kmods" / "nvidia" / "nv-kernel.o_binary",
        pathlib.Path("/fast-data/src/nvdriver/target/stock-580.178.04/nv-kernel.o_binary"),
    ]
    for cand in candidates:
        if cand.is_file():
            return cand
    return None


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_sections(bin_path: pathlib.Path) -> dict[str, tuple[int, int]]:
    out = subprocess.check_output(["readelf", "-SW", str(bin_path)], text=True)
    sections: dict[str, tuple[int, int]] = {}
    for line in out.splitlines():
        if line.strip().startswith("["):
            rest = line.split("]", 1)[1].split()
            if len(rest) >= 6:
                try:
                    sections[rest[0]] = (int(rest[3], 16), int(rest[4], 16))
                except ValueError:
                    pass
    return sections


def parse_symbols(bin_path: pathlib.Path) -> dict[str, tuple[int, int]]:
    out = subprocess.check_output(["readelf", "-sW", str(bin_path)], text=True)
    syms: dict[str, tuple[int, int]] = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 8 and parts[3] == "FUNC" and parts[6] == "1":
            syms[parts[7]] = (int(parts[1], 16), int(parts[2], 0))
    return syms


def parse_rodata_relocs(bin_path: pathlib.Path) -> dict[int, str]:
    out = subprocess.check_output(["readelf", "-rW", str(bin_path)], text=True)
    in_rodata = False
    relocs: dict[int, str] = {}
    for line in out.splitlines():
        if line.startswith("Relocation section '"):
            in_rodata = "'.rela.rodata'" in line
            continue
        if not in_rodata:
            continue
        parts = line.split()
        if len(parts) >= 5:
            try:
                relocs[int(parts[0], 16)] = parts[4]
            except ValueError:
                pass
    return relocs


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", help="Path to stock 580.178.04 nv-kernel.o_binary")
    ap.add_argument(
        "--require-binary",
        action="store_true",
        help="Fail instead of skipping when nv-kernel.o_binary is unavailable",
    )
    args = ap.parse_args()

    bin_path = locate_binary(args.binary)
    if bin_path is None:
        if args.require_binary:
            print("FAIL: stock 580.178.04 nv-kernel.o_binary not found", file=sys.stderr)
            return 1
        print("SKIP: stock 580.178.04 nv-kernel.o_binary not present (offline mode)")
        return 0

    failures: list[str] = []

    actual_size = bin_path.stat().st_size
    if actual_size != EXPECTED_SIZE:
        failures.append(f"size mismatch: got {actual_size}, expected {EXPECTED_SIZE}")

    actual_sha = sha256_file(bin_path)
    if actual_sha != EXPECTED_SHA256:
        failures.append(f"sha256 mismatch: got {actual_sha}, expected {EXPECTED_SHA256}")

    sections = parse_sections(bin_path)
    if ".text" not in sections or ".rodata" not in sections:
        print("FAIL: ELF missing .text or .rodata section", file=sys.stderr)
        return 1

    # 1. Verify ELF symbol table addresses and sizes
    syms = parse_symbols(bin_path)
    for name, exp_va, exp_sz in EXPECTED_SYMBOLS:
        if name not in syms:
            failures.append(f"missing symbol {name}")
            continue
        va, sz = syms[name]
        if (va, sz) != (exp_va, exp_sz):
            failures.append(
                f"symbol {name}: got (0x{va:x}, 0x{sz:x}), expected (0x{exp_va:x}, 0x{exp_sz:x})"
            )

    # 2. Verify disassembly immediates / instruction patterns
    for name, needles in DISASM_CHECKS:
        if name not in syms:
            continue
        va, sz = syms[name]
        dis = subprocess.check_output(
            [
                "objdump",
                "-dr",
                f"--start-address=0x{va:x}",
                f"--stop-address=0x{va + sz:x}",
                str(bin_path),
            ],
            text=True,
        )
        for needle in needles:
            if needle not in dis:
                failures.append(f"{name} (0x{va:x}): missing disassembly pattern {needle!r}")

    # 3. Verify BIT 'P' v2 0x58/0x5c transfer inside _nv037435rm
    bit_p_dis = subprocess.check_output(
        [
            "objdump",
            "-dr",
            "--start-address=0x2625e0",
            "--stop-address=0x262790",
            str(bin_path),
        ],
        text=True,
    )
    for needle in (
        "cmp    $0x5f,%eax",
        "mov    0x124(%rbp),%rax",
        "mov    %rax,0x430(%r12)",
    ):
        if needle not in bit_p_dis:
            failures.append(f"_nv037435rm BIT 'P' check missing pattern {needle!r}")

    # 4. Verify .rodata VBIOS unpacker format strings and RM fan control dispatch table
    ro_off, ro_sz = sections[".rodata"]
    ro_relocs = parse_rodata_relocs(bin_path)
    with bin_path.open("rb") as f:
        f.seek(ro_off)
        ro_blob = f.read(ro_sz)

        for str_off, exp_str in EXPECTED_RODATA_STRINGS:
            end = ro_blob.find(b"\x00", str_off)
            got = ro_blob[str_off:end].decode("ascii", errors="replace") if end != -1 else ""
            if got != exp_str:
                failures.append(
                    f".rodata+0x{str_off:x}: got string {got!r}, expected {exp_str!r}"
                )

        for ent_off, exp_cmd, exp_sz, exp_flags, exp_fn in EXPECTED_RM_CONTROLS:
            got_fn = ro_relocs.get(ent_off)
            got_flags = struct.unpack_from("<I", ro_blob, ent_off + 8)[0]
            got_cmd, got_sz = struct.unpack_from("<II", ro_blob, ent_off + 16)
            got_export = ro_relocs.get(ent_off + 24)
            if (got_cmd, got_sz, got_flags, got_fn, got_export) != (
                exp_cmd,
                exp_sz,
                exp_flags,
                exp_fn,
                "_nv003269rm",
            ):
                failures.append(
                    f"RM ctrl .rodata+0x{ent_off:x}: got "
                    f"(0x{got_cmd:08x}, {got_sz}, 0x{got_flags:x}, {got_fn}, {got_export}), "
                    f"expected (0x{exp_cmd:08x}, {exp_sz}, 0x{exp_flags:x}, {exp_fn}, _nv003269rm)"
                )

        # 5. Confirm SCI_FAN_ACT0/ACT1 (0x118f18 / 0x118f1c) have 0 direct immediates in .text
        text_off, text_sz = sections[".text"]
        f.seek(text_off)
        text_blob = f.read(text_sz)
        for reg_name, reg_val in (("NV_PGC6_SCI_FAN_ACT0", 0x118F18), ("NV_PGC6_SCI_FAN_ACT1", 0x118F1C)):
            pat = struct.pack("<I", reg_val)
            if text_blob.find(pat) != -1:
                failures.append(f"unexpected direct immediate for {reg_name} (0x{reg_val:x}) in .text")

    if failures:
        for msg in failures:
            print(f"FAIL: {msg}", file=sys.stderr)
        return 1

    print(
        f"PASS: verified {len(EXPECTED_SYMBOLS)} symbols, {len(DISASM_CHECKS)} disassembly "
        f"blocks, {len(EXPECTED_RODATA_STRINGS)} VBIOS format strings, and "
        f"{len(EXPECTED_RM_CONTROLS)} RM fan control entries in {bin_path.name} "
        f"(sha256 {actual_sha[:16]}...)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
