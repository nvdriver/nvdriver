#!/usr/bin/env python3
"""Extract and verify the GP102 clock-gating tables from the 580.178.04 object.

The GP102 GPU object is bound by chip HAL 0x1e (_nv005980rm / _nv005982rm) to:

- _nv030421rm -> _nv030556rm(&dat_ec3c80, 0x12): BLCG descriptors, .data offset
  0x45400 (18 tables);
- _nv030726rm -> _nv030732rm(&dat_ec4880, 0x15): SLCG descriptors, .data offset
  0x46000 (21 tables);
- _nv030518rm: the engine descriptor list read from .rodata offset 0x4ce0e60
  (18 pairs).

The offsets below are read back from those three functions' relocations, so
this script fails if the object's table location or shape changes. The same
data is compared with src/nvidia/src/gpu/clock_gating_gp102_tables.rs;
--write-tables regenerates it.
"""
import hashlib
import itertools
import re
import struct
import sys
from pathlib import Path

from elftools.elf.elffile import ELFFile
from _binary_path import resolve_580_binary

def require(condition, message="check failed"):
    """An explicit check: unlike `assert`, it still runs under `python -O`."""
    if not condition:
        raise SystemExit(message)


ROOT = Path(__file__).resolve().parents[1]
ORIGINAL = resolve_580_binary()
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TABLES = ROOT / "src/nvidia/src/gpu/clock_gating_gp102_tables.rs"

require(
    hashlib.sha256(ORIGINAL.read_bytes()).hexdigest() == DIGEST,
    f"{ORIGINAL} sha256 differs from the pinned 580.178.04 object digest",
)

with ORIGINAL.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    rodata = bytearray(elf.get_section_by_name(".rodata").data())
    by_name = {symbol.name: symbol for symbol in symbols}
    data = bytearray(elf.get_section_by_name(".data").data())
    data_section = elf.get_section_index(".data")
    rodata_section = elf.get_section_index(".rodata")
    text_relocations = list(elf.get_section_by_name(".rela.text").iter_relocations())
    data_relocations = {
        relocation["r_offset"]: (relocation["r_info_type"],
                                 relocation["r_info_sym"],
                                 relocation["r_addend"])
        for relocation in elf.get_section_by_name(".rela.data").iter_relocations()
    }


def relocation_in(name, offset):
    start = by_name[name]["st_value"]
    for relocation in text_relocations:
        if relocation["r_offset"] == start + offset:
            symbol = symbols[relocation["r_info_sym"]]
            return symbol["st_shndx"], relocation["r_info_type"], relocation["r_addend"]
    raise AssertionError(f"{name}+{offset:#x} has no relocation")


def table_offsets():
    # _nv030421rm: mov ecx, offset dat_ec3c80; mov edx, 0x12; jmp _nv030556rm
    section, kind, blcg_at = relocation_in("_nv030421rm", 0xf)
    require(
        section == data_section and kind == 11 and blcg_at == 0x45400,
        "_nv030421rm BLCG descriptor relocation moved",
    )
    # _nv030726rm: same shape for SLCG.
    section, kind, slcg_at = relocation_in("_nv030726rm", 0xf)
    require(
        section == data_section and kind == 11 and slcg_at == 0x46000,
        "_nv030726rm SLCG descriptor relocation moved",
    )
    # _nv030518rm: mov edx, offset engine_list; mov eax, offset engine_list+4
    section, kind, engines_at = relocation_in("_nv030518rm", 0x13)
    require(
        section == rodata_section and kind == 11 and engines_at == 0x4ce0e60,
        "_nv030518rm engine descriptor relocation moved",
    )
    section, kind, engines_at4 = relocation_in("_nv030518rm", 0x33)
    require(
        section == rodata_section and kind == 11 and engines_at4 == engines_at + 4,
        "_nv030518rm engine descriptor pair is not contiguous",
    )
    return blcg_at, slcg_at, engines_at


BLCG_AT, SLCG_AT, ENGINES_AT = table_offsets()
BLCG_COUNT, SLCG_COUNT, ENGINES_COUNT = 0x12, 0x15, 0x12
engine_bytes = rodata[ENGINES_AT:ENGINES_AT + 8 * ENGINES_COUNT]
# _nv030556rm and _nv030732rm compare the table identifier with the first word
# and take the pointer from offset 8, length from 16, and stop after the count.
for name, count in (("_nv030556rm", BLCG_COUNT), ("_nv030732rm", SLCG_COUNT)):
    require(by_name[name]["st_size"] > 0, f"{name} has no size")


