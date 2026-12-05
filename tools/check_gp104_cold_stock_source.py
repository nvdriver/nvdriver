#!/usr/bin/env python3
"""Replay the exact stock VBIOS DEVINIT producer on the physical P104 PROM."""

import argparse
import gzip
import json
from pathlib import Path
import struct

from check_gp104_cold_stock_loader import digest, require, verify
from rmapi_binary_emulator import BASES, Emulator


def stock_signature(capture):
    """Distinguish the physical POST sequence from the older GV100 query."""
    selected = {}
    between = []
    offsets = {0x1594, 0x2240C, 0x100CE0, 0x10A1C0, 0x10A1C4}
    with gzip.open(capture / "mmiotrace.txt.gz", "rt") as source:
        for index, line in enumerate(source, 1):
            if index > 110577:
                break
            if index < 107710:
                continue
            fields = line.split()
            if fields[0] not in ("R", "W"):
                continue
            reg = int(fields[4], 16) - 0xFD000000
            value = int(fields[5], 16)
            if index in (107712, 107713, 110468, 110469, 110577):
                selected[index] = (fields[0], reg, value)
            if 110468 < index <= 110577 and reg in offsets:
                between.append((index, fields[0], reg, value))
    require(selected == {
        107712: ("W", 0x1100, 0xE), 107713: ("W", 0x9084, 0),
        110468: ("W", 0x10A004, 0x10), 110469: ("R", 0x2240C, 2),
        110577: ("R", 0x100CE0, 0x208),
    }, "early writes or HALTED-to-POST order changed")
    require(between == [(110469, "R", 0x2240C, 2), (110577, "R", 0x100CE0, 0x208)],
            "unexpected scratch 5 or DMEM reply activity before CSTATUS")


