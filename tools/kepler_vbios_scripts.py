#!/usr/bin/env python3
"""Walk the display output scripts of a GK104 VBIOS and report what they use.

Table layouts and instruction lengths follow nouveau subdev/bios/{bit,disp,
init,pll}.c (MIT). Reads the ROM only.
Usage: kepler_vbios_scripts.py ROM [--scripts | --post]

--scripts prints only the script offsets, for the runner's real-ROM test.
--post reports the cold-start (devinit) scripts instead: the BIT 'I' tables,
the extra script, each output's script 0 and the memory scripts that nouveau's
gk104_ram_init runs (subdev/fb/ramgk104.c, subdev/bios/{rammap,ramcfg}.c).
"""
import collections
import os
import struct
import sys

rom = open(sys.argv[1], "rb").read()


def u8(a):
    return rom[a]


def u16(a):
    return struct.unpack_from("<H", rom, a)[0]


def u32(a):
    return struct.unpack_from("<I", rom, a)[0]


BIT = rom.index(b"\xff\xb8BIT\x00")
TOKENS = {}
for i in range(u8(BIT + 10)):
    e = BIT + 12 + i * u8(BIT + 9)
    TOKENS[chr(u8(e))] = (u8(e + 1), u16(e + 2), u16(e + 4))


def fixed(n):
    return lambda o: n


def counted(base, at, each=1):
    return lambda o: base + each * u8(o + at)


def ram_groups():
    """Columns of a RAM-restricted table (BIT 'M', nvbios_ramcfg_count)."""
    ver, length, data = TOKENS["M"]
    if ver == 1 and length >= 5:
        return u8(data + 2)
    return u8(data) if ver == 2 and length >= 3 else 0


# opcode: (name, length)
OPS = {
    0x32: ("io_restrict_prog", counted(11, 6, 4)), 0x33: ("repeat", fixed(2)),
    0x34: ("io_restrict_pll", counted(12, 7, 2)), 0x36: ("end_repeat", fixed(1)),
    0x37: ("copy", fixed(11)), 0x38: ("not", fixed(1)),
    0x39: ("io_flag_condition", fixed(2)),
    0x3a: ("generic_condition",
           lambda o: 3 if u8(o + 1) in (0, 1, 2, 5, 7) else 3 + u8(o + 2)),
    0x3b: ("io_mask_or", fixed(2)), 0x3c: ("io_or", fixed(2)),
    0x47: ("andn_reg", fixed(9)), 0x48: ("or_reg", fixed(9)),
    0x49: ("idx_addr_latched", counted(18, 17, 2)),
    0x4a: ("io_restrict_pll2", counted(11, 6, 4)), 0x4b: ("pll2", fixed(9)),
    0x4c: ("i2c_byte", counted(4, 3, 3)), 0x4d: ("zm_i2c_byte", counted(4, 3, 2)),
    0x4e: ("zm_i2c", counted(4, 3)), 0x4f: ("tmds", fixed(5)),
    0x50: ("zm_tmds_group", counted(3, 2, 2)),
    0x51: ("cr_idx_adr_latch", counted(5, 4)), 0x52: ("cr", fixed(4)),
    0x53: ("zm_cr", fixed(3)), 0x54: ("zm_cr_group", counted(2, 1, 2)),
    0x56: ("condition_time", fixed(3)), 0x57: ("ltime", fixed(3)),
    0x58: ("zm_reg_sequence", counted(6, 5, 4)), 0x59: ("pll_indirect", fixed(7)),
    0x5a: ("zm_reg_indirect", fixed(7)), 0x5b: ("sub_direct", fixed(3)),
    0x5c: ("jump", fixed(3)), 0x5e: ("i2c_if", fixed(6)),
    0x5f: ("copy_nv_reg", fixed(22)), 0x62: ("zm_index_io", fixed(5)),
    0x63: ("compute_mem", fixed(1)), 0x65: ("reset", fixed(13)),
    0x66: ("configure_mem", fixed(1)), 0x67: ("configure_clk", fixed(1)),
    0x68: ("configure_preinit", fixed(1)), 0x69: ("io", fixed(5)),
    0x6b: ("sub", fixed(2)), 0x6d: ("ram_condition", fixed(3)),
    0x6e: ("nv_reg", fixed(13)), 0x6f: ("macro", fixed(2)),
    0x71: ("done", fixed(1)), 0x72: ("resume", fixed(1)),
    0x73: ("strap_condition", fixed(9)), 0x74: ("time", fixed(3)),
    0x75: ("condition", fixed(2)), 0x76: ("io_condition", fixed(2)),
    0x77: ("zm_reg16", fixed(7)), 0x78: ("index_io", fixed(6)),
    0x79: ("pll", fixed(7)), 0x7a: ("zm_reg", fixed(9)),
    0x8c: ("reset_begun", fixed(1)), 0x8d: ("reset_end", fixed(1)),
    0x87: ("ram_restrict_pll", lambda o: 2 + 4 * ram_groups()),
    0x8e: ("gpio", fixed(1)),
    0x8f: ("ram_restrict_zm_reg_group",
           lambda o: 7 + u8(o + 6) * ram_groups() * 4), 0x90: ("copy_zm_reg", fixed(9)),
    0x91: ("zm_reg_group", counted(6, 5, 4)), 0x92: ("reserved", fixed(1)),
    0x97: ("zm_mask_add", fixed(13)), 0x98: ("auxch", counted(6, 5, 2)),
    0x99: ("zm_auxch", counted(6, 5)), 0x9a: ("i2c_long_if", fixed(7)),
    0xa9: ("gpio_ne", counted(2, 1)), 0xaa: ("reserved_aa", fixed(4)),
}