def descriptors(at, count, width):
    """The (id, entries) list of one descriptor array, read from the object's data."""
    tables = []
    for index in range(count):
        offset = at + 24 * index
        ident, pad, pointer, length, tail = struct.unpack_from("<IIQII", data, offset)
        kind, symbol, addend = data_relocations[offset + 8]
        require(
            (kind, pad, pointer, tail) == (1, 0, 0, 0),
            f"unexpected descriptor fields at {offset:#x}",
        )
        require(
            symbols[symbol]["st_shndx"] == data_section and symbols[symbol]["st_value"] == 0,
            f"descriptor target at {offset:#x} is not the .data image",
        )
        words = struct.unpack_from(f"<{length * width}I", data, addend)
        tables.append((ident, [words[i:i + width] for i in range(0, len(words), width)], addend))
    return tables


BLCG = descriptors(BLCG_AT, BLCG_COUNT, 2)
SLCG = descriptors(SLCG_AT, SLCG_COUNT, 3)
ENGINES = [struct.unpack_from("<II", engine_bytes, 8 * index) for index in range(ENGINES_COUNT)]
require(ENGINES[0][0] == 0x400000, "engine descriptor list is missing 0x400000")
require(any(ident == 0x400000 for ident, _rows, _at in BLCG), "BLCG table 0x400000 missing")
require(any(ident == 0x400000 for ident, _rows, _at in SLCG), "SLCG table 0x400000 missing")
table_bytes = (bytes(data[BLCG_AT:BLCG_AT + 24 * BLCG_COUNT])
               + bytes(data[SLCG_AT:SLCG_AT + 24 * SLCG_COUNT]) + engine_bytes
               + b"".join(struct.pack(f"<{len(row)}I", *row)
                          for tables in (BLCG, SLCG) for _id, rows, _at in tables for row in rows))
TABLE_DIGEST = hashlib.sha256(table_bytes).hexdigest()


def rust_tables():
    def rows(tables):
        return "".join(
            f"    (\n        {ident:#x},\n        &[\n" + "".join(
                "            (" + ", ".join(f"{word:#x}" for word in row) + "),\n"
                for row in entries) + "        ],\n    ),\n"
            for ident, entries, _at in tables)
    return (
        "//! Clock-gating tables of the GP102 GPU object, copied from the .data and\n"
        "//! .rodata of the original object by tools/check_gpu_clock_gating_gp102_tables.py\n"
        "//! (--write-tables). The same tool compares every number below with the\n"
        "//! object on each run. Do not edit by hand.\n\n"
        "/// A table identifier and its entries.\n"
        "pub type Table<E> = (u32, &'static [E]);\n\n"
        f"/// The {BLCG_COUNT:#x} descriptors _nv030421rm (GPU+740) searches: table identifier, then\n"
        "/// (register, value) pairs.\n"
        "#[rustfmt::skip]\n"
        "pub const BLCG: &[Table<(u32, u32)>] = &[\n" + rows(BLCG) + "];\n\n"
        f"/// The {SLCG_COUNT:#x} descriptors _nv030726rm (GPU+748) searches: table identifier, then\n"
        "/// (register, first value, second value) triples.\n"
        "#[rustfmt::skip]\n"
        "pub const SLCG: &[Table<(u32, u32, u32)>] = &[\n" + rows(SLCG) + "];\n\n"
        f"/// The {ENGINES_COUNT:#x} (table identifier, engine descriptor) pairs _nv030518rm (GPU+750)\n"
        "/// searches.\n"
        "#[rustfmt::skip]\n"
        "pub const ENGINE_DESCRIPTORS: &[(u32, u32)] = &[\n" + "".join(
            f"    ({ident:#x}, {descriptor:#x}),\n" for ident, descriptor in ENGINES) + "];\n")


if "--write-tables" in sys.argv:
    TABLES.write_text(rust_tables())
source = TABLES.read_text()
for name, expected in (
        ("BLCG", [w for ident, rows, _at in BLCG for w in (ident, *itertools.chain(*rows))]),
        ("SLCG", [w for ident, rows, _at in SLCG for w in (ident, *itertools.chain(*rows))]),
        ("ENGINE_DESCRIPTORS", [w for pair in ENGINES for w in pair])):
    match = re.search(rf"pub const {name}: [^=]*= &\[\n(.*?)\n\];", source, re.S)
    require(match is not None, f"{TABLES} is missing the {name} table")
    block = match[1]
    found = [int(word.replace("_", ""), 16) for word in re.findall(r"0x[0-9a-f_]+", block)]
    require(found == expected, f"{TABLES} {name} differs from the original object")
require(source == rust_tables(), f"{TABLES} is not the generated text")
print(f"GP102 clock-gating tables match the original object (digest {TABLE_DIGEST})")
