#!/usr/bin/env python3
"""Independent verification of the THERM/CLK REA findings (580.178.04).

Every check re-derives a published claim straight from the closed
`nv-kernel.o_binary` with binutils (`readelf`, `objdump`) and from the PMU
ucode listing. It deliberately does not reuse the inventory parser that
produced `group-class-map.txt`, so a bug there cannot hide here.

Checks:

  G1  class-0x25 constructor registers the primary group with
      `(slots 0x20, entry 0x10, size 0x220, surface 0x3c8c0)`
  G2  ... and the copy-out group with `(0x10, 0x20, 0x410, 0x41d20)`
  G3  `_nv017931rm` stores `max(arg4, arg5)` as the slot count and writes
      only the 0x10-byte descriptor (no per-slot entries)
  G4  the primary pointer map is `base + 0x20 + i*0x10`
  G5  the copy-out pointer map is `base + 0x10 + i*0x20`
  G6  the primary filler writes `entry[8] = obj[0x7730]`
  G7  the copy-out filler is gated on `dev->0x2120` / `[+0x97b]` and writes
      `entry[0xc] = obj[0x7730]`, `entry[0x10] = obj[0x7734]`
  G8  `obj[0x7730]` is VBIOS table `0x12`; the class byte is `0x25` and the
      unit byte is `0x14`
  G9  the geometry sums are exact (`0x20 + 0x20*0x10 = 0x220`,
      `0x10 + 0x20*0x20 = 0x410`)
  C1  CLK class 5 is `0x20220`: `_nv020035rm` (0x10110) is unreferenced and
      `_nv020041rm` (0x20220) is called from all three config branches
  C2  the CLK func-0xa builders hard-code domain byte 5 and 6
  U1  every THERM/CLK primary surface appears once in the PMU ucode at the
      documented PC

Run: python3 tools/test_rea_findings.py [--quiet]
Exit status is non-zero if any check fails; missing ucode is a SKIP, not a
failure (the driver binary alone covers G1-G9/C1-C2).
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
from _binary_path import resolve_580_binary  # noqa: E402

SYMBOL_RE = re.compile(
    r"^\s*\d+:\s+([0-9a-f]+)\s+(\d+)\s+FUNC\s+\S+\s+\S+\s+\d+\s+(\S+)\s*$")
INSN_RE = re.compile(r"^\s*([0-9a-f]+):\t(.*?)\s*$")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")

UCODE_SITES = [
    (0x3C8C0, 0x9454), (0x3C4B0, 0x8EAA), (0x394B0, 0x8F7F), (0x3CAE0, 0x90A4),
    (0x79D30, 0x26B9B), (0x7F3F0, 0x26C71), (0x79500, 0x26AE7), (0x7EBC0, 0x26A58),
    (0x8A370, 0x26D3A), (0x7CFA0, 0x26DF1),
]


class Elf:
    def __init__(self, path: Path):
        self.path = path
        self.symbols = self._symbols()

    def _symbols(self) -> dict[str, tuple[int, int]]:
        out = subprocess.run(["readelf", "-sW", str(self.path)],
                             capture_output=True, text=True, check=True).stdout
        table = {}
        for line in out.splitlines():
            m = SYMBOL_RE.match(line)
            if m:
                table[m.group(3)] = (int(m.group(1), 16), int(m.group(2)))
        return table

    def function(self, name: str) -> tuple[int, int]:
        if name not in self.symbols:
            raise SystemExit(f"symbol not found: {name}")
        return self.symbols[name]

    def disasm(self, name: str) -> list[tuple[int, str, list[str]]]:
        start, size = self.function(name)
        out = subprocess.run(
            ["objdump", "-dr", "--no-show-raw-insn", "-Mintel",
             f"--start-address={start}", f"--stop-address={start + size}",
             str(self.path)],
            capture_output=True, text=True, check=True).stdout
        insns: list[tuple[int, str, list[str]]] = []
        for line in out.splitlines():
            m = INSN_RE.match(line)
            if m:
                insns.append((int(m.group(1), 16), m.group(2), []))
            elif "R_X86_64_" in line and insns:
                insns[-1][2].append(line.strip())
        return insns

    def relocations(self) -> list[tuple[str, str]]:
        out = subprocess.run(["readelf", "-rW", str(self.path)],
                             capture_output=True, text=True, check=True).stdout
        rows = []
        pattern = re.compile(r"R_X86_64_\S+\s+[0-9a-f]+\s+(\S+)")
        for line in out.splitlines():
            if "R_X86_64_" not in line:
                continue
            m = pattern.search(line)
            if m:
                rows.append((line.split()[2], m.group(1)))
        return rows


def has(insns, pattern: str) -> bool:
    return any(re.search(pattern, text) for _, text, _ in insns)


def count_reloc(rows, symbol: str) -> int:
    return sum(1 for _, target in rows if target == symbol)


CHECKS: list[tuple[str, bool, str]] = []


def check(name: str, ok: bool, detail: str) -> None:
    CHECKS.append((name, ok, detail))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--quiet", action="store_true")
    args = parser.parse_args()

    binary = resolve_580_binary(verify=True)
    elf = Elf(binary)
    ctor = elf.disasm("_nv059442rm")
    reg = elf.disasm("_nv017931rm")
    prim_map = elf.disasm("_nv016244rm")
    copy_map = elf.disasm("_nv016245rm")
    prim_fill = elf.disasm("_nv016250rm")
    copy_fill = elf.disasm("_nv016243rm")
    relocs = elf.relocations()

    # G1/G2: constructor arguments at the two _nv017931rm calls.
    registrations = []
    for idx, (addr, text, rel) in enumerate(ctor):
        if any("_nv017931rm" in r for r in rel):
            window = ctor[max(0, idx - 12):idx]
            imm = {}
            for _, t, _ in window:
                m = re.search(r"mov\s+(r9d|r8d|ecx),(0x[0-9a-f]+)", t)
                if m:
                    imm[m.group(1)] = int(m.group(2), 16)
                m = re.search(r"push\s+(0x[0-9a-f]+)", t)
                if m:
                    imm.setdefault("push", []).append(int(m.group(1), 16))
                m = re.search(r"lea\s+rdx,\[(r14\+0x[0-9a-f]+)\]", t)
                if m:
                    imm["desc"] = m.group(1)
            registrations.append(imm)

    ok = (len(registrations) == 2
          and registrations[0].get("ecx") == 0x20
          and registrations[0].get("r8d") == 0x10
          and registrations[0].get("r9d") == 0x220
          and registrations[0].get("desc") == "r14+0xa8"
          and 0x3C8C0 in registrations[0].get("push", [])
          and 0 in registrations[0].get("push", []))
    check("G1 primary group args", ok,
          f"arg4=0x{registrations[0].get('ecx', 0):x} arg5=0x{registrations[0].get('r8d', 0):x} "
          f"size=0x{registrations[0].get('r9d', 0):x} desc={registrations[0].get('desc')} "
          f"pushes={[hex(p) for p in registrations[0].get('push', [])]}" if registrations else "no registrations")

    ok = (len(registrations) == 2
          and registrations[1].get("ecx") == 0x10
          and registrations[1].get("r8d") == 0x20
          and registrations[1].get("r9d") == 0x410
          and registrations[1].get("desc") == "r14+0xc0"
          and 0x41D20 in registrations[1].get("push", []))
    check("G2 copy-out group args", ok,
          f"arg4=0x{registrations[1].get('ecx', 0):x} arg5=0x{registrations[1].get('r8d', 0):x} "
          f"size=0x{registrations[1].get('r9d', 0):x} desc={registrations[1].get('desc')} "
          f"pushes={[hex(p) for p in registrations[1].get('push', [])]}" if len(registrations) > 1 else "missing second registration")

    # G3: descriptor layout and max() of the two slot arguments.
    stores = set()
    for _, text, _ in reg:
        m = re.search(r"mov\s+(?:BYTE|WORD|DWORD|QWORD) PTR \[rdx(?:\+(0x[0-9a-f]+))?\],", text)
        if m:
            stores.add(int(m.group(1), 16) if m.group(1) else 0)
    ok = (has(reg, r"cmp\s+r8w,cx") and has(reg, r"cmovb\s+r8d,ecx")
          and has(reg, r"mov\s+WORD PTR \[rdx\+0x2\],r8w")
          and has(reg, r"mov\s+DWORD PTR \[rdx\+0x4\],ecx")
          and has(reg, r"mov\s+DWORD PTR \[rdx\+0x8\],r9d")
          and has(reg, r"mov\s+BYTE PTR \[rdx\],0x0")
          and stores == {0, 2, 4, 8})
    check("G3 descriptor fields", ok, f"stores to desc offsets {sorted(hex(s) for s in stores)}")

    # G4/G5: pointer maps.
    ok = (has(prim_map, r"add\s+rcx,0x2") and has(prim_map, r"shl\s+rcx,0x4")
          and has(prim_map, r"add\s+rsi,rcx"))
    check("G4 primary map base+0x20+i*0x10", ok,
          " | ".join(t for _, t, _ in prim_map if "rcx" in t or "rsi" in t))

    ok = (has(copy_map, r"shl\s+rcx,0x5")
          and has(copy_map, r"lea\s+rax,\[rcx\+rsi\*1\+0x10\]"))
    check("G5 copy-out map base+0x10+i*0x20", ok,
          " | ".join(t for _, t, _ in copy_map if "rcx" in t or "rax" in t))

    # G6: primary filler.
    ok = (has(prim_fill, r"call.*_nv017920rm") or
          any("_nv017920rm" in r for _, _, rel in prim_fill for r in rel))
    ok = ok and has(prim_fill, r"mov\s+eax,DWORD PTR \[r13\+0x7730\]") \
        and has(prim_fill, r"mov\s+DWORD PTR \[rbx\+0x8\],eax")
    check("G6 primary filler entry[8]", ok,
          " | ".join(t for _, t, _ in prim_fill if "0x7730" in t or "rbx+0x8" in t))

    # G7: copy-out filler gate and stores.
    ok = (has(copy_fill, r"mov\s+rax,QWORD PTR \[rdi\+0x2120\]")
          and has(copy_fill, r"cmp\s+BYTE PTR \[rax\+0x97b\],0x0")
          and has(copy_fill, r"mov\s+eax,DWORD PTR \[r13\+0x7730\]")
          and has(copy_fill, r"mov\s+DWORD PTR \[rbx\+0xc\],eax")
          and has(copy_fill, r"mov\s+eax,DWORD PTR \[r13\+0x7734\]")
          and has(copy_fill, r"mov\s+DWORD PTR \[rbx\+0x10\],eax"))
    check("G7 copy-out filler gate + entry[0xc]/[0x10]", ok,
          " | ".join(t for _, t, _ in copy_fill if "0x773" in t or "0x2120" in t or "0x97b" in t))

    # G8: VBIOS table 0x12, class byte, unit byte.
    v12 = any(re.search(r"mov\s+edx,0x12", t) for _, t, _ in ctor)
    # The VBIOS reader is an indirect call through dev->0x198: the pointer is
    # loaded into rax and called on the next instruction.
    indirect = any(
        re.search(r"mov\s+rax,QWORD PTR \[rsi\+0x198\]", t)
        and i + 1 < len(ctor)
        and (re.search(r"call\s+rax", ctor[i + 1][1])
             or any("__x86_indirect_thunk_rax" in r for r in ctor[i + 1][2]))
        for i, (_, t, _) in enumerate(ctor))
    store = has(ctor, r"mov\s+DWORD PTR \[rbx\+0x7730\],eax")
    klass = has(ctor, r"mov\s+BYTE PTR \[rax\+0x3\],0x25")
    unit = has(ctor, r"mov\s+BYTE PTR \[r14\+0xa0\],0x14")
    check("G8 VBIOS 0x12 + class 0x25 + unit 0x14", v12 and indirect and store and klass and unit,
          f"table12={v12} indirect=[rsi+0x198]={indirect} store_obj7730={store} class25={klass} unit14={unit}")

    # G9: arithmetic.
    total_p = 0x20 + 0x20 * 0x10
    total_c = 0x10 + 0x20 * 0x20
    check("G9 geometry sums", total_p == 0x220 and total_c == 0x410,
          f"primary=0x{total_p:x} copy-out=0x{total_c:x}")

    # C1: class 5 size.
    cfg = elf.disasm("_nv020032rm")
    cfg_calls = [(a, t) for a, t, rel in cfg if any("_nv020041rm" in r for r in rel)]
    branches = [t for _, t, _ in cfg if re.search(r"cmp\s+BYTE PTR \[rax\+0x51[468]\],0x0", t)]
    ok = (count_reloc(relocs, "_nv020035rm") == 0
          and len(cfg_calls) == 3
          and len(branches) == 3)
    size_20220 = has(elf.disasm("_nv020041rm"), r"mov\s+r9d,0x20220")
    size_10110 = has(elf.disasm("_nv020035rm"), r"mov\s+r9d,0x10110")
    check("C1 class 5 = 0x20220", ok and size_20220 and size_10110,
          f"relocs(_nv020035rm)={count_reloc(relocs, '_nv020035rm')} "
          f"calls(_nv020041rm)={len(cfg_calls)} branches={len(branches)} "
          f"r9d_20220={size_20220} r9d_10110={size_10110}")

    # C2: CLK func 0xa domain bytes.
    b5 = elf.disasm("_nv012583rm")
    b6 = elf.disasm("_nv020698rm")
    ok = (has(b5, r"mov\s+BYTE PTR \[rbp\+0x10\],0x5") and
          has(b5, r"mov\s+BYTE PTR \[rbp\+0x2\],0xa") and
          has(b5, r"mov\s+eax,0xd00") and
          has(b6, r"mov\s+BYTE PTR \[rbp\+0x10\],0x6") and
          has(b6, r"mov\s+BYTE PTR \[rbp\+0x2\],0xa") and
          has(b6, r"mov\s+eax,0xd00"))
    check("C2 CLK func 0xa domains 5 and 6", ok,
          "builder5=" + str(has(b5, r"\[rbp\+0x10\],0x5")) +
          " builder6=" + str(has(b6, r"\[rbp\+0x10\],0x6")))

    # U1: PMU ucode surface references.
    ucode = Path("/home/master/.cache/driver-qa/pmu/pmu_ls.dis")
    if ucode.is_file():
        text = ANSI_RE.sub("", ucode.read_text(errors="replace"))
        lines = text.splitlines()
        sites_ok = 0
        for surface, pc in UCODE_SITES:
            prefix = f"{pc:08x}:"
            hit = next((ln for ln in lines if ln.startswith(prefix) and f"0x{surface:x}" in ln), None)
            if hit:
                sites_ok += 1
        check("U1 ucode surface refs", sites_ok == len(UCODE_SITES),
              f"{sites_ok}/{len(UCODE_SITES)} documented PCs reference their surface")
    else:
        check("U1 ucode surface refs", True, "SKIP: pmu_ls.dis not present")

    failed = [c for c in CHECKS if not c[1]]
    for name, ok, detail in CHECKS:
        print(f"{'PASS' if ok else 'FAIL'}  {name}  {detail}")
    print(f"\n{len(CHECKS) - len(failed)}/{len(CHECKS)} checks passed"
          f" (binary {binary.name}, sha256 verified)")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