starts = set()


def walk(start):
    """All instructions reachable from `start`: {offset: opcode}, plus problems."""
    starts.add(start)
    seen, problems, todo = {}, [], [start]
    while todo:
        o = todo.pop()
        while o and o not in seen:
            op = u8(o)
            if op not in OPS:
                problems.append(f"unhandled opcode 0x{op:02x} at 0x{o:04x}")
                break
            seen[o] = op
            if op == 0x71:
                break
            if op == 0x5b:
                todo.append(u16(o + 1))
            if op == 0x6b:
                table = u16(TOKENS["I"][2])
                todo.append(u16(table + 2 * u8(o + 1)))
            if op == 0x5c:
                todo.append(u16(o + 1))  # taken; also fall through (not taken)
            o += OPS[op][1](o)
    return seen, problems


# What src/nvidia/src/gpu/gk104_vbios_script.rs runs today.
RUNNER = {0x3a, 0x52, 0x56, 0x58, 0x5b, 0x5f, 0x6e, 0x71, 0x72, 0x74, 0x75,
          0x7a, 0x98}


def post_report():
    """Everything a cold card runs, in order, and what the runner lacks."""
    init = TOKENS["I"][2]
    scripts = []
    for n in range(64):
        start = u16(u16(init) + 2 * n)
        if not start:
            break
        scripts.append((f"init {n}", start))
    if TOKENS["I"][1] >= 16 and u16(init + 14):
        scripts.append(("extra", u16(init + 14)))
    table = u16(TOKENS["U"][2])
    for n in range(u8(table + 3)):
        outp = u16(table + u8(table + 1) + n * u8(table + 2))
        if outp and u16(outp + 6):
            scripts.append((f"output {n} script 0", u16(outp + 6)))
    rammap = u32(TOKENS["P"][2] + 4)
    print(f"rammap table at 0x{rammap:x}: version {u8(rammap):#x}, "
          f"header {u8(rammap + 1)} bytes")
    if u8(rammap + 1) >= 0x15:
        count, data = u8(rammap + 0x14), u32(rammap + 0x10)
        for n in range(count):
            scripts.append((f"memory {n}", u32(data + 4 * n)))
    print(f"RAM strap groups: {ram_groups()}")
    merged, bad = {}, []
    for name, start in scripts:
        seen, problems = walk(start)
        bad += problems
        merged.update(seen)
        missing = sorted({f"{op:02x} {OPS[op][0]}" for op in seen.values()
                          if op not in RUNNER})
        print(f"{name:20} 0x{start:05x} {len(seen):4} instructions; "
              f"missing: {', '.join(missing) or '-'}")
    missing = collections.Counter(op for op in merged.values() if op not in RUNNER)
    print(f"\n{len(merged)} distinct instructions, {len(missing)} opcodes missing:")
    for op, n in missing.most_common():
        print(f"  0x{op:02x} {OPS[op][0]:26} {n}")
    for text in sorted(set(bad)):
        print("PROBLEM", text)


if "--post" in sys.argv:
    post_report()
    sys.exit()

if "--scripts" in sys.argv:
    real_stdout, sys.stdout = sys.stdout, open(os.devnull, "w")

version, _, offset = TOKENS["U"]
table = u16(offset)
tver, thdr, tlen, tcnt, sub = (u8(table + i) for i in range(5))
print(f"BIT at 0x{BIT:x}; display table v{tver:#x} at 0x{table:x}, {tcnt} outputs")

