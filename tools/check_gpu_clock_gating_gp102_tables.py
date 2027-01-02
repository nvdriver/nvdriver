#!/usr/bin/env python3
"""Verify the GP102 clock-gating tables against the 580.178.04 object.

The GP102 GPU object is bound by chip HAL 0x1e (_nv005980rm / _nv005982rm) to
the same table functions and data as GP104 (chip HAL 0x1f):

- _nv030421rm -> _nv030556rm(&dat_ec3c80, 0x12): BLCG descriptors, .data offset
  0x45400 (18 tables);
- _nv030726rm -> _nv030732rm(&dat_ec4880, 0x15): SLCG descriptors, .data offset
  0x46000 (21 tables);
- _nv030518rm: the engine descriptor list read from .rodata offset 0x4ce0e60
  (18 pairs).

The GP102 tables are identical to GP104's, so both chips share
src/nvidia/src/gpu/clock_gating_gp104_tables.rs. The offsets below are read
back from those three functions' relocations, so this script fails if the
object's table location or shape changes, or if the shared table module
differs from the GP102 object.
"""
import hashlib
import re
import struct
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
TABLES = ROOT / "src/nvidia/src/gpu/clock_gating_gp104_tables.rs"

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

def strip_rust_comments(block):
    """Remove Rust line and (nested) block comments from a table block."""
    out = []
    i = 0
    depth = 0
    while i < len(block):
        pair = block[i:i + 2]
        if depth:
            if pair == "/*":
                depth += 1
                i += 2
            elif pair == "*/":
                depth -= 1
                i += 2
            else:
                i += 1
        elif pair == "//":
            end = block.find("\n", i)
            i = len(block) if end == -1 else end + 1
        elif pair == "/*":
            depth = 1
            i += 2
        else:
            out.append(block[i])
            i += 1
    require(depth == 0, f"{TABLES} has an unterminated block comment")
    return "".join(out)


def tokens(block):
    """Tokenize a comment-free table block, rejecting unsupported syntax."""
    out = []
    i = 0
    while i < len(block):
        if block[i].isspace():
            i += 1
        elif block.startswith("0x", i):
            match = re.match(r"0x[0-9a-fA-F_]+", block[i:])
            require(match is not None, f"{TABLES} has an invalid hexadecimal literal")
            out.append(int(match.group(0).replace("_", ""), 16))
            i += len(match.group(0))
        elif block[i] in "(),&[]":
            out.append(block[i])
            i += 1
        else:
            raise SystemExit(f"{TABLES} has unsupported table syntax: {block[i:i + 20]!r}")
    return out


def parse_tables(block, name, width):
    """Parse the body of a table initializer and preserve its table/row structure."""
    toks = tokens(strip_rust_comments(block))
    pos = 0

    def peek():
        return toks[pos] if pos < len(toks) else None

    def take(expected=None):
        nonlocal pos
        require(pos < len(toks), f"{TABLES} {name} table is truncated")
        token = toks[pos]
        pos += 1
        if expected is not None:
            require(token == expected, f"{TABLES} {name} table is missing {expected!r}")
        return token

    def integer():
        token = take()
        require(isinstance(token, int), f"{TABLES} {name} table has a non-integer value {token!r}")
        return token

    def row():
        take("(")
        values = [integer()]
        for _ in range((2 if width == 0 else width) - 1):
            take(",")
            values.append(integer())
        if peek() == "," and pos + 1 < len(toks) and toks[pos + 1] == ")":
            take(",")
        take(")")
        return tuple(values)

    entries = []
    while peek() is not None:
        if width == 0:
            entries.append(row())
        else:
            take("(")
            ident = integer()
            take(",")
            take("&")
            take("[")
            rows = []
            while peek() != "]":
                rows.append(row())
                if peek() == ",":
                    take(",")
            take("]")
            take(")")
            entries.append((ident, rows))
        if peek() == ",":
            take(",")
    require(pos == len(toks), f"{TABLES} {name} table has unsupported trailing syntax")
    return entries


source = TABLES.read_text()
for name, width, expected in (
        ("BLCG", 2, [(ident, [tuple(row) for row in rows]) for ident, rows, _at in BLCG]),
        ("SLCG", 3, [(ident, [tuple(row) for row in rows]) for ident, rows, _at in SLCG]),
        ("ENGINE_DESCRIPTORS", 0, [tuple(pair) for pair in ENGINES])):
    match = re.search(rf"pub const {name}: [^=]*= &\[\n(.*?)\n\];", source, re.S)
    require(match is not None, f"{TABLES} is missing the {name} table")
    found = parse_tables(match[1], name, width)
    require(found == expected, f"{TABLES} {name} differs from the original object")
print(f"GP102 clock-gating tables match the original object and shared table module (digest {TABLE_DIGEST})")
