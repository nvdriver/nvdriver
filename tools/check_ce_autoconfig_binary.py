#!/usr/bin/env python3
"""GV100 copy-engine auto-configuration (issue #500) checked against the original 580.178.04 code.

Four oracles, all run on the original instructions/data of `nv-kernel.o_binary`:

(a) The 20 records of the KernelCE auto-config table (`.data + 0x10c20`, stride 0xd4), decoded
    field by field. Unused words (pce2lce[9..24], grce[2..24], the two pad bytes) must be 0.
(b) The table matcher `_nv039709rm` (KernelCE HAL +0x198, a leaf) over a key grid.
(c) `_nv039739rm` (KernelCE HAL +0x178) end to end with the real cache combiner `_nv039743rm`,
    matcher and topology helpers, on synthetic GPU/KernelNvlink objects: one topology per
    record, no-match topologies, and (cached key x current topology) pairs. The topology cache
    lookup/store, the allocator, the attached-GPU enumeration, logging and HAL +0x190 are
    stubbed. The cache-read buffer is zero-filled by the stub allocator (whether the original
    allocator zeroes it is unresolved; an all-zero key never matches a record).
(d) The GRCE word conversion of `_nv039739rm`, by running it with record 0's raw GRCE words
    patched to chosen values.

The results are written as Rust vectors to `src/nvidia/src/gpu/nvlink_gv100_ce_vectors.rs`
and summarized in `reports/gv100-ce-autoconfig-binary.json`; `--check` compares both files
with what the original code produces now and writes neither.
No GPU or native driver execution.
"""
import argparse
import hashlib
import json
import struct
import warnings
from pathlib import Path

from _binary_path import resolve_580_binary

warnings.filterwarnings("ignore", category=UserWarning, module="unicorn")
from elftools.elf.elffile import ELFFile  # noqa: E402
from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc  # noqa: E402
from unicorn.x86_const import (  # noqa: E402
    UC_X86_REG_R8,
    UC_X86_REG_R9,
    UC_X86_REG_RAX,
    UC_X86_REG_RBP,
    UC_X86_REG_RCX,
    UC_X86_REG_RDI,
    UC_X86_REG_RDX,
    UC_X86_REG_RIP,
    UC_X86_REG_RSI,
    UC_X86_REG_RSP,
)

parser = argparse.ArgumentParser()
parser.add_argument("--check", action="store_true")
options = parser.parse_args()
ROOT = Path(__file__).resolve().parents[1]
BINARY = resolve_580_binary(verify=True)
DEST = ROOT / "src/nvidia/src/gpu/nvlink_gv100_ce_vectors.rs"
REPORT = ROOT / "reports/gv100-ce-autoconfig-binary.json"

TABLE_OFFSET = 0x10C20  # inside .data, as referenced by _nv039739rm's relocations
RECORD_SIZE = 0xD4
RECORDS = 20
TABLE_SHA256 = "33670e8cc25ce4ca5c3d9834436ff1530a4c8ea0905513a11be7d18229e2db4b"
TOP = "_nv039739rm"
REAL = [TOP, "_nv039743rm", "_nv039709rm", "_nv039719rm", "_nv039760rm", "_nv041988rm",
        "_nv041989rm", "_nv042022rm", "_nv031424rm"]

TEXT, DATA, STACK, HEAP, OBJS, STUB, STOP = (
    0x10000000, 0x30000000, 0x40000000, 0x48000000, 0x50000000, 0x58000000, 0x60000000)
GPU_STRIDE, KNV_OFF, KCE = 0x10000, 0x8000, OBJS + 0xF0000
HAL190 = STUB + 0x1800
UNTOUCHED = 0xEEEEEEEE

