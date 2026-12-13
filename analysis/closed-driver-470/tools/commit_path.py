#!/usr/bin/env python3
"""Extract the 470 Kepler commit path's direct and indirect calls.

The module is a relocatable ELF, so every call has a relocation.  A call
through a function pointer is still represented as a relocation to an
x86-64 indirect thunk (`__x86_indirect_thunk_rax`, `..._rcx`, or `..._r10`),
not to the function stored in the table.  A relocation-only call graph
therefore cannot answer whether a HAL body reaches the register dispatcher:
it stops at the thunk.

This script prints both sides of that distinction for
`fifoCommitEngineContext_GK104`:

  * the direct call targets, from the relocation table;
  * every indirect call site, the register used by its thunk, and the
    displacement of the function-pointer load immediately before it;
  * the bodies installed at those displacements by the constructors relevant
    to the FIFO HAL.

An offset alone is not a global function identity.  The commit path calls
through more than one object, so the same displacement can denote different
bodies in different objects.  The constructor table is printed to make that
distinction explicit rather than guessing a target.

Usage:
    commit_path.py <nvidia.ko> [--out evidence/Kepler470CommitPath.txt]
"""

import argparse
import bisect
import collections
import pathlib
import re
import struct
import subprocess
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from find_kepler_hal_bodies import Elf  # noqa: E402

TARGET = "_nv020303rm"
THUNK_RE = re.compile(r"__x86_indirect_thunk_(r(?:ax|cx|10))")
LOAD_RE = re.compile(
    r"mov\s+0x([0-9a-f]+)\(%r([a-z0-9]+)\),%(r(?:ax|cx|10))")

# The constructors whose stores are relevant to the slots the commit path
# calls.  `_nv036857rm` is the common map; `_nv003106rm` and `_nv003107rm`
# fill the core FIFO slots; `_nv003085rm` is the bus installer; and
# `_nv003105rm` continues the per-chip layout.
CONSTRUCTORS = (
    "_nv036857rm",
    "_nv003106rm",
    "_nv003107rm",
    "_nv003085rm",
    "_nv003105rm",
)


