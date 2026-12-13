#!/usr/bin/env python3
"""Verify Volta GV100 NvDisplay v03_00 kernel runtime REA derivations against stock R580.178.04.

Checks [D] static disassembly and .rodata/.rela.rodata RM control dispatch table provenance
only (no live hardware access):
  1. Exact file size (112,677,456 B) and SHA-256 (5269a23f...) of canonical R580.178.04
     nv-kernel.o_binary.
  2. Exact ELF .text VA (st_value) and byte size (st_size) of all verified PDISP/PMGR IRQ,
     channel lifecycle/CHNSTATUS/INST_MEM0, exception restart, and display RM control symbols.
  3. Exact .rodata/.rela.rodata RMCTRL_ENTRY (cmd, paramSize, handler symbol) for all 31
     display & ContextDMA RM controls handled by gv100_display.rs.
  4. Expected PRI register immediates, struct field offsets, masks, and error bounds directly
     in objdump -d disassembly of key runtime handlers.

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
    pathlib.Path("/fast-data/src/nvdriver/target/stock-580.178.04/nv-kernel.o_binary"),
)

# (580.178.04 symbol, VA, size, required regex patterns in objdump -d)
CORE_RUNTIME_SYMBOLS: tuple[tuple[str, int, int, tuple[str, ...]], ...] = (
    # Channel lifecycle, Core-first order, CHNSTATUS == DEALLOC, and FE_INST_MEM0.VALID
    ("_nv022650rm", 0x003AB060, 2358, (r"0xffff",)),
    ("_nv040163rm", 0x002D1DB0, 533, (r"0x6104e0", r"0x6104e4", r"0x610564", r"0x610604", r"0x4010")),
    ("_nv013936rm", 0x002D1C60, 121, (r"0x610630", r"0x610664", r"0x6106e4", r"0x610784")),
    ("_nv023283rm", 0x003AD7F0, 134, (r"0x610630", r"0x610664", r"0x6106e4", r"0x610784")),
    ("_nv025114rm", 0x003AE6F0, 341, (r"0x610010", r"0x610014", r"\$0x9,%edx", r"\$0xa,%edx", r"0x7fffffff")),
    ("_nv025112rm", 0x0034B8B0, 277, (r"0x610010", r"or\s+\$0x8,%edx")),
    # Channel exception diagnostics (channels 0..=80 = 0x50) & restart trigger
    ("_nv024463rm", 0x003AAED0, 346, (r"cmp\s+\$0x50,%r13d", r"0x611020", r"0x611024", r"0x611028")),
    ("_nv023378rm", 0x003AE8C0, 126, (r"0x611020", r"0x611024")),
    # PDISP + PMGR IRQ service (PMC0 bits 26/21, FE dispatch, head vblank LAST_DATA, AWAKEN, AUX HPD)
    ("_nv037641rm", 0x007A4DB0, 262, ()),
    ("_nv024677rm", 0x003B07C0, 919, (r"0x611ec0", r"0x611c30", r"0x611c34")),
    ("_nv023625rm", 0x00421C90, 1357, (r"0x612080", r"0x611848", r"0x611870", r"0x611874", r"0x610630", r"0x610664")),
    ("_nv041484rm", 0x002D1800, 163, (r"0x611ec0", r"0x611c00")),
    ("_nv041492rm", 0x002CED80, 50, (r"0x611d80", r"shr\s+\$1,%eax")),
    ("_nv026401rm", 0x009BBB90, 757, (r"0xdc60", r"0xdc68", r"0xe4e8", r"0x10000000")),
    # Key RM control handlers verified at instruction/offset level
    ("_nv025485rm", 0x0032F920, 866, (r"mov\s+0x4\(%rsi\),%edx", r"lea\s+-0x1\(%rdx\),%eax", r"test\s+%edx,%eax")),
    ("_nv025331rm", 0x00332650, 467, (r"cmpl\s+\$0xf,0x24\(%rsi\)", r"0x8\(%rbx\)", r"0xc\(%rbx\)", r"0x10\(%rbx\)", r"0x14\(%rbx\)", r"0x28\(%rbx\)", r"0x2c\(%rbx\)")),
    ("_nv025347rm", 0x00332830, 1811, (r"0x40000001", r"0x40000002", r"0x40000040", r"0x20000000")),
    ("_nv026062rm", 0x0032E970, 163, (r"0x4\(%rbx\)", r"0x8\(%rbx\)", r"0xc\(%rbx\)", r"0x10\(%rbx\)")),
    ("_nv047008rm", 0x00348470, 508, (r"\$0x14,0x8\(%rbp\)", r"0x4\(%rsi\)", r"0x8\(%rbx\)", r"0xc\(%rbx\)", r"0x10\(%rbx\)")),
    ("_nv021739rm", 0x004CB6F0, 194, (r"0x258\(%rdi\)",)),
    ("_nv021740rm", 0x004CB7C0, 125, (r"0x258\(%rdi\)",)),
)

# Exact .rodata/.rela.rodata RMCTRL_ENTRY records for all 31 controls handled in gv100_display.rs:
# (cmd_id, param_size_bytes, handler_symbol, handler_va, handler_size)
RM_CONTROL_TABLE: tuple[tuple[int, int, str, int, int], ...] = (
    (0x0073_0101, 0x002, "_nv025608rm", 0x0032ED30, 443),
    (0x0073_0102, 0x00C, "_nv025644rm", 0x0032EF00, 192),
    (0x0073_0103, 0x020, "_nv025622rm", 0x003042A0, 400),
    (0x0073_0104, 0x014, "_nv025650rm", 0x0032EFD0, 272),
    (0x0073_0107, 0x00C, "_nv025654rm", 0x0032F0F0, 194),
    (0x0073_0108, 0x010, "_nv025610rm", 0x0032F1C0, 230),
    (0x0073_010B, 0x014, "_nv025630rm", 0x0032F410, 179),
    (0x0073_010C, 0x010, "_nv025600rm", 0x0032F4D0, 294),
    (0x0073_0116, 0x00C, "_nv025640rm", 0x00304440, 127),
    (0x0073_011E, 0x008, "_nv025606rm", 0x0032F600, 108),
    (0x0073_0401, 0x010, "_nv025436rm", 0x0032F2B0, 336),
    (0x0073_0240, 0x00C, "_nv025511rm", 0x0032F680, 227),
    (0x0073_0245, 0x810, "_nv025485rm", 0x0032F920, 866),
    (0x0073_0250, 0x048, "_nv025483rm", 0x00330180, 595),
    (0x0073_0273, 0x00C, "_nv025538rm", 0x003303E0, 204),
    (0x0073_0287, 0x008, "_nv025477rm", 0x00331300, 221),
    (0x0073_028A, 0x014, "_nv025507rm", 0x00331DD0, 227),
    (0x0073_028B, 0x038, "_nv025526rm", 0x00331CD0, 243),
    (0x0073_0295, 0x014, "_nv025549rm", 0x003356F0, 630),
    (0x0073_02AD, 0x024, "_nv025513rm", 0x003313F0, 93),
    (0x0073_1140, 0x010, "_nv025279rm", 0x00331EC0, 1121),
    (0x0073_1152, 0x050, "_nv025237rm", 0x00330930, 2488),
    (0x0073_1341, 0x030, "_nv025331rm", 0x00332650, 467),
    (0x0073_1343, 0x01C, "_nv025347rm", 0x00332830, 1811),
    (0x0073_1362, 0x054, "_nv025343rm", 0x003340D0, 691),
    (0x0073_1369, 0x03C, "_nv025359rm", 0x00334830, 492),
    (0x0073_136C, 0x01C, "_nv025339rm", 0x00334EE0, 276),
    (0x5070_0457, 0x014, "_nv026062rm", 0x0032E970, 163),
    (0xC370_0104, 0x014, "_nv047008rm", 0x00348470, 508),
    (0x0002_0102, 0x004, "_nv021739rm", 0x004CB6F0, 194),
    (0x0002_0103, 0x004, "_nv021740rm", 0x004CB7C0, 125),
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


def load_rodata_and_relocs(binary: pathlib.Path) -> tuple[bytes, dict[int, str]]:
    sec = subprocess.check_output(["readelf", "-SW", str(binary)], text=True)
    rodata = b""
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
                rodata = f.read(size)
            break
    if not rodata:
        raise RuntimeError(".rodata section not found")

    relocs: dict[int, str] = {}
    r_out = subprocess.check_output(["readelf", "-Wr", str(binary)], text=True)
    in_rodata = False
    for line in r_out.splitlines():
        if line.startswith("Relocation section "):
            in_rodata = "'.rela.rodata'" in line
            continue
        if in_rodata:
            parts = line.split()
            if len(parts) >= 5 and re.match(r"^[0-9a-f]+$", parts[0]):
                relocs[int(parts[0], 16)] = parts[4]
    return rodata, relocs


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify Volta GV100 NvDisplay runtime REA derivation against stock R580.178.04 nv-kernel.o_binary."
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
            print(
                json.dumps(
                    {
                        "status": "skipped",
                        "reason": msg,
                        "runtime_symbols_defined": len(CORE_RUNTIME_SYMBOLS),
                        "rm_controls_defined": len(RM_CONTROL_TABLE),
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
    size = binary.stat().st_size
    digest = sha256_file(binary)
    if size != EXPECTED_SIZE:
        failures.append(f"size mismatch: got {size}, expected {EXPECTED_SIZE}")
    if digest != EXPECTED_SHA256:
        failures.append(f"sha256 mismatch: got {digest}, expected {EXPECTED_SHA256}")

    syms = load_elf_symbols(binary)
    unique_syms: set[str] = set()
    checked_patterns = 0

    for name, exp_va, exp_sz, patterns in CORE_RUNTIME_SYMBOLS:
        unique_syms.add(name)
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

    rodata, relocs = load_rodata_and_relocs(binary)
    checked_controls = 0
    for cmd, exp_param_sz, exp_sym, exp_va, exp_sz in RM_CONTROL_TABLE:
        unique_syms.add(exp_sym)
        got = syms.get(exp_sym)
        if got != (exp_va, exp_sz):
            failures.append(
                f"RM control 0x{cmd:08x} handler {exp_sym}: got {got}, expected (0x{exp_va:08x}, {exp_sz})"
            )
            continue
        pat = struct.pack("<II", cmd, exp_param_sz)
        pos = 0
        matched = False
        while True:
            idx = rodata.find(pat, pos)
            if idx == -1:
                break
            if relocs.get(idx - 16) == exp_sym:
                matched = True
                break
            pos = idx + 4
        if not matched:
            failures.append(
                f".rodata RMCTRL_ENTRY missing (cmd=0x{cmd:08x}, paramSize=0x{exp_param_sz:x}, handler={exp_sym})"
            )
        else:
            checked_controls += 1

    summary = {
        "status": "passed" if not failures else "failed",
        "evidence": "[D] static disassembly and .rodata/.rela.rodata of nv-kernel.o_binary only",
        "binary": str(binary),
        "size": size,
        "sha256": digest,
        "unique_symbols_verified": len(unique_syms),
        "core_runtime_symbols_verified": len(CORE_RUNTIME_SYMBOLS),
        "rm_controls_verified": checked_controls,
        "disassembly_patterns_verified": checked_patterns,
        "failures": failures,
    }
    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"{summary['status'].upper()}: {summary['unique_symbols_verified']} unique symbols, "
            f"{summary['rm_controls_verified']}/{len(RM_CONTROL_TABLE)} RMCTRL_ENTRY records, "
            f"{summary['disassembly_patterns_verified']} disassembly checks against "
            f"{binary.name} ({digest[:16]}...)"
        )
        for f in failures:
            print(f"  FAIL: {f}", file=sys.stderr)
    return 0 if not failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