with BINARY.open("rb") as stream:
    elf = ELFFile(stream)
    symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
    defined = {s.name: s for s in symbols if s["st_shndx"] != "SHN_UNDEF"}
    text_index = elf.get_section_index(".text")
    data_index = elf.get_section_index(".data")
    text = bytearray(elf.get_section_by_name(".text").data())
    data = bytearray(elf.get_section_by_name(".data").data())
    ranges = [(defined[n]["st_value"], defined[n]["st_value"] + defined[n]["st_size"]) for n in REAL]
    matcher_range = ranges[REAL.index("_nv039709rm")]
    hooks, stubs, table_refs = {}, {}, set()
    for rel in elf.get_section_by_name(".rela.text").iter_relocations():
        off = rel["r_offset"]
        if not any(a <= off < b for a, b in ranges):
            continue
        assert not matcher_range[0] <= off < matcher_range[1], "matcher is expected to be a leaf"
        sym = symbols[rel["r_info_sym"]]
        kind = rel["r_info_type"]
        if sym.name in REAL:
            target = TEXT + sym["st_value"]
        elif sym["st_shndx"] == data_index:
            target = DATA + sym["st_value"]
            if ranges[0][0] <= off < ranges[0][1]:
                table_refs.add(sym["st_value"] + rel["r_addend"])
        else:
            target = stubs.setdefault(sym.name, STUB + 0x10 * len(stubs))
            hooks[target] = sym.name
        if kind in (2, 4):
            struct.pack_into("<i", text, off, target + rel["r_addend"] - (TEXT + off))
        elif kind == 11:
            struct.pack_into("<i", text, off, target + rel["r_addend"])
        else:
            raise SystemExit(f"unexpected relocation kind {kind} at {off:#x}")

# The table base and the record fields _nv039739rm reads: +0x00/+0x04/+0x08/+0x0c/+0x10/+0x70/+0xd0.
assert table_refs == {TABLE_OFFSET + f for f in (0, 4, 8, 0xC, 0x10, 0x70, 0xD0)}, sorted(map(hex, table_refs))
table = bytes(data[TABLE_OFFSET:TABLE_OFFSET + RECORDS * RECORD_SIZE])
assert hashlib.sha256(table).hexdigest() == TABLE_SHA256


def decode(raw):
    sysmem, max_links, peers = struct.unpack_from("<III", raw, 0)
    pce = struct.unpack_from("<24I", raw, 0x10)
    grce = struct.unpack_from("<24I", raw, 0x70)
    assert raw[0xE:0x10] == b"\0\0" and not any(pce[9:]) and not any(grce[2:])
    assert raw[0xC] in (0, 1) and raw[0xD] in (0, 1)
    return {"sysmem": sysmem, "max_links": max_links, "peers": peers, "sym": raw[0xC],
            "switch": raw[0xD], "pce2lce": list(pce[:9]), "grce": list(grce[:2]),
            "expose": struct.unpack_from("<I", raw, 0xD0)[0]}


records = [decode(table[i * RECORD_SIZE:(i + 1) * RECORD_SIZE]) for i in range(RECORDS)]

uc = Uc(UC_ARCH_X86, UC_MODE_64)
for address, length in [(TEXT, (len(text) + 0xFFF) & ~0xFFF), (DATA, (len(data) + 0xFFF) & ~0xFFF),
                        (STACK, 0x20000), (HEAP, 0x4000), (OBJS, 0x100000), (STUB, 0x2000), (STOP, 0x1000)]:
    uc.mem_map(address, length)
uc.mem_write(TEXT, bytes(text))
uc.mem_write(DATA, bytes(data))
for slot, fn in [(0x1A8, "_nv039760rm"), (0x1A0, "_nv039719rm"), (0x180, "_nv039743rm"), (0x198, "_nv039709rm")]:
    uc.mem_write(KCE + slot, struct.pack("<Q", TEXT + defined[fn]["st_value"]))
uc.mem_write(KCE + 0x190, struct.pack("<Q", HAL190))
state = {}


def gpu(i):
    return OBJS + i * GPU_STRIDE


def key_bytes(key):
    """Topology key layout: +0x00 sysmem, +0x04 maxLinks, +0x08 sym (u8), +0x10 peers, +0x14 switch (u8)."""
    out = bytearray(0x134)
    sysmem, max_links, sym, switch, peers = key
    struct.pack_into("<II", out, 0, sysmem, max_links)
    out[8] = sym
    struct.pack_into("<I", out, 0x10, peers)
    out[0x14] = switch
    return bytes(out)


def ret(value):
    sp = uc.reg_read(UC_X86_REG_RSP)
    uc.reg_write(UC_X86_REG_RAX, value)
    uc.reg_write(UC_X86_REG_RIP, struct.unpack("<Q", uc.mem_read(sp, 8))[0])
    uc.reg_write(UC_X86_REG_RSP, sp + 8)