def disassemble(module, symbol):
    result = subprocess.run(
        ["objdump", "-dr", f"--disassemble={symbol}", str(module)],
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout.splitlines()


def direct_calls(elf, symbol):
    """Direct call relocations inside `symbol`, with target names."""
    entry = next(item for item in elf.symbols if item[0] == symbol)
    _, _, _, start, size = entry
    funcs = elf.functions()
    starts = [item[0] for item in funcs]
    text_index = elf.by_name[".text"]
    text_offset = elf.section(".text")[4]
    calls = collections.Counter()
    for target, entries in elf.relocations().items():
        if target != text_index:
            continue
        for offset, (rtype, sym_index, _addend) in entries.items():
            if not start <= offset < start + size:
                continue
            if sym_index >= len(elf.symbols):
                continue
            name, stype, _sshndx, _value, _size = elf.symbols[sym_index]
            # Local functions have STT_FUNC (2); the compiler's x86-64
            # indirect thunks are undefined symbols (STT_NOTYPE, 0), but
            # their relocations are still the call's relocation.
            if stype not in (0, 2) or not name:
                continue
            # Keep the call site's owning function as a sanity check even
            # though the symbol's byte range already establishes it.
            index = bisect.bisect_right(starts, offset) - 1
            if index < 0:
                continue
            owner = funcs[index][2]
            if owner != symbol:
                continue
            calls[name] += 1
    return calls


def indirect_calls(lines):
    """Indirect call sites and the function-pointer load before each."""
    out = []
    for index, line in enumerate(lines):
        thunk = THUNK_RE.search(line)
        if thunk is None:
            continue
        register = thunk.group(1)
        load = None
        # The load feeding the thunk is normally the immediately preceding
        # memory load into that register.  Keep a small window because the
        # compiler may spill unrelated values between the load and call.
        for previous in range(index - 1, max(-1, index - 9), -1):
            match = LOAD_RE.search(lines[previous])
            if match and match.group(3) == register:
                load = (int(match.group(1), 16), match.group(2),
                        lines[previous].strip())
                break
        site = line.strip().split(":", 1)[0]
        out.append((site, register, load))
    return out


def stores_by_constructor(elf):
    """(constructor, slot) -> body, from function-pointer stores."""
    funcs = elf.functions()
    starts = [item[0] for item in funcs]
    text_index = elf.by_name[".text"]
    text_offset = elf.section(".text")[4]
    out = collections.defaultdict(set)
    for target, entries in elf.relocations().items():
        if target != text_index:
            continue
        for offset, (rtype, sym_index, _addend) in entries.items():
            if rtype not in (10, 11) or sym_index >= len(elf.symbols):
                continue
            window = elf.data[text_offset + offset - 7:text_offset + offset]
            # REX.W C7 /0 r/m64, imm32.  REX 0x48 covers the low
            # registers and REX.B (0x49) covers r8..r15.  The common
            # per-chip constructor stores through r8, so accepting only
            # 0x48 would silently omit its conditional slots.
            if len(window) != 7 or window[0] not in (0x48, 0x49) or window[1] != 0xc7:
                continue
            if (window[2] & 0xc0) != 0x80 or (window[2] & 0x07) == 0x04:
                continue
            displacement = struct.unpack_from("<i", window, 3)[0]
            index = bisect.bisect_right(starts, offset) - 1
            if index < 0:
                continue
            start, size, owner = funcs[index]
            if not start <= offset < start + size:
                continue
            name, stype, sshndx, value, _size = elf.symbols[sym_index]
            body = name if stype == 2 and name else None
            if body is None and 0 <= sshndx < len(elf.sections):
                # A section-relative relocation has no function symbol.
                # Resolve its addend to the containing text function.
                candidate = elf.sections[sshndx][1][3] + _addend
                index = bisect.bisect_right(starts, candidate) - 1
                if index >= 0:
                    start, size, function = funcs[index]
                    if start <= candidate < start + size:
                        body = function
            if body is not None:
                out[(owner, displacement)].add(body)
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("module", help="the built 470 nvidia.ko")
    parser.add_argument("--out", default="evidence/Kepler470CommitPath.txt")
    args = parser.parse_args(argv)

    elf = Elf(args.module)
    entry = next(item for item in elf.symbols if item[0] == TARGET)
    _, _, _, start, size = entry
    lines = disassemble(args.module, TARGET)
    direct = direct_calls(elf, TARGET)
    indirect = indirect_calls(lines)
    stores = stores_by_constructor(elf)

    slots = sorted({load[0] for _, _, load in indirect if load is not None})
    thunks = sum(count for name, count in direct.items()
                 if name.startswith("__x86_indirect_thunk_"))
    direct_names = [name for name in direct
                    if not name.startswith("__x86_indirect_thunk_")]

    out = []
    out.append("The 470's Kepler engine-context commit path")
    out.append("")
    out.append(f"module: {args.module}")
    out.append(f"  target: {TARGET} @ 0x{start:x}, {size} bytes")
    out.append("")
    out.append("=== 1. direct calls ===")
    out.append(f"  direct relocation targets: {len(direct_names)}")
    out.append(f"  indirect-thunk relocation targets: {thunks}")
    out.append("  direct calls:")
    for name, count in sorted(direct.items()):
        if name.startswith("__x86_indirect_thunk_"):
            continue
        out.append(f"    {name:20s} x{count}")
    out.append("")
    out.append("=== 2. indirect calls through function pointers ===")
    out.append("  The target register is loaded from the listed displacement")
    out.append("  immediately before the indirect-thunk call.")
    for site, register, load in indirect:
        if load is None:
            out.append(f"    {site}: thunk {register}, preceding load not recovered")
            continue
        displacement, base, instruction = load
        out.append(f"    {site}: slot +0x{displacement:03x} "
                   f"base %{base}, thunk {register}")
    out.append("")
    out.append("  distinct function-pointer displacements called by this body:")
    out.append("    " + " ".join(f"0x{slot:03x}" for slot in slots))
    out.append("")
    out.append("=== 3. relevant constructor stores at those displacements ===")
    out.append("  constructor         slot    body")
    for constructor in CONSTRUCTORS:
        for slot in slots:
            for body in sorted(stores.get((constructor, slot), ())):
                out.append(f"  {constructor:20s} 0x{slot:03x}  {body}")
    out.append("")
    out.append("=== 4. the Kepler branch at slot 0xd40 ===")
    out.append("  REA resolves the constructor branches as follows:")
    out.append("")
    out.append("    group A: chip-info +0x10 has bit 5 clear and its low five")
    out.append("            bits select 0x1ffb8000.  The bus constructor")
    out.append("            _nv003085rm installs the named GK104 body")
    out.append("            _nv013792rm (busCreateFbSegment_GK104) at slot")
    out.append("            0x438 in this branch.")
    out.append("    group A: the same branch in _nv003105rm installs")
    out.append("            _nv020876rm at slot 0xd40.")
    out.append("")
    out.append("  _nv020876rm is a stub: it returns zero and performs no MMIO.")
    out.append("  The non-stub variant _nv020875rm belongs to the other")
    out.append("  constructor branch.  Therefore Kepler's slot-0xd40 call in")
    out.append("  the commit path does not issue the newer RAMIN target update.")
    out.append("  That rules out one candidate sequence, but does not identify")
    out.append("  the path Kepler uses instead.")
    out.append("")
    out.append("=== 5. what this establishes ===")
    out.append("  The relocation-only call graph cannot resolve the indirect")
    out.append("  calls: their relocations name an x86-64 thunk, not the HAL")
    out.append("  body.  Therefore the absence of _nv035988rm from the direct")
    out.append("  graph does not establish that the path performs no MMIO.")
    out.append("")
    out.append("  The displacement list is not a global slot-to-body map.  The")
    out.append("  commit path calls through more than one object, and the same")
    out.append("  displacement denotes different bodies in different objects.")
    out.append("  Resolving an indirect call requires the base object's identity")
    out.append("  and the constructor that filled that object's table.")
    out.append("")
    out.append("  What is established so far: this body is a software/RM-control")
    out.append("  orchestration path.  Its resolved HAL helpers select engine")
    out.append("  state and map RM control identifiers to descriptor offsets;")
    out.append("  Kepler's slot 0xd40 is the no-op variant; and the exact MMIO")
    out.append("  sequence and its owning object remain unresolved.")
    out.append("")

    destination = pathlib.Path(args.out)
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text("\n".join(out) + "\n")
    print(f"wrote {destination}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
