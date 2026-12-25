#!/usr/bin/env python3
"""Decode GSP-RM LibOS log rings against the GSP-RM firmware ELF (gsp_ga10x.bin / gsp_tu10x.bin).

Supports two input modes:
  1. Linux dmesg output from `ga10x_gsp.rs::dump_libos_logs()` (`--dmesg <file|->`),
     which emits:
       ga10x: libos log (index, put) <idx_hex> <put_hex> 0 0
       ga10x: libos q (log<<32|pos, q0, q1, q2) <tag_hex> <q0_hex> <q1_hex> <q2_hex>
  2. Raw binary ring dumps (`--logs-dir <dir>`), containing `nvwin_gsplog_{init,intr,rm}.bin`
     or `gsplog_{init,intr,rm}.bin` (u64 put counter at +0 followed by u64 ring words).

Ring layout (matches `LibosLogCursor`): each record is a u64 pointer to a
`libosLogMetadata` struct inside the GSP-RM firmware ELF, followed by `argc`
u64 arguments:
    struct libosLogMetadata { u64 filename; u64 format; u32 line; u8 argc; u8 level; }

Read-only: writes only to stdout/stderr.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from pathlib import Path
import re
import struct
import sys

LOG_NAMES = ("init", "intr", "rm")
MAX_DMESG_WORDS = 768

_DMESG_HEADER = re.compile(
    r"libos log \(index, put\)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+[0-9a-fA-F]+\s+[0-9a-fA-F]+"
)
_DMESG_QWORD = re.compile(
    r"libos q \(log<<32\|pos, q0, q1, q2\)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)"
)


@dataclass
class Region:
    origin: str
    name: str
    addr: int
    data: bytes

    def contains(self, addr: int, n: int = 1) -> bool:
        return self.addr <= addr and addr + n <= self.addr + len(self.data)


def parse_elf(blob: bytes, origin: str, depth: int = 0) -> tuple[list[Region], list[str]]:
    """Return (regions, section_table_lines) for an ELF32/ELF64 little-endian image."""
    regions: list[Region] = []
    table: list[str] = []
    if blob[:4] != b"\x7fELF" or len(blob) < 0x34:
        return regions, table
    is64 = blob[4] == 2
    if blob[5] != 1:
        table.append(f"{origin}: big-endian ELF not supported")
        return regions, table
    try:
        if is64:
            (e_phoff, e_shoff) = struct.unpack_from("<QQ", blob, 0x20)
            (e_phentsize, e_phnum, e_shentsize, e_shnum, e_shstrndx) = struct.unpack_from(
                "<HHHHH", blob, 0x36
            )
        else:
            (e_phoff, e_shoff) = struct.unpack_from("<II", blob, 0x1C)
            (e_phentsize, e_phnum, e_shentsize, e_shnum, e_shstrndx) = struct.unpack_from(
                "<HHHHH", blob, 0x2A
            )
    except struct.error:
        return regions, table

    sections = []
    for i in range(e_shnum):
        off = e_shoff + i * e_shentsize
        if off + e_shentsize > len(blob):
            break
        if is64:
            name, typ, flags, addr, offset, size = struct.unpack_from("<IIQQQQ", blob, off)
        else:
            name, typ, flags, addr, offset, size = struct.unpack_from("<IIIIII", blob, off)
        sections.append((name, typ, flags, addr, offset, size))

    strtab = b""
    if 0 <= e_shstrndx < len(sections):
        _, _, _, _, so, ss = sections[e_shstrndx]
        strtab = blob[so : so + ss]

    def sname(idx: int) -> str:
        end = strtab.find(b"\0", idx)
        return strtab[idx:end].decode("ascii", "replace") if idx < len(strtab) else "?"

    for name_idx, typ, _flags, addr, offset, size in sections:
        name = sname(name_idx)
        table.append(
            f"{'  ' * depth}{origin}: {name:<28} type={typ:<3} addr=0x{addr:012x} "
            f"off=0x{offset:08x} size=0x{size:x}"
        )
        if typ == 8 or size == 0 or offset + size > len(blob):  # SHT_NOBITS / out-of-bounds
            continue
        data = blob[offset : offset + size]
        if addr:
            regions.append(Region(origin, name, addr, data))
        # Sections without a VMA can still act as offset-0 spaces for nested log ELFs.
        if "log" in name.lower():
            regions.append(Region(origin, name + "@0", 0, data))
        if depth < 2 and data[:4] == b"\x7fELF":
            sub_regions, sub_table = parse_elf(data, f"{origin}/{name}", depth + 1)
            regions.extend(sub_regions)
            table.extend(sub_table)

    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        if off + e_phentsize > len(blob):
            break
        if is64:
            p_type, _flags, p_offset, p_vaddr, _paddr, p_filesz = struct.unpack_from(
                "<IIQQQQ", blob, off
            )
        else:
            p_type, p_offset, p_vaddr, _paddr, p_filesz = struct.unpack_from(
                "<IIIII", blob, off
            )
        if p_type == 1 and p_filesz and p_offset + p_filesz <= len(blob):
            regions.append(
                Region(origin, f"PT_LOAD@0x{p_vaddr:x}", p_vaddr, blob[p_offset : p_offset + p_filesz])
            )
    return regions, table


class Resolver:
    def __init__(self, regions: list[Region]):
        # Prefer logging sections first, then everything else.
        self.regions = sorted(regions, key=lambda r: (0 if "log" in r.name.lower() else 1))

    def read(self, addr: int, n: int) -> bytes | None:
        for r in self.regions:
            if r.contains(addr, n):
                o = addr - r.addr
                return r.data[o : o + n]
        return None

    def cstr(self, addr: int, limit: int = 512) -> str | None:
        for r in self.regions:
            if r.contains(addr):
                o = addr - r.addr
                end = r.data.find(b"\0", o, o + limit)
                if end < 0:
                    return None
                raw = r.data[o:end]
                if not raw or any(c < 0x09 or (0x0D < c < 0x20) or c > 0x7E for c in raw):
                    return None
                return raw.decode("ascii")
        return None

    def metadata(self, ptr: int):
        raw = self.read(ptr, 24)
        if raw is None:
            return None
        filename, fmt, line, argc, level = struct.unpack_from("<QQIBB", raw)
        if argc > 32:
            return None
        fmt_s = self.cstr(fmt)
        if fmt_s is None:
            return None
        return (self.cstr(filename) or "?", fmt_s, line, argc, level)


_FMT = re.compile(r"%([-+ #0]*)(\d+|\*)?(?:\.(\d+|\*))?(hh|h|ll|l|z|j|t|L)?([diouxXcspn%])")


def render(fmt: str, args: list[int], res: Resolver) -> str:
    it = iter(args)

    def nxt() -> int:
        return next(it, 0)

    def sub(m: re.Match) -> str:
        flags, width, prec, length, conv = m.groups()
        if conv == "%":
            return "%"
        if width == "*":
            width = str(nxt())
        if prec == "*":
            prec = str(nxt())
        v = nxt()
        # %s and %p carry 64-bit firmware addresses without a length modifier.
        # Only integer conversions take the int width.
        if conv in "spn":
            pass
        elif length not in ("ll", "l", "z", "j", "t"):
            v &= 0xFFFFFFFF
            if conv in "di" and v & 0x80000000:
                v -= 1 << 32
        elif conv in "di" and v & (1 << 63):
            v -= 1 << 64
        spec = "%" + (flags or "") + (width or "") + (("." + prec) if prec else "")
        if conv == "s":
            s = res.cstr(v)
            return (spec + "s") % (s if s is not None else f"<str@0x{v:x}>")
        if conv == "c":
            return chr(v & 0xFF) if 0x20 <= (v & 0xFF) < 0x7F else "?"
        if conv == "p":
            return f"0x{v:x}"
        if conv == "n":
            return ""
        if conv == "u":
            return (spec + "d") % (v & ((1 << 64) - 1))
        return (spec + conv) % v

    try:
        return _FMT.sub(sub, fmt).rstrip("\n")
    except (TypeError, ValueError):
        return fmt.rstrip("\n") + "  args=" + " ".join(f"0x{a:x}" for a in args)


def ring_words(blob: bytes) -> tuple[int, list[int]]:
    if len(blob) < 16:
        return 0, []
    put = struct.unpack_from("<Q", blob, 0)[0]
    n = (len(blob) - 8) // 8
    words = list(struct.unpack_from(f"<{n}Q", blob, 8))
    if put <= n:
        return put, words[:put]
    start = put % n
    return put, words[start:] + words[:start]


def parse_dmesg_rings(text: str) -> dict[int, tuple[int, list[int]]]:
    """Parse `dump_libos_logs()` lines from Linux dmesg into {ring_idx: (put, words)}."""
    puts: dict[int, int] = {}
    slots: dict[int, dict[int, int]] = {}
    for line in text.splitlines():
        hm = _DMESG_HEADER.search(line)
        if hm:
            idx = int(hm.group(1), 16)
            put = int(hm.group(2), 16)
            puts[idx] = put
            slots[idx] = {}
            continue
        qm = _DMESG_QWORD.search(line)
        if qm:
            tag = int(qm.group(1), 16)
            idx = tag >> 32
            pos = tag & 0xFFFFFFFF
            ring = slots.setdefault(idx, {})
            for off, grp in enumerate((qm.group(2), qm.group(3), qm.group(4))):
                ring[pos + off] = int(grp, 16)

    result: dict[int, tuple[int, list[int]]] = {}
    for idx in sorted(set(puts) | set(slots)):
        put = puts.get(idx)
        ring = slots.get(idx, {})
        if put is not None:
            count = min(put, MAX_DMESG_WORDS)
        elif ring:
            count = max(ring) + 1
            put = count
        else:
            count = 0
            put = 0
        words = [ring.get(i, 0) for i in range(count)]
        result[idx] = (put, words)
    return result


def decode_words(name: str, put: int, words: list[int], res: Resolver, raw: bool) -> int:
    print(f"\n===== LOG{name.upper()}  put={put}  words={len(words)} =====")
    if not words:
        print("(empty)")
        return 0
    i = 0
    decoded = unresolved = 0
    while i < len(words):
        md = res.metadata(words[i])
        if md is None:
            unresolved += 1
            if raw:
                print(f"  [{i:5d}] ?? 0x{words[i]:016x}")
            i += 1
            continue
        filename, fmt, line, argc, level = md
        args = words[i + 1 : i + 1 + argc]
        short = filename.replace("\\", "/").rsplit("/", 1)[-1]
        print(f"  [{i:5d}] L{level} {short}:{line}: {render(fmt, args, res)}")
        decoded += 1
        i += 1 + argc
    print(f"-- {decoded} records decoded, {unresolved} unresolved words")
    if decoded == 0:
        print("   First 32 raw words (send these if nothing decoded):")
        for j in range(0, min(32, len(words)), 4):
            print("   " + " ".join(f"{w:016x}" for w in words[j : j + 4]))
    return decoded


def decode(name: str, blob: bytes, res: Resolver, raw: bool) -> int:
    put, words = ring_words(blob)
    return decode_words(name, put, words, res, raw)


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--fw", required=True, help="GSP-RM firmware ELF (e.g. gsp_ga10x.bin)")
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument(
        "--dmesg",
        help="File containing Linux dmesg output from dump_libos_logs() (or '-' for stdin)",
    )
    src.add_argument(
        "--logs-dir",
        help="Directory holding raw gsplog_{init,intr,rm}.bin or nvwin_gsplog_{init,intr,rm}.bin",
    )
    ap.add_argument("--raw", action="store_true", help="Also print words that did not resolve")
    ap.add_argument("--sections", action="store_true", help="Print the firmware section table")
    args = ap.parse_args()

    fw = Path(args.fw).read_bytes()
    print(f"Firmware: {args.fw}  size={len(fw)}  head={fw[:8].hex()}")
    regions, table = parse_elf(fw, "fw")
    if args.sections or not regions:
        print("\n".join(table) if table else "(no ELF section table parsed)")
    if not regions:
        print(
            "No mappable sections found: please report this output so the decoder can be adapted.",
            file=sys.stderr,
        )
        return 2
    print(f"Mapped {len(regions)} regions from the firmware image.")
    res = Resolver(regions)

    if args.dmesg is not None:
        text = sys.stdin.read() if args.dmesg == "-" else Path(args.dmesg).read_text(encoding="utf-8", errors="replace")
        rings = parse_dmesg_rings(text)
        if not rings:
            print("No libos log entries found in dmesg input.", file=sys.stderr)
            return 1
        for idx, (put, words) in rings.items():
            name = LOG_NAMES[idx] if 0 <= idx < len(LOG_NAMES) else f"ring{idx}"
            decode_words(name, put, words, res, args.raw)
        return 0

    found = False
    logs_dir = Path(args.logs_dir)
    for name in LOG_NAMES:
        candidates = (
            logs_dir / f"gsplog_{name}.bin",
            logs_dir / f"nvwin_gsplog_{name}.bin",
        )
        path = next((p for p in candidates if p.exists()), None)
        if path is None:
            print(f"\n(missing {candidates[0]})")
            continue
        found = True
        decode(name, path.read_bytes(), res, args.raw)
    if not found:
        print("No gsplog_*.bin / nvwin_gsplog_*.bin files found.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