def replay(rom, physical_desc):
    emu = Emulator()
    # Resolve actual x86 call rel32 instructions after ELF relocation.
    calls = {
        0x263AE1: "_nv000287rm", 0x25B6B6: "_nv000288rm", 0x26A3AA: "_nv000286rm",
        0x2AB486: "_nv059907rm", 0x2AB49F: "_nv059907rm",
        0x2AB4D1: "_nv043738rm", 0x2AB567: "_nv043738rm",
        0x2AB1E2: "_nv043721rm", 0x2AB1F9: "_nv043721rm",
        0x605287: "_nv000283rm", 0xD6EC53: "_nv000283rm",
    }
    for offset, symbol in calls.items():
        pc = BASES[".text"] + offset
        opcode, displacement = struct.unpack("<Bi", emu.read(pc, 5))
        require(opcode == 0xE8 and pc + 5 + displacement == emu.address_of(symbol),
                f"unexpected direct call at {offset:#x}")

    chip = emu.allocate(0x100)
    vbios = emu.allocate(0x2000)
    pmu = emu.allocate(0x2000)
    gpu = emu.allocate(0x7000)

    def slot(obj, offset):
        return emu.function_at(emu.q(obj + offset))

    # Actual stock tables, evaluated from the same relocated object at
    # each selector, including the negative control from the GV100 report.
    bindings = {}
    for selector in (0x23, 0x1F):
        emu.wd(chip + 0x10, selector)
        emu.call("_nv006018rm", vbios, chip)
        bindings[hex(selector)] = {hex(offset): slot(vbios, offset) for offset in (0x138, 0x180, 0x188)}
    require(bindings == {
        "0x1f": {"0x138": "_nv060150rm", "0x180": "_nv060146rm", "0x188": "_nv059893rm"},
        "0x23": {"0x138": "_nv060152rm", "0x180": "_nv060146rm", "0x188": "_nv059895rm"},
    }, "unexpected stock VBIOS bindings")
    require(emu.call(emu.q(vbios + 0x138), gpu, vbios) == 0,
            "GP104 optional VBIOS query callback did not return zero")

    emu.call("_nv006035rm", pmu, chip, 0)
    pmu_bindings = {hex(offset): slot(pmu, offset) for offset in (0x2E0, 0x310, 0x370)}
    require(pmu_bindings == {"0x2e0": "_nv052043rm", "0x310": "_nv051954rm", "0x370": "_nv052066rm"},
            "unexpected stock PMU bindings")

    writes = []
    mmio_write = emu.install("_nv053912rm", lambda a: writes.append((a[3], a[4])) or 0)
    emu.call("_nv031068rm", gpu)
    emu.cpu.hook_del(mmio_write)
    require(writes == [(0x1100, 0xE), (0x9084, 0)], "stock GPU+0x780 signature changed")

    # verify() pins exact ROM bytes. For this ROM, the +0xf200 EFI
    # image is 0x10800 bytes and is absent from the logical ROM view.
    logical_rom = rom[:0xF200] + rom[0x1FA00:]
    bit = logical_rom.index(b"\xff\xb8BIT\0")
    entries = [bit + logical_rom[bit + 8] + i * logical_rom[bit + 9]
               for i in range(logical_rom[bit + 10])]
    p_entry, = [e for e in entries if logical_rom[e:e + 2] == b"p\x02"]
    token, = struct.unpack_from("<H", logical_rom, p_entry + 4)
    table, = struct.unpack_from("<I", logical_rom, token)
    entries = [table + logical_rom[table + 1] + i * logical_rom[table + 2]
               for i in range(logical_rom[table + 3])]
    loader_entry, = [e for e in entries if logical_rom[e:e + 2] == b"\x04\x01"]
    descriptor, = struct.unpack_from("<I", logical_rom, loader_entry + 2)
    require((table, descriptor) == (0xF2E4, 0x18D20), "unexpected board ROM DEVINIT selection")

    shadow = emu.allocate(len(logical_rom))
    emu.write(shadow, logical_rom)
    emu.wq(vbios + 0x2E8, shadow)
    emu.wd(vbios + 0x2F0, len(logical_rom))
    emu.wq(gpu + 0x20C8, vbios)
    emu.install("_nv049086rm", lambda _: gpu)  # object lookup into the local fixture
    emu.install("_nv005245rm", lambda args: args[0])  # object cast
    emu.install("_nv047869rm", lambda _: 0)  # logging
    emu.install("_nv046745rm", lambda _: 0)
    # _nv013474rm+0x118 selects this format for the v1 0x30-byte descriptor.
    require(emu.call("_nv000287rm", gpu, vbios, descriptor, 0x30, BASES[".rodata"] + 0x4C4A55D, 1) == 0,
            "original ROM parser refused the exact P104 descriptor")

    # Record actual copy destinations/sources observed during _nv000288rm.
    # Only the OS allocation, copy, and mapping primitives are fixtures.
    maps = {}
    copies = []

    def alloc(args):
        md = emu.allocate(0x100)
        cpu = emu.allocate(args[2], fill=0xA5)
        emu.wq(args[0], md)
        emu.wq(md + 0x30, args[2])
        maps[md] = (cpu, args[2], 0x200000000 + len(maps) * 0x10000)
        return 0

    def map_cpu(args):
        cpu, size, _ = maps[args[0]]
        require(args[2] == size and emu.d(args[0] + 0xA0) == 0xA6, "unexpected mapping request")
        emu.wq(args[5], cpu)
        emu.wq(emu.stack_argument(0), 0)
        return 0

    def copy_bytes(args):
        dst, src, count = args[:3]
        copies.append((dst, src - shadow, count))
        emu.write(dst, emu.read(src, count))
        return dst

    emu.install("_nv043742rm", lambda _: 0)
    emu.install("_nv043694rm", alloc)
    emu.install("_nv043691rm", lambda _: 0)
    emu.install("_nv043738rm", map_cpu)
    emu.install("_nv043772rm", lambda _: 0)
    emu.install("os_mem_set", lambda a: emu.write(a[0], bytes([a[1] & 255]) * a[2]) or a[0])
    emu.install("os_mem_copy", copy_bytes)
    require(emu.call("_nv000288rm", gpu, vbios) == 0, "original packer failed")
    code_md, data_md = (emu.q(vbios + slot) for slot in (0x1670, 0x1678))
    code, code_size, code_fixture = maps[code_md]
    data, data_size, data_fixture = maps[data_md]
    require((code_size, data_size) == (0x3E00, 0x5400), "unexpected DEVINIT allocation lengths")
    require(copies == [(code, 0x18D50, 0x3D30), (data, 0x1CA80, 0x500),
                       (data + 0x500, 0x4972, 0x600), (data + 0xB00, 0x8453, 0x48CD)],
            "unexpected source or destination of original ROM copy")
    code_bytes, data_bytes = emu.read(code, code_size), emu.read(data, data_size)
    # App 3 boot status at DMEM+0x2f0 is cleared in the shadow before copying.
    expected_dmem = bytearray(logical_rom[0x1CA80:0x1CF80])
    expected_dmem[0x2F8:0x2FC] = bytes(4)
    expected_data = expected_dmem + logical_rom[0x4972:0x4F72] + logical_rom[0x8453:0xCD20]
    require(code_bytes == logical_rom[0x18D50:0x1CA80].ljust(code_size, b"\0")
            and data_bytes == expected_data.ljust(data_size, b"\0"), "packed buffers differ from ROM slices")

    pmu_sub = emu.allocate(0x40)
    emu.wq(pmu_sub + 0x18, emu.allocate(0x700))
    emu.wq(pmu + 0x200, pmu_sub)
    emu.wq(gpu + 0x2120, pmu)
    emu.wq(gpu + 0x22C0, emu.allocate(0x200))
    emu.install("_nv043721rm", lambda a: maps[a[0]][2])
    emu.install("_nv051954rm", lambda _: 0)
    emu.install("_nv031121rm", lambda a: int(a[1] == 2))
    emu.wq(gpu + 0x608, emu.address_of("_nv031121rm"))
    launch_args, descriptors = [], []

    def observe_launch(args):
        launch_args.extend(args[3:6] + [emu.stack_argument(i) for i in range(5)])
        signature = struct.unpack("<4I", emu.read(args[2] + 0x10, 0x10))
        require(signature == tuple(int(word, 16) for word in physical_desc["signature"]),
                "original signature fields differ from hardware")
        descriptors.append(struct.unpack("<I Q 5I Q I", emu.read(args[2] + 0x20, 0x2C)))
        return 0

    emu.install("_nv052043rm", observe_launch)
    require(emu.call("_nv000286rm", gpu, vbios) == 0
            and launch_args == [4, 1, 1, 0, 1, 0xB, 0, 0], "unexpected original launch call")
    fields = ("ctxDma", "nonSecureCodeOff", "nonSecureCodeSize", "secureCodeOff",
              "secureCodeSize", "codeEntryPoint", "dataSize")
    want = tuple(int(physical_desc[k], 16) if isinstance(physical_desc[k], str)
                 else physical_desc[k] for k in fields)
    ctx, code_dma, *layout, data_dma, size = descriptors[0]
    require((code_dma, data_dma) == (code_fixture, data_fixture)
            and (ctx, *layout, size) == want, "original initialized descriptor fields differ from hardware")
    return {
        "calls": {hex(offset): symbol for offset, symbol in calls.items()},
        "vbios_bindings": bindings, "pmu_bindings_0x1f": pmu_bindings, "launch_args": launch_args,
        "code_size": hex(code_size), "code_sha256": digest(code_bytes),
        "data_size": hex(data_size), "data_sha256": digest(data_bytes),
        "physical_dma_bytes_sampled": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--rom", type=Path, required=True)
    parser.add_argument("--stock-object", type=Path, required=True)
    args = parser.parse_args()
    evidence = verify(args.capture, args.rom, args.stock_object)
    stock_signature(args.capture)
    print(json.dumps(replay(args.rom.read_bytes(), evidence["dmem_descriptor"]), indent=2))


if __name__ == "__main__":
    main()