def on_code(emu, address, size, user):
    if address == HAL190:
        state["hal190"] += 1
        ret(0)
        return
    name = hooks.get(address)
    if name is None:
        return
    a0, a1, a2 = (emu.reg_read(r) for r in (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX))
    if name == "__x86_indirect_thunk_rax":
        emu.reg_write(UC_X86_REG_RIP, emu.reg_read(UC_X86_REG_RAX))
    elif name == "_nv052687rm":  # allocation
        p = HEAP + 0x400 * state["allocs"]
        state["allocs"] += 1
        emu.mem_write(p, b"\0" * a0)
        ret(p)
    elif name == "_nv052705rm":  # memset
        emu.mem_write(a0, bytes([a1 & 0xFF]) * a2)
        ret(a0)
    elif name == "_nv031400rm":  # attached-GPU mask
        emu.mem_write(a1, struct.pack("<I", state["mask"]))
        ret(0)
    elif name == "_nv031398rm":  # GPU by instance
        ret(gpu(a0) if (state["mask"] >> a0) & 1 else 0)
    elif name == "_nv031451rm":  # cached topology lookup for the GPU's PCI address
        if state["cached"] is None:
            ret(0)
        else:
            emu.mem_write(a1, key_bytes(state["cached"]))
            ret(1)
    elif name == "_nv031515rm":  # cached topology store
        raw = bytes(emu.mem_read(a1, 0x18))
        state["stored"].append((struct.unpack_from("<I", raw, 0)[0], struct.unpack_from("<I", raw, 4)[0],
                                raw[8], raw[0x14], struct.unpack_from("<I", raw, 0x10)[0]))
        ret(0)
    elif name in ("_nv052701rm", "_nv047869rm", "_nv046745rm"):  # free, logging
        ret(0)
    else:
        raise RuntimeError("unexpected original helper " + name)


uc.hook_add(UC_HOOK_CODE, on_code)


def build(sysmem, peer_links, switch):
    """GPU 0 plus one GPU per entry of `peer_links` (links from GPU 0 to it, 0 = unbridged)."""
    uc.mem_write(OBJS, b"\0" * 0xF0000)
    ngpu = 1 + len(peer_links)
    for i in range(ngpu):
        g, k = gpu(i), gpu(i) + KNV_OFF
        uc.mem_write(g + 0x2320, struct.pack("<Q", k))
        uc.mem_write(g + 0xDF4, struct.pack("<I", 9))
        uc.mem_write(g + 0xD70, struct.pack("<Q", 0x100 + i))
        uc.mem_write(g + 0xC9C, struct.pack("<I", i))
    k0 = gpu(0) + KNV_OFF
    uc.mem_write(k0 + 0x1460, struct.pack("<I", (1 << sysmem) - 1))
    for j, links in enumerate(peer_links, start=1):
        uc.mem_write(k0 + 0x1468 + 8 * j, struct.pack("<Q", (1 << links) - 1))
    if switch:  # every connected link of GPU 0 reaches remote type 3
        for link in range(6):
            uc.mem_write(k0 + 0x78 * link + 0x390, struct.pack("<Q", 3))
            uc.mem_write(k0 + 0x78 * link + 0x3A0, b"\x01")
        uc.mem_write(k0 + 0x328, struct.pack("<Q", 0x3F))
    state.update(mask=(1 << ngpu) - 1)


def autoconfig(sysmem, peer_links, switch, cached):
    build(sysmem, peer_links, switch)
    state.update(allocs=0, cached=cached, stored=[], hal190=0)
    pce, grce, expose = HEAP + 0x3000, HEAP + 0x3100, HEAP + 0x3200
    uc.mem_write(pce, b"\xee" * 0x80)
    uc.mem_write(grce, b"\xee" * 0x10)
    uc.mem_write(expose, b"\xee" * 4)
    sp = STACK + 0x10000 - 0x100
    uc.mem_write(sp, struct.pack("<Q", STOP))
    for reg, value in [(UC_X86_REG_RSP, sp), (UC_X86_REG_RBP, STACK + 0x8000), (UC_X86_REG_RDI, gpu(0)),
                       (UC_X86_REG_RSI, KCE), (UC_X86_REG_RDX, pce), (UC_X86_REG_RCX, grce),
                       (UC_X86_REG_R8, expose)]:
        uc.reg_write(reg, value)
    uc.emu_start(TEXT + defined[TOP]["st_value"], STOP, count=200000)
    assert uc.reg_read(UC_X86_REG_RIP) == STOP
    pce_words = struct.unpack("<32I", uc.mem_read(pce, 0x80))
    grce_words = struct.unpack("<4I", uc.mem_read(grce, 0x10))
    # Only 9 PCE and 2 GRCE words are written (HAL +0x1a8 / +0x1a0).
    assert all(w == UNTOUCHED for w in pce_words[9:]) and all(w == UNTOUCHED for w in grce_words[2:])
    assert len(state["stored"]) == 1
    return {"status": uc.reg_read(UC_X86_REG_RAX) & 0xFFFFFFFF, "pce2lce": list(pce_words[:9]),
            "grce": list(grce_words[:2]), "expose": struct.unpack("<I", uc.mem_read(expose, 4))[0],
            "stored": state["stored"][0], "hal190": state["hal190"]}


