#!/usr/bin/env python3
"""Verify stock 580.178.04 nv-kernel.o_binary REA citations for GV100 PMU RM_PMU_UNIT_FAN."""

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

# Canonical 580.178.04 .text (shndx=1) symbols: name -> (offset, size).
EXPECTED_TEXT_SYMBOLS: dict[str, tuple[int, int]] = {
    "_nv013281rm": (0x0045D7C0, 0x00AA),  # fanPmuRpcLoad
    "_nv027073rm": (0x0045D920, 0x0344),  # fanPmuPrereqLoad
    "_nv027074rm": (0x0045DC70, 0x0825),  # fanPmuPrereqUnload
    "_nv027043rm": (0x00462AB0, 0x0BA2),  # fanCoolersStateInit
    "_nv013262rm": (0x00462940, 0x0079),  # fanCoolerGrpPmuHdrDataInit
    "_nv027030rm": (0x00464A30, 0x013B),  # fanCoolerSanityCheck_ACTIVE
    "_nv027031rm": (0x004652E0, 0x027C),  # fanCoolerSanityCheck_ACTIVE_PWM
    "_nv013272rm": (0x00466470, 0x01EA),  # fanCoolerSanityCheck_ACTIVE_PWM_TACH_CORR
    "_nv027035rm": (0x004656E0, 0x0251),  # fanCoolerStateInit_ACTIVE_PWM
    "_nv027017rm": (0x00464F70, 0x00C4),  # fanCoolerPmuDataInit_ACTIVE
    "_nv027018rm": (0x00465EC0, 0x0150),  # fanCoolerPmuDataInit_ACTIVE_PWM
    "_nv013266rm": (0x00466920, 0x01CD),  # fanCoolerPmuDataInit_ACTIVE_PWM_TACH_CORR
    "_nv027079rm": (0x00467830, 0x087A),  # fanPoliciesStateInit
    "_nv013292rm": (0x00467420, 0x00A3),  # fanPolicyGrpPmuHdrDataInit
    "_nv027115rm": (0x004689D0, 0x011A),  # fanPolicySanityCheck_SUPER
    "_nv013306rm": (0x0046A6B0, 0x018A),  # fanPolicySanityCheck_IIR_TJ_FIXED_DUAL_SLOPE_PWM wrapper
    "_nv027113rm": (0x00469B50, 0x02C2),  # fanPolicySanityCheck_IIR_TJ_FIXED_DUAL_SLOPE_PWM core
    "_nv027092rm": (0x00467600, 0x0094),  # fanPolicyPmuDataInit_BASE
    "_nv027093rm": (0x00468AF0, 0x00D2),  # fanPolicyPmuDataInit_SUPER
    "_nv013296rm": (0x0046AC50, 0x00FD),  # fanPolicyPmuDataInit_IIR_TJ_FIXED_DUAL_SLOPE_PWM wrapper
    "_nv027098rm": (0x00469ED0, 0x023E),  # fanPolicyPmuDataInit_IIR_TJ_FIXED_DUAL_SLOPE_PWM core
    "_nv017931rm": (0x00942860, 0x0036),  # boardObjGrpPmuInitHandle
    "_nv018080rm": (0x00940320, 0x0082),  # boardObjPmuDataInit_SUPER
    "_nv051580rm": (0x0094D800, 0x0083),  # pmgrMapGpioFunctionToPwmSource
    "_nv051644rm": (0x0094D890, 0x00D8),  # pmgrPwmGetParameters
    "_nv051645rm": (0x0094D970, 0x0080),  # pmgrPwmGetRawPeriod
    "_nv051343rm": (0x0092AB10, 0x00A2),  # sciPwmGetParameters_GV100
    "_nv013029rm": (0x002B40F0, 0x04E7),  # VBIOS Fan Cooler Table 1.0 parser (cross-ref #1271)
    "_nv013030rm": (0x002B45E0, 0x051F),  # VBIOS Fan Policy Table 1.0 parser (cross-ref #1271)
    "_nv027163rm": (0x0046DDB0, 0x00F7),  # OBJFAN state init gate (cross-ref #1271)
    "_nv051586rm": (0x0096DAA0, 0x0153),  # GV100 GPIO outHwEnum -> PWM source / SCI_FAN pin 16
    "_nv059084rm": (0x00A8A610, 0x001C),  # NV_THERM_MAXFAN_STATUS (0x204b0) read
}

