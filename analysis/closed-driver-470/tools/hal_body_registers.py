#!/usr/bin/env python3
"""The MMIO registers a 470 per-chip HAL body touches.

The repository implements the pre-GSP HAL at the *hardware* level -- the
register sequences -- so the port's unit of work is the register sequence, not
the resource manager's HAL call.  This script therefore reports, for a named
per-chip HAL body, the MMIO registers it reads and writes and the values it
writes, taken from the module's own instruction stream.

The module is disassembled with objdump; the memory operands are read from its
output, so the result is the disassembly's, not a guess.

Usage:
    hal_body_registers.py <nvidia.ko> <body> [<body> ...]
                          [--out evidence/Kepler470SchedulerRegisters.txt]
"""

import argparse
import collections
import pathlib
import re
import subprocess
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from find_kepler_hal_bodies import Elf  # noqa: E402

# A memory operand with a 32-bit displacement: `0x1234(%reg)`.
OPERAND = re.compile(r"(0x[0-9a-f]+)\(%(\w+)\)")
# An instruction and its operands.
INSTRUCTION = re.compile(r"^\s*([0-9a-f]+):\s+(?:[0-9a-f]{2} )+\s*(\S+)\s*(.*)$")
# An immediate source: `mov %reg, $0x1234`.
IMMEDIATE = re.compile(r"^mov\w*\s+%\w+,\$?(0x[0-9a-f]+)$")


def body_range(elf, name):
    for sname, stype, shndx, value, size in elf.symbols:
        if sname == name:
            return value, size
    return None, None


def disassemble(module, start, size):
    result = subprocess.run(
        ["objdump", "-d", "--start-address", hex(start),
         "--stop-address", hex(start + size), str(module)],
        capture_output=True, text=True, check=True)
    return result.stdout.splitlines()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("module", help="the built 470 nvidia.ko")
    parser.add_argument("bodies", nargs="+", help="the HAL body functions")
    parser.add_argument("--out", default=None)
    args = parser.parse_args(argv)

    elf = Elf(args.module)
    out = []
    out.append("The MMIO registers the 470's Kepler scheduler bodies touch")
    out.append("")
    out.append(f"module: {args.module}")
    out.append(f"  size:   {len(elf.data)}")
    out.append("")
    out.append("  The repository implements the pre-GSP HAL at the hardware level,")
    out.append("  so the port's unit of work is the register sequence, and these")
    out.append("  are the bodies that carry Kepler's scheduler operations.")
    out.append("")
    out.append("  What this establishes, and what it does not:")
    out.append("")
    out.append("  * It establishes which memory the body touches and how often, and")
    out.append("    which values it writes.")
    out.append("  * It does **not** establish which of those accesses are MMIO.  The")
    out.append("    470 reaches the device's registers through a generic helper")
    out.append("    that takes the register offset as an argument -- a function")
    out.append("    that reads 0x100c80 (PRI_FIFO_SPACE) passes it as")
    out.append("    `mov $0x100c80,%ecx` -- so the offsets are in the callees, and")
    out.append("    the small displacements here are the per-GPU block, not")
    out.append("    registers.  Separating them needs the callee decomposition,")
    out.append("    which is the next step and is not done here.")
    out.append("")

    for name in args.bodies:
        start, size = body_range(elf, name)
        if start is None:
            out.append(f"=== {name}: not found ===")
            out.append("")
            continue
        lines = disassemble(args.module, start, size)
        writes = collections.Counter()
        reads = collections.Counter()
        values = collections.defaultdict(collections.Counter)
        for line in lines:
            match = INSTRUCTION.match(line)
            if not match:
                continue
            address, mnemonic, operands = match.groups()
            targets = OPERAND.findall(operands)
            if not targets:
                continue
            displacement, base = targets[0]
            key = (base, displacement)
            if mnemonic.startswith("mov") and operands.startswith(displacement):
                writes[key] += 1
                value = IMMEDIATE.match(operands)
                if value:
                    values[key][value.group(1)] += 1
            else:
                reads[key] += 1
        out.append(f"=== {name} @ 0x{start:x}, {size} bytes ===")
        out.append("  memory accesses, by base register and displacement:")
        for base, displacement in sorted(set(writes) | set(reads)):
            w = writes.get((base, displacement), 0)
            r = reads.get((base, displacement), 0)
            written = ""
            if values.get((base, displacement)):
                written = "  writes " + ", ".join(
                    f"{value} x{count}"
                    for value, count in values[(base, displacement)].most_common())
            out.append(f"    {base:8s}+{displacement:10s} writes={w} reads={r}{written}")
        out.append("")

    text = "\n".join(out) + "\n"
    if args.out:
        destination = pathlib.Path(args.out)
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(text)
        print(f"wrote {destination}")
    else:
        print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