def matcher(key):
    probe = HEAP + 0x3400
    out = HEAP + 0x3500
    uc.mem_write(probe, key_bytes(key))
    uc.mem_write(out, b"\xaa" * 16)
    sp = STACK + 0x8000
    uc.mem_write(sp, struct.pack("<QQ", STOP, out + 8))
    for reg, value in [(UC_X86_REG_RSP, sp), (UC_X86_REG_RDI, 0), (UC_X86_REG_RSI, 0), (UC_X86_REG_RDX, probe),
                       (UC_X86_REG_RCX, DATA + TABLE_OFFSET), (UC_X86_REG_R8, RECORDS), (UC_X86_REG_R9, out)]:
        uc.reg_write(reg, value)
    uc.emu_start(TEXT + defined["_nv039709rm"]["st_value"], STOP, count=20000)
    if not uc.reg_read(UC_X86_REG_RAX) & 0xFF:
        return -1, 0
    return struct.unpack("<I", uc.mem_read(out, 4))[0], struct.unpack("<I", uc.mem_read(out + 8, 4))[0]


# (b) matcher key grid: (sysmem, maxLinks, sym, switch, peers).
grid = [(s, m, y, w, p) for s in range(5) for m in range(8) for y in (0, 1) for w in (0, 1)
        for p in (0, 1, 2, 3, 4, 5, 7, 255)]
matches = [(key, *matcher(key)) for key in grid]
assert sorted({idx for _, idx, _ in matches if idx >= 0}) == list(range(RECORDS))


# (c) end to end. One topology per record: switch records with one peer, symmetric records
# with num_peers equal peers, asymmetric ones with one max-links peer and 1-link peers.
def topology_for(rec):
    if rec["switch"]:
        return rec["sysmem"], [rec["max_links"]], True
    n, m = rec["peers"], rec["max_links"]
    if rec["sym"]:
        return rec["sysmem"], [m] * n, False
    assert m > 1 and n > 1
    return rec["sysmem"], [m] + [1] * (n - 1), False


topologies = [topology_for(rec) for rec in records]
topologies += [
    (0, [0], False),                 # two GV100s, no bridge -> record 0
    (0, [0, 2, 0], False),           # unbridged GPUs are not peers
    (0, [1, 1, 2, 2, 0, 0, 0], False),  # DGX-1V hybrid cube mesh, GPU 0's view -> record 13
    (0, [5], False),                 # 2 GPUs x 5 links: no record
    (0, [1], False),
    (0, [9], False),
    (4, [2], False),
    (0, [2, 2, 2, 2], False),        # (0,2,sym,0,4): no record
    (0, [4, 4], False),              # (0,4,sym,0,2): no record
    (0, [], True),                   # switch links, no peer links: no record
    (0, [5, 5, 5], True),            # switch records ignore the peer count
    (0, [1, 3], True),               # asymmetric switch key: no record
]
cached_keys = [None] + [(r["sysmem"], r["max_links"], r["sym"], r["switch"], r["peers"])
                        for r in (records[i] for i in (0, 5, 8, 11, 13, 14))]
cached_keys += [(0, 9, 1, 0, 1)]     # a key that matches no record
currents = [(0, [], False), (0, [2], False), (0, [6], False), (0, [2, 2, 2], False),
            (0, [1, 1, 2, 2], False), (0, [5], False), (0, [3], True)]
cases = [(s, links, sw, None) for s, links, sw in topologies]
cases += [(s, links, sw, c) for c in cached_keys[1:] for s, links, sw in currents]
rows = [(case, autoconfig(*case)) for case in cases]
for _, r in rows:
    assert r["status"] == 0
seen = {tuple(r["pce2lce"]) for _, r in rows}

# (d) GRCE word conversion, through _nv039739rm with record 0's raw GRCE words patched.
grce_inputs = [0, 1, 3, 5, 7, 0xE, 0xF, 0x10, 0x1F, 0x2F, 0xFF, 0x8000000F, 0xFFFFFFFF]
grce_pairs = []
rec0_grce = DATA + TABLE_OFFSET + 0x70
for i in range(0, len(grce_inputs), 2):
    pair = (grce_inputs[i], grce_inputs[(i + 1) % len(grce_inputs)])
    uc.mem_write(rec0_grce, struct.pack("<II", *pair))
    out = autoconfig(0, [], False, None)["grce"]
    grce_pairs += list(zip(pair, out))