# Exact objdump -d -r --no-show-raw-insn substring invariants per symbol.
EXPECTED_DISASM_PATTERNS: dict[str, list[str]] = {
    "_nv013281rm": [
        "mov    %bl,0x10(%rbp)",
        "mov    $0x1200,%eax",
        "mov    $0x14,%ecx",
        "xor    %r9d,%r9d",
        "movb   $0x1,0x2(%rbp)",
        "_nv052461rm-0x4",
    ],
    "_nv027073rm": [
        "cmpb   $0x0,0xbe0(%rbx)",
        "cmpb   $0x0,0x1138(%rbx)",
        "mov    $0x1,%esi",
        ".text+0x45d7bc",
    ],
    "_nv027074rm": [
        "xor    %esi,%esi",
        ".text+0x45d7bc",
        "cmpb   $0x0,0xbe0(%rbx)",
        "cmpb   $0x0,0x1138(%rbx)",
    ],
    "_nv027043rm": [
        "mov    $0x10,%ecx",
        "movb   $0x12,0xa0(%r12)",
        "mov    $0x50,%r8d",
        "mov    $0xa10,%r9d",
        "movb   $0x16,0x3(%rax)",
        "push   $0x10650",
        "_nv017931rm-0x4",
    ],
    "_nv013262rm": [
        "_nv017934rm-0x4",
        "mov    %al,0xc(%rbx)",
    ],
    "_nv027030rm": [
        "cmp    %edx,%ecx",
        "cmpb   $0x0,0x90(%rbx)",
        "cmpb   $0x0,0x84(%rbx)",
        "mov    $0x40,%eax",
    ],
    "_nv027031rm": [
        "_nv027030rm-0x4",
        "cmp    $0x10000,%eax",
        "cmpw   $0x1000,0xa0(%rbx)",
        "cmpw   $0x0,0xa2(%rbx)",
        "mov    $0x3c08,%edx",
        "bt     %rax,%rdx",
    ],
    "_nv013272rm": [
        "_nv027031rm-0x4",
        "cmpb   $0x0,0x90(%rbx)",
        "mov    0xc8(%rbx),%eax",
        "mov    0xcc(%rbx),%r12d",
    ],
    "_nv027035rm": [
        "_nv027034rm-0x4",
        "_nv051580rm-0x4",
        "_nv030016rm-0x4",
        "_nv051645rm-0x4",
    ],
    "_nv027017rm": [
        "_nv018080rm-0x4",
        "mov    %dl,0x6(%rbx)",
        "mov    %dl,0x7(%rbx)",
        "mov    %dl,0x8(%rbx)",
        "mov    %edx,0xc(%rbx)",
        "mov    %edx,0x10(%rbx)",
    ],
    "_nv027018rm": [
        "_nv027017rm-0x4",
        "mov    %edx,0x14(%rbx)",
        "mov    %edx,0x18(%rbx)",
        "mov    %edx,0x1c(%rbx)",
        "mov    %edx,0x20(%rbx)",
        "mov    %edx,0x24(%rbx)",
        "imul   $0xf4240,%rdx,%rdx",
        "shr    $0xa,%rdx",
        "mov    %edx,0x28(%rbx)",
        "mov    %edx,0x2c(%rbx)",
        "mov    %edx,0x30(%rbx)",
        "mov    %dl,0x34(%rbx)",
        "mov    %dl,0x35(%rbx)",
    ],
    "_nv013266rm": [
        "_nv027018rm-0x4",
        "mov    %edx,0x38(%rbx)",
        "mov    %edx,0x3c(%rbx)",
        "mov    %dl,0x40(%rbx)",
        "mov    %edx,0x44(%rbx)",
    ],
    "_nv027079rm": [
        "mov    $0x10,%ecx",
        "mov    $0x70,%r8d",
        "movb   $0x12,0xa0(%r13)",
        "mov    $0xe10,%r9d",
        "movb   $0x17,0x3(%rax)",
        "push   $0x11060",
        "_nv017931rm-0x4",
    ],
    "_nv013292rm": [
        "_nv017934rm-0x4",
        "mov    %al,0xc(%rbx)",
    ],
    "_nv027115rm": [
        "cmp    $0xff,%sil",
        "cmpw   $0x0,0x82(%rbx)",
        "mov    $0x40,%r13d",
    ],
    "_nv013306rm": [
        "_nv027115rm-0x4",
        "_nv027113rm-0x4",
    ],
    "_nv027113rm": [
        "cmp    %edx,0xc(%rax)",
        "cmpb   $0x0,0x18(%rax)",
        "cmpb   $0x0,0x19(%rax)",
        "cmp    %ecx,%edx",
        "cmpb   $0x0,0x48(%rax)",
        "cmpb   $0xff,0x62(%rax)",
        "cmpw   $0x0,0x60(%rax)",
        "cmpb   $0x0,0x49(%rax)",
    ],
    "_nv027092rm": [
        "_nv018080rm-0x4",
        "mov    %dl,0x5(%rbx)",
    ],
    "_nv027093rm": [
        "_nv027092rm-0x4",
        "mov    %al,0x6(%rbx)",
        "mov    %ax,0x8(%rbx)",
    ],
    "_nv013296rm": [
        "_nv027093rm-0x4",
        "lea    0xc(%rbx),%rcx",
        "_nv027098rm-0x4",
    ],
    "_nv027098rm": [
        "mov    %al,0x1(%rbx)",
        "mov    %eax,0x4(%rbx)",
        "mov    %eax,0x14(%rbx)",
        "mov    %eax,0x18(%rbx)",
        "mov    %eax,0x1c(%rbx)",
        "shl    $0x8,%eax",
        "sar    $1,%edx",
        "idiv   %r8d",
        "shl    $0x10,%eax",
        "mov    %al,0x38(%rbx)",
        "mov    %al,0x39(%rbx)",
        "imul   $0xf4240,%rax,%rax",
        "shr    $0xa,%rax",
        "mov    %eax,0x50(%rbx)",
        "mov    %al,0x54(%rbx)",
    ],
    "_nv017931rm": [
        "movb   $0x0,(%rdx)",
        "cmovb  %ecx,%r8d",
        "mov    %r9d,0x8(%rdx)",
        "mov    %r8w,0x2(%rdx)",
        "mov    %ecx,0x4(%rdx)",
        "mov    %al,0xa2(%rsi)",
    ],
    "_nv018080rm": [
        "movzbl (%rsi),%eax",
        "mov    %al,(%rdx)",
    ],
    "_nv051645rm": [
        "_nv051644rm-0x4",
        "imul   $0x3e8,0xc(%rbp),%eax",
        "div    %r12d",
    ],
    "_nv051343rm": [
        "cmp    $0xa,%edx",
        "movl   $0x1fff,(%rcx)",
    ],
    "_nv059084rm": [
        "0x204b0",
    ],
}


def find_binary(explicit: str | None) -> Path | None:
    if explicit:
        p = Path(explicit)
        return p if p.is_file() else None
    env_bin = os.environ.get("NV_KERNEL_O_BINARY")
    if env_bin:
        p = Path(env_bin)
        if p.is_file():
            return p
    root = Path(__file__).resolve().parents[2]
    candidates = [
        root / "target" / "stock-580.178.04" / "nv-kernel.o_binary",
        Path("/fast-data/src/nvdriver/target/stock-580.178.04/nv-kernel.o_binary"),
    ]
    analysis_root = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if analysis_root:
        candidates.append(Path(analysis_root) / "nv-kernel.o_binary")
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

    by_name = parse_symbols(binary)

    # 1. Verify every cited .text symbol exists at exact offset and size.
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

    # 2. Verify disassembly immediates for every derived PMU fan RPC, super-surface, and sanity check.
    total_patterns = 0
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
            total_patterns += 1

    print(
        f"PASS: verified {binary.name} ({size} bytes, sha256={digest[:16]}...): "
        f"{len(EXPECTED_TEXT_SYMBOLS)} .text symbols, {len(EXPECTED_DISASM_PATTERNS)} functions "
        f"({total_patterns} disassembly assertions)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