total = collections.Counter()
registers = collections.Counter()
problems = []
everything = {}
for idx in range(tcnt):
    outp = u16(table + thdr + idx * tlen)
    if not outp:
        continue
    kind, mask = u16(outp), u32(outp + 2)
    scripts = {"script0": u16(outp + 6), "OffInt1": u16(outp + 8)}
    if sub >= 0x0c:
        scripts["OffInt2"] = u16(outp + 10)
    cfgs = []
    for c in range(u8(outp + 5)):
        cfg = outp + sub + c * 6
        proto, flags = u8(cfg), u8(cfg + 1)
        cfgs.append((proto, flags))
        for n, cmp in enumerate((u16(cfg + 2), u16(cfg + 4))):
            while cmp:
                khz10, script = u16(cmp), u16(cmp + 2)
                scripts[f"OnInt{n + 2} p{proto:02x}/f{flags} >={khz10 * 10}kHz"] = script
                if khz10 == 0:
                    break
                cmp += 4
    ops = {}
    for script in scripts.values():
        if script:
            seen, bad = walk(script)
            ops.update(seen)
            problems += bad
    everything.update(ops)
    print(f"output {idx}: type 0x{kind:04x} mask 0x{mask:08x}, "
          f"{sum(1 for s in scripts.values() if s)} script refs, "
          f"{len(set(ops.values()))} distinct opcodes, {len(ops)} instructions")

# DisplayPort info table (BIT 'd'): link training scripts and per-rate scripts.
dp = u16(TOKENS["d"][2])
dver, dhdr, dlen, dcnt = (u8(dp + i) for i in range(4))
print(f"\nDisplayPort table v{dver:#x} at 0x{dp:x}, {dcnt} outputs")
for idx in range(dcnt):
    outp = u16(dp + dhdr + idx * dlen)
    if not outp:
        continue
    if dver >= 0x40:
        lnkcmp = u16(outp + 9)
        scripts = [u16(outp + at) for at in (5, 7, 11, 13, 15)]
    else:
        size = u8(dp + 5)
        scripts = [u16(outp + at) for at in (6, 8, 12, 14, 16) if at + 2 <= size]
        lnkcmp = u16(outp + 10) if size >= 12 else 0
    while lnkcmp:
        if dver < 0x30:
            key, script, step = u16(lnkcmp), u16(lnkcmp + 2), 4
        else:
            key, script, step = u8(lnkcmp), u16(lnkcmp + 1), 3
        scripts.append(script)
        # nouveau stops at the first key the rate reaches; the lowest DP rate
        # (RBR, code 6 or 1620 MHz) therefore ends the list.
        if key <= (6 * 2700 if dver < 0x30 else 6):
            break
        lnkcmp += step
    ops = {}
    for script in scripts:
        if script:
            seen, bad = walk(script)
            ops.update(seen)
            problems += bad
    everything.update(ops)
    print(f"  dp {idx}: type 0x{u16(outp):04x} mask 0x{u16(outp + 2):04x}, "
          f"{sum(1 for x in scripts if x)} script refs, "
          f"{len(set(ops.values()))} distinct opcodes, {len(ops)} instructions")

for o, op in everything.items():
    total[op] += 1
    if op in (0x47, 0x48, 0x6e, 0x7a, 0x91, 0x97, 0x77):
        registers[u32(o + 1)] += 1
    elif op == 0x90:
        # COPY_ZM_REG: the source is at +1, the destination (written) at +5.
        registers[u32(o + 5)] += 1
    elif op == 0x58:
        # ZM_REG_SEQUENCE: one write per value, to base, base+4, ...
        for i in range(u8(o + 5)):
            registers[u32(o + 1) + 4 * i] += 1

print(f"\n{len(total)} distinct opcodes in {sum(total.values())} instructions:")
for op, n in sorted(total.items(), key=lambda kv: -kv[1]):
    print(f"  0x{op:02x} {OPS[op][0]:20} {n}")
print("\nregisters written by address-immediate opcodes:")
print("  " + " ".join(f"{r:#08x}x{n}" for r, n in sorted(registers.items())))
for p in sorted(set(problems))[:10]:
    print("PROBLEM", p)

version, length, offset = TOKENS["C"]
pll = u32(offset) if version == 2 else u16(offset + 8)
ver, hdr, size, cnt = (u8(pll + i) for i in range(4))
print(f"\nPLL table v{ver:#x} at 0x{pll:x}, {cnt} entries of {size} bytes")
for i in range(cnt):
    e = pll + hdr + i * size
    kind, reg = u8(e), u32(e + 3)
    print(f"  type 0x{kind:02x} reg 0x{reg:06x}")

if "--scripts" in sys.argv:
    sys.stdout = real_stdout
    print(",".join(str(a) for a in sorted(starts)))