uc.mem_write(rec0_grce, struct.pack("<II", *records[0]["grce"]))
grce_vectors = sorted(set(grce_pairs))


def rs_key(key):
    s, m, y, w, p = key
    return f"({s},{m},{str(bool(y)).lower()},{str(bool(w)).lower()},{p})"


def hexs(words):
    return "[" + ",".join(f"{w:#x}" for w in words) + "]"


lines = [
    "// Generated by tools/check_ce_autoconfig_binary.py from the original 580.178.04 data and",
    "// instructions (_nv039739rm, _nv039743rm, _nv039709rm); do not edit.",
    "// Keys are (sysmem_links, max_links_per_peer, symmetric, switch_config, num_peers).",
    "#[rustfmt::skip]",
    "#[allow(clippy::type_complexity)]",
    "const ORACLE_RECORDS:&[(u32,u32,u32,bool,bool,[u32;9],[u32;2],u32)]=&[",
]
for r in records:
    lines.append(f"({r['sysmem']},{r['max_links']},{r['peers']},{str(bool(r['sym'])).lower()},"
                 f"{str(bool(r['switch'])).lower()},{hexs(r['pce2lce'])},{hexs(r['grce'])},{r['expose']:#x}),")
lines += ["];", "/// Matcher: key -> record index (-1 = no match), its expose mask.", "#[rustfmt::skip]",
          "const ORACLE_MATCH:&[((u32,u32,bool,bool,u32),i32,u32)]=&["]
for key, idx, expose in matches:
    lines.append(f"({rs_key(key)},{idx},{expose:#x}),")
lines += ["];",
          "/// End to end: (sysmem_links, peer link counts, switch_config, cached key) ->",
          "/// (status, pce2lce, GRCE words, expose, key stored in the cache, HAL +0x190 calls).",
          "#[rustfmt::skip]",
          "#[allow(clippy::type_complexity)]",
          "const ORACLE_AUTOCONFIG:&[((u32,&[u32],bool,Option<(u32,u32,bool,bool,u32)>),"
          "(u32,[u32;9],[u32;2],u32,(u32,u32,bool,bool,u32),u32))]=&["]
for (s, links, sw, cached), r in rows:
    c = "None" if cached is None else f"Some({rs_key(cached)})"
    lines.append(f"(({s},&[{','.join(map(str, links))}],{str(sw).lower()},{c}),"
                 f"({r['status']},{hexs(r['pce2lce'])},{hexs(r['grce'])},{r['expose']:#x},"
                 f"{rs_key(r['stored'])},{r['hal190']})),")
lines += ["];", "/// Raw GRCE table word -> register word written by _nv039739rm.", "#[rustfmt::skip]",
          "const ORACLE_GRCE_WORD:&[(u32,u32)]=&["]
lines += [f"({raw:#x},{word:#x})," for raw, word in grce_vectors]
lines.append("];")
generated = "\n".join(lines) + "\n"
report = json.dumps({
    "passed": True,
    "artifact_sha256": hashlib.sha256(BINARY.read_bytes()).hexdigest(),
    "table": {"section": ".data", "offset": hex(TABLE_OFFSET), "record_size": hex(RECORD_SIZE),
              "records": RECORDS, "sha256": TABLE_SHA256},
    "functions": REAL,
    "records": records,
    "matcher_keys": len(matches),
    "autoconfig_cases": len(rows),
    "distinct_pce2lce_outputs": len(seen),
    "grce_word_vectors": len(grce_vectors),
    "scope": "Original table bytes and original _nv039739rm/_nv039743rm/_nv039709rm and topology helper "
             "instructions in Unicorn on synthetic GPU/KernelNvlink objects. Stubbed: allocator (zero-filled), "
             "memset, attached-GPU enumeration, GPU lookup, topology cache lookup/store, logging, free, HAL +0x190. "
             "No GPU or native driver execution.",
}, indent=2) + "\n"
if options.check:
    assert DEST.read_text() == generated, "GV100 CE auto-config vectors differ from the original code"
    assert REPORT.read_text() == report, "GV100 CE auto-config report differs from the original code"
else:
    DEST.write_text(generated)
    REPORT.write_text(report)
print(f"{RECORDS} records, {len(matches)} matcher keys, {len(rows)} autoconfig cases, "
      f"{len(grce_vectors)} GRCE word vectors")
