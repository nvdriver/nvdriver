#!/usr/bin/env python3
"""Unicorn binary oracle for the 6 GP10x class-database stock helpers in class_db_gp104.rs.

Executes original 580.178.04 `nv-kernel.o_binary` machine code under Unicorn (read-only)
and verifies every returned table pointer, element count, `.rodata` descriptor payload,
cross-chip ordering invariant, `gp10x-class-lists.txt` / `gp104-rm-enumeration.txt`
fixture equivalence, ABI register/frame preservation, memory protections, and negative
self-probes. Does not read, compile, or execute Rust code, and touches no hardware.

Covered symbols (6 of 6 previously uncovered `_nv*rm` symbols in
`src/nvidia/src/rmapi/providers/class_db_gp104.rs`, plus shared base `_nv030557rm`):
  - _nv030663rm (0x0e840, 18 B): GP102/GP104 extra class-ID list (`u32[1]` @ `.rodata+0x21560`)
  - _nv030504rm (0x0e860, 18 B): GP102/GP104 descriptor table (`(u32,u32)[64]` @ `.rodata+0x21360`)
  - _nv030664rm (0x0e880, 18 B): GP106/GP107 extra class-ID list (`u32[1]` @ `.rodata+0x21350`)
  - _nv030505rm (0x0e8a0, 18 B): GP106/GP107 descriptor table (`(u32,u32)[62]` @ `.rodata+0x21160`)
  - _nv030665rm (0x0e8c0, 18 B): GP108 extra class-ID list (`u32[1]` @ `.rodata+0x21148`)
  - _nv030506rm (0x0e8e0, 18 B): GP108 descriptor table (`(u32,u32)[61]` @ `.rodata+0x20f60`)
  - _nv030557rm (0x0e6e0, 18 B): shared GP10x base class-ID list (`u32[54]` @ `.rodata+0x21de0`;
    already hooked in `check_gpu_engine_set_helpers_binary.py`, executed live here to assemble
    the full stock GP10x tables)

Every runtime check uses explicit helpers raising `AssertionError` (no bare `assert`), so
behavior is identical under `python3`, `python3 -O`, and `python3 -OO`.
"""

from __future__ import annotations

import argparse
import bisect
import struct
import sys
import tempfile
from pathlib import Path
from typing import NamedTuple

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402
from _stock_oracle import DATA, RODATA, STACK, STOP, TEXT, StockOracle  # noqa: E402

R_X86_64_32S = 11
RELOC_OFFSET_IN_GETTER = 0x0D
OUT_PTR = DATA + 0x1000
GUARD_BEFORE = 0x20
GUARD_AFTER = 0x20
GUARD_BYTE = 0xA5
RSP_INIT = STACK + 0xFFC8
RBP_INIT = STACK + 0x8000
SW_ENGINE_DESC = 0x7EF3CB00
ENG_INVALID = 0xB33B1500
ENG_COPY = 0x793CEB00
ENG_NVENC = 0xE97B6C00
ENG_ECC = 0x7FAFF100

CALLEE_SAVED_SENTINELS = (
    ("rbx", 0x91A2B3C4D5E6F701),
    ("r12", 0xA2B3C4D5E6F70812),
    ("r13", 0xB3C4D5E6F7081923),
    ("r14", 0xC4D5E6F708192A34),
    ("r15", 0xD5E6F708192A3B45),
)
UNUSED_PGPU_SENTINEL = 0xE6F708192A3B4C56

# Map NV2080_CTRL_GPU_GET_ENGINES_V2 / class-list fixture engine type IDs to descriptors.
ENGINE_TYPE_TO_DESC: dict[int, int] = {
    0x01: 0xD334DF00, 0x02: 0xD334DF01,  # GR0, GR1 (absent)
    0x09: ENG_COPY + 0, 0x0A: ENG_COPY + 1, 0x0B: ENG_COPY + 2,
    0x0C: ENG_COPY + 3, 0x0D: ENG_COPY + 4, 0x0E: ENG_COPY + 5,
    0x13: 0x8F99E100, 0x1B: ENG_NVENC + 0, 0x1C: ENG_NVENC + 1, 0x1D: ENG_NVENC + 2,
    0x22: 0x95A6F500, 0x26: 0x28C40800, 0x27: 0xF3E15500, 0x29: 0xF3D72200,
    0x40: ENG_COPY + 0, 0x41: ENG_COPY + 1, 0x42: ENG_COPY + 2, 0x43: ENG_COPY + 3,
}


class TableSpec(NamedTuple):
    addr: int
    size: int
    rodata_off: int
    count: int
    entry_size: int  # 4 for u32 class IDs, 8 for (class, engine) descriptors


PINNED_TABLES: dict[str, TableSpec] = {
    "_nv030557rm": TableSpec(0x0E6E0, 18, 0x21DE0, 0x36, 4),
    "_nv030663rm": TableSpec(0x0E840, 18, 0x21560, 0x01, 4),
    "_nv030504rm": TableSpec(0x0E860, 18, 0x21360, 0x40, 8),
    "_nv030664rm": TableSpec(0x0E880, 18, 0x21350, 0x01, 4),
    "_nv030505rm": TableSpec(0x0E8A0, 18, 0x21160, 0x3E, 8),
    "_nv030665rm": TableSpec(0x0E8C0, 18, 0x21148, 0x01, 4),
    "_nv030506rm": TableSpec(0x0E8E0, 18, 0x20F60, 0x3D, 8),
}
ROOTS = tuple(PINNED_TABLES)

EXPECTED_BASE_CLASSES: tuple[int, ...] = (
    0x000F, 0x906F, 0x90CC, 0x0093, 0x83DE, 0x0090, 0x0100, 0x0101, 0xB1CC, 0xB2CC,
    0x900E, 0x0020, 0x0092, 0x0002, 0x0080, 0x0005, 0x0078, 0x007E, 0x0079, 0x90CE,
    0x0076, 0x00B1, 0x0082, 0x0083, 0x0081, 0x00C2, 0x003F, 0x003E, 0x0071, 0x0000,
    0x0041, 0x0001, 0x0004, 0x2081, 0x2082, 0x2080, 0x208F, 0x30F1, 0x00DB, 0x402C,
    0x9010, 0xA0BC, 0xA0BD, 0x0050, 0x90CD, 0x00C1, 0x00E0, 0x00FE, 0x90E8, 0x00DA,
    0xB297, 0x0091, 0x83DF, 0xC574,
)
EXPECTED_EXTRA_CLASSES: tuple[int, ...] = (0x90E0,)
EXPECTED_INVALID_RECORDS: tuple[tuple[int, int], ...] = (
    (0x00F2, ENG_INVALID), (0xB0CC, ENG_INVALID), (0x506F, ENG_INVALID),
)
GP106_OMITTED = ((0xC0E1, ENG_ECC), (0xC2B7, ENG_NVENC + 1))
GP108_OMITTED = ((0xC2B7, ENG_NVENC + 0),)
EXPECTED_GP104_ENUM_ENGINES: tuple[int, ...] = (0x01, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x13, 0x1B, 0x1C, 0x22, 0x26)
EXPECTED_GP104_DESCRIPTORS: list[tuple[int, int]] = [
    (0x9067, 0xF3E15500), (0x902D, 0xD334DF00), (0x90F1, 0x899E4800), (0x844C, 0xCC4C3100),
    (0x9072, 0x95A6F500), (0x90EC, 0xA576E200), (0x907F, 0xCC4C3100), (0x90E1, 0x7FAFF100),
    (0x90E7, 0x7EF3CB00), (0x90E6, 0x7EF3CB00), (0x9074, 0x95A6F500), (0x9096, 0x7FAFF100),
    (0xA0E1, 0x7FAFF100), (0xA0E0, 0x7EF3CB00), (0xC0E1, 0x7FAFF100), (0xC076, 0x95A6F500),
    (0x85B6, 0xF3D72200), (0x00F2, 0xB33B1500), (0xA06C, 0xF3E15500), (0xA080, 0x7EF3CB00),
    (0xA140, 0xD334DF00), (0xB069, 0xD334DF00), (0xB0CC, 0xB33B1500), (0xB6B9, 0x28C40800),
    (0x0060, 0x7EF3CB00), (0x0040, 0x95A6F500), (0x0070, 0x899E4800), (0x0073, 0x55952E00),
    (0x007D, 0x95A6F500), (0x506F, 0xB33B1500), (0x5080, 0x95A6F500), (0x50A0, 0x899E4800),
    (0x503B, 0xCC4C3100), (0x503C, 0xCC4C3100), (0x917A, 0x55952E00), (0x917B, 0x55952E00),
    (0x917E, 0x55952E00), (0x927C, 0x55952E00), (0x9571, 0x55952E00), (0x95A1, 0x28C40800),
    (0x9870, 0x55952E00), (0x987D, 0x55952E00), (0xA081, 0x7EF3CB00), (0xA082, 0x7EF3CB00),
    (0xA083, 0x7EF3CB00), (0xA084, 0x7EF3CB00), (0xC2B0, 0x8F99E100), (0xC2B7, 0xE97B6C00),
    (0xC2B7, 0xE97B6C01), (0xC197, 0xD334DF00), (0xC06F, 0xF3E15500), (0xC1C0, 0xD334DF00),
    (0xC0B5, 0x793CEB00), (0xC0B5, 0x793CEB01), (0xC0B5, 0x793CEB02), (0xC0B5, 0x793CEB03),
    (0xC0B5, 0x793CEB04), (0xC0B5, 0x793CEB05), (0xC1B5, 0x793CEB00), (0xC1B5, 0x793CEB01),
    (0xC1B5, 0x793CEB02), (0xC1B5, 0x793CEB03), (0xC572, 0xB0236500), (0x00DE, 0x7EF3CB00),
]


def _check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def _check_eq(actual, expected, label: str) -> None:
    if actual != expected:
        raise AssertionError(f"{label}: got {actual!r}, expected {expected!r}")


def _expect_raises(exc_type: type[BaseException], fn, label: str) -> None:
    try:
        fn()
    except exc_type:
        return
    raise AssertionError(f"{label}: expected {exc_type.__name__} to be raised")


def _validate_rodata_reloc(
    name: str,
    spec: TableSpec,
    rel_offset: int,
    kind: int,
    sym_name: str,
    sym_type: str,
    sym_shndx: int | str,
    sym_value: int,
    rodata_shndx: int,
    addend: int,
    rodata_len: int,
) -> None:
    _check_eq(rel_offset, RELOC_OFFSET_IN_GETTER, f"{name} reloc offset")
    _check_eq(kind, R_X86_64_32S, f"{name} reloc kind")
    _check_eq(sym_name, "", f"{name} reloc symbol name")
    _check_eq(sym_type, "STT_SECTION", f"{name} reloc symbol type")
    _check_eq(sym_shndx, rodata_shndx, f"{name} reloc symbol section")
    _check_eq(sym_value, 0, f"{name} reloc symbol st_value")
    _check_eq(addend, spec.rodata_off, f"{name} reloc addend")
    byte_len = spec.count * spec.entry_size
    _check(0 <= addend and addend + byte_len <= rodata_len, f"{name} .rodata span out of bounds")


def _verify_elf(binary_path: Path) -> None:
    from elftools.elf.elffile import ELFFile

    with binary_path.open("rb") as stream:
        elf = ELFFile(stream)
        text_sec = elf.get_section_by_name(".text")
        rodata_sec = elf.get_section_by_name(".rodata")
        symtab = elf.get_section_by_name(".symtab")
        rela_text = elf.get_section_by_name(".rela.text")
        _check(all(s is not None for s in (text_sec, rodata_sec, symtab, rela_text)), "missing ELF sections")
        text_shndx = elf.get_section_index(".text")
        rodata_shndx = elf.get_section_index(".rodata")
        rodata_len = len(rodata_sec.data())
        symbols = list(symtab.iter_symbols())
        matches: dict[str, list] = {name: [] for name in PINNED_TABLES}
        for sym in symbols:
            if sym.name in matches:
                matches[sym.name].append(sym)
        relas = sorted(
            (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
            for r in rela_text.iter_relocations()
        )
        rela_offsets = [r[0] for r in relas]
        for name, spec in PINNED_TABLES.items():
            found = matches[name]
            _check_eq(len(found), 1, f"{name} symbol count")
            sym = found[0]
            _check_eq(sym["st_shndx"], text_shndx, f"{name} section")
            _check_eq(sym["st_value"], spec.addr, f"{name} st_value")
            _check_eq(sym["st_size"], spec.size, f"{name} st_size")
            _check_eq(sym["st_info"]["type"], "STT_FUNC", f"{name} st_info.type")
            _check_eq(sym["st_info"]["bind"], "STB_LOCAL", f"{name} st_info.bind")
            fn_relas = relas[
                bisect.bisect_left(rela_offsets, spec.addr) : bisect.bisect_left(rela_offsets, spec.addr + spec.size)
            ]
            _check_eq(len(fn_relas), 1, f"{name} relocation count")
            r_off, r_kind, r_sym_idx, r_addend = fn_relas[0]
            target = symbols[r_sym_idx]
            _validate_rodata_reloc(
                name, spec, r_off - spec.addr, r_kind, target.name, target["st_info"]["type"],
                target["st_shndx"], target["st_value"], rodata_shndx, r_addend, rodata_len,
            )


def _verify_call_state(
    name: str,
    rip: int,
    rsp: int,
    rbp: int,
    rax: int,
    saved: dict[str, int],
    guard_window: bytes,
    expected_ptr: int,
    expected_count: int,
) -> None:
    _check_eq(rip, STOP, f"{name} RIP")
    _check_eq(rsp, RSP_INIT + 8, f"{name} RSP")
    _check_eq(rbp, RBP_INIT, f"{name} RBP")
    for reg_name, sentinel in CALLEE_SAVED_SENTINELS:
        _check_eq(saved[reg_name], sentinel, f"{name} callee-saved {reg_name}")
    _check_eq(rax, expected_ptr, f"{name} full 64-bit RAX")
    _check_eq(len(guard_window), GUARD_BEFORE + 4 + GUARD_AFTER, f"{name} guard window length")
    expected_guard_before = bytes([GUARD_BYTE]) * GUARD_BEFORE
    expected_guard_after = bytes([GUARD_BYTE]) * GUARD_AFTER
    _check_eq(guard_window[:GUARD_BEFORE], expected_guard_before, f"{name} guard before out_ptr")
    actual_count = struct.unpack_from("<I", guard_window, GUARD_BEFORE)[0]
    _check_eq(actual_count, expected_count, f"{name} *p_count")
    _check_eq(guard_window[GUARD_BEFORE + 4 :], expected_guard_after, f"{name} guard after out_ptr")


def _class_list_from_records(records: list[tuple[int, int]], eng_filter: int | None = None) -> list[int]:
    out: list[int] = []
    previous = 0
    for cls, eng in records:
        if cls == 0xFFFFFFFF or eng == ENG_INVALID:
            continue
        if eng_filter is not None and eng != eng_filter:
            continue
        if cls == previous:
            continue
        out.append(cls)
        previous = cls
    return out


def _check_fixture_file(path: Path, chip_records: dict[str, list[tuple[int, int]]], enum_path: Path) -> None:
    checked_list_lines = 0
    checked_eng_lines = 0
    seen_keys: set[tuple] = set()
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        boot0, _pci_dev, cmd = parts[0], parts[1], parts[2]
        _check(boot0 in chip_records, f"unexpected boot0 {boot0} in {path.name}")
        records = chip_records[boot0]
        if cmd == "800292":
            key: tuple = (boot0, cmd)
            _check(key not in seen_keys, f"duplicate key {key} in {path.name}")
            seen_keys.add(key)
            count = int(parts[3], 16)
            expected = [int(w, 16) for w in parts[4:]]
            _check_eq(count, len(expected), f"{path.name} {boot0} 800292 count")
            _check_eq(_class_list_from_records(records), expected, f"{path.name} {boot0} 800292 classes")
            checked_list_lines += 1
        elif cmd == "20800124":
            eng_type = int(parts[3], 16)
            key = (boot0, cmd, eng_type)
            _check(key not in seen_keys, f"duplicate key {key} in {path.name}")
            seen_keys.add(key)
            _check(eng_type in ENGINE_TYPE_TO_DESC, f"unknown engine type {eng_type:#x} in {path.name}")
            expected = [int(w, 16) for w in parts[4:]]
            _check_eq(_class_list_from_records(records, ENGINE_TYPE_TO_DESC[eng_type]), expected, f"{path.name} {boot0} eng {eng_type:#x}")
            checked_eng_lines += 1
        else:
            raise AssertionError(f"unexpected cmd {cmd} in {path.name}")
    _check_eq(checked_list_lines, 4, f"{path.name} 800292 line count")
    _check_eq(checked_eng_lines, 80, f"{path.name} 20800124 line count")

    checked_enum: set[str] = set()
    for raw in enum_path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        cmd = parts[0]
        _check(cmd not in checked_enum, f"duplicate cmd {cmd} in {enum_path.name}")
        checked_enum.add(cmd)
        if cmd == "800292":
            count = int(parts[1], 16)
            expected = [int(w, 16) for w in parts[2:]]
            _check_eq(count, len(expected), f"{enum_path.name} 800292 count")
            _check_eq(_class_list_from_records(chip_records["132000a1"]), expected, f"{enum_path.name} 800292 classes")
        elif cmd == "20800170":
            count = int(parts[1], 16)
            engines = tuple(int(w, 16) for w in parts[2:])
            _check_eq(count, len(engines), f"{enum_path.name} 20800170 count")
            _check_eq(engines, EXPECTED_GP104_ENUM_ENGINES, f"{enum_path.name} 20800170 engines")
        else:
            raise AssertionError(f"unexpected cmd {cmd} in {enum_path.name}")
    _check_eq(checked_enum, {"800292", "20800170"}, f"{enum_path.name} command set")


class ClassDbOracle(StockOracle):
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import UC_PROT_EXEC, UC_PROT_READ, UC_PROT_WRITE
        from unicorn.x86_const import (
            UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15, UC_X86_REG_RBX,
        )

        self._saved_regs = (
            ("rbx", UC_X86_REG_RBX), ("r12", UC_X86_REG_R12), ("r13", UC_X86_REG_R13),
            ("r14", UC_X86_REG_R14), ("r15", UC_X86_REG_R15),
        )
        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            self._text_map_size = (len(elf.get_section_by_name(".text").data()) + 4095) & ~4095
            self._rodata_map_size = (len(elf.get_section_by_name(".rodata").data()) + 4095) & ~4095
        super().__init__(binary_path, ROOTS, (), ())
        self.cpu.mem_protect(TEXT, self._text_map_size, UC_PROT_READ | UC_PROT_EXEC)
        self.cpu.mem_protect(RODATA, self._rodata_map_size, UC_PROT_READ)
        self.cpu.mem_protect(STOP, 0x1000, UC_PROT_READ | UC_PROT_EXEC)
        self.cpu.mem_protect(DATA, 0x20000, UC_PROT_READ | UC_PROT_WRITE)
        self.cpu.mem_protect(STACK, 0x10000, UC_PROT_READ | UC_PROT_WRITE)

    def reset_state(self) -> None:
        self.cpu.mem_write(DATA, bytes(0x20000))

    def _make_hook(self, name: str):
        raise RuntimeError(f"unexpected hook request: {name}")

    def call_table(self, name: str) -> tuple[int, int, bytes]:
        spec = PINNED_TABLES[name]
        self.cpu.mem_write(OUT_PTR - GUARD_BEFORE, bytes([GUARD_BYTE]) * (GUARD_BEFORE + 4 + GUARD_AFTER))
        self.cpu.reg_write(self.arg_regs[0], UNUSED_PGPU_SENTINEL)
        self.cpu.reg_write(self.arg_regs[1], OUT_PTR)
        for (_, reg_id), (_, sentinel) in zip(self._saved_regs, CALLEE_SAVED_SENTINELS, strict=True):
            self.cpu.reg_write(reg_id, sentinel)
        self.cpu.reg_write(self._rsp, RSP_INIT)
        self.cpu.reg_write(self._rbp, RBP_INIT)
        self.cpu.mem_write(RSP_INIT, struct.pack("<Q", STOP))
        self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=10000)

        rip = self.cpu.reg_read(self._rip)
        rsp = self.cpu.reg_read(self._rsp)
        rbp = self.cpu.reg_read(self._rbp)
        rax = self.cpu.reg_read(self._rax)
        saved = {rname: self.cpu.reg_read(rid) for rname, rid in self._saved_regs}
        guard_window = bytes(self.cpu.mem_read(OUT_PTR - GUARD_BEFORE, GUARD_BEFORE + 4 + GUARD_AFTER))
        expected_ptr = RODATA + spec.rodata_off
        _verify_call_state(name, rip, rsp, rbp, rax, saved, guard_window, expected_ptr, spec.count)
        count = struct.unpack_from("<I", guard_window, GUARD_BEFORE)[0]
        raw = bytes(self.cpu.mem_read(rax, count * spec.entry_size))
        return rax, count, raw

    def call_null_out_ptr(self, name: str) -> None:
        from unicorn import UC_ERR_WRITE_UNMAPPED, UC_HOOK_MEM_WRITE_UNMAPPED, UcError

        spec = PINNED_TABLES[name]
        faults: list[tuple[int, int, int]] = []

        def on_unmapped(emu, _access, address, size, _value, _user_data) -> bool:
            faults.append((address, size, emu.reg_read(self._rip)))
            return False

        hook = self.cpu.hook_add(UC_HOOK_MEM_WRITE_UNMAPPED, on_unmapped)
        try:
            self.cpu.reg_write(self.arg_regs[0], UNUSED_PGPU_SENTINEL)
            self.cpu.reg_write(self.arg_regs[1], 0)
            self.cpu.reg_write(self._rsp, RSP_INIT)
            self.cpu.reg_write(self._rbp, RBP_INIT)
            self.cpu.mem_write(RSP_INIT, struct.pack("<Q", STOP))
            try:
                self.cpu.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=100)
            except UcError as exc:
                _check_eq(exc.errno, UC_ERR_WRITE_UNMAPPED, f"{name}(NULL) fault kind")
                _check_eq(len(faults), 1, f"{name}(NULL) fault count")
                addr, size, rip = faults[0]
                _check_eq((addr, size), (0, 4), f"{name}(NULL) fault addr/size")
                fn_start = TEXT + spec.addr
                _check(fn_start <= rip < fn_start + spec.size, f"{name}(NULL) fault RIP {rip:#x} outside function")
                return
            raise AssertionError(f"{name}(NULL) unexpectedly succeeded without faulting")
        finally:
            self.cpu.hook_del(hook)


def _run_self_probes(oracle: ClassDbOracle) -> int:
    from unicorn import UC_ERR_WRITE_PROT, UC_PROT_EXEC, UC_PROT_READ, UC_PROT_WRITE, UcError

    probes = 0
    spec = PINNED_TABLES["_nv030504rm"]
    # Probes 1-8: _validate_rodata_reloc rejects malformed relocations.
    base_args = ("_nv030504rm", spec, RELOC_OFFSET_IN_GETTER, R_X86_64_32S, "", "STT_SECTION", 3, 0, 3, spec.rodata_off, 0x40000)
    _validate_rodata_reloc(*base_args)
    bad_relocs = (
        ("bad_offset", {2: 0x0E}),
        ("bad_kind", {3: 2}),
        ("named_sym", {4: "foo"}),
        ("bad_sym_type", {5: "STT_OBJECT"}),
        ("bad_shndx", {6: 4}),
        ("nonzero_st_value", {7: 0x10}),
        ("bad_addend", {9: spec.rodata_off + 8}),
        ("oob_span", {10: spec.rodata_off + 4}),
    )
    for label, overrides in bad_relocs:
        args = list(base_args)
        for idx, val in overrides.items():
            args[idx] = val
        _expect_raises(AssertionError, lambda a=args: _validate_rodata_reloc(*a), f"reloc:{label}")
        probes += 1

    # Probes 9-18: _verify_call_state rejects ABI, RAX upper-half, and guard corruptions.
    good_saved = dict(CALLEE_SAVED_SENTINELS)
    good_guard = bytes([GUARD_BYTE]) * GUARD_BEFORE + struct.pack("<I", 0x40) + bytes([GUARD_BYTE]) * GUARD_AFTER
    good_ptr = RODATA + spec.rodata_off
    _verify_call_state("probe", STOP, RSP_INIT + 8, RBP_INIT, good_ptr, good_saved, good_guard, good_ptr, 0x40)
    _expect_raises(AssertionError, lambda: _verify_call_state("p", STOP, RSP_INIT + 8, RBP_INIT + 8, good_ptr, good_saved, good_guard, good_ptr, 0x40), "rbp_drift")
    _expect_raises(AssertionError, lambda: _verify_call_state("p", STOP, RSP_INIT, RBP_INIT, good_ptr, good_saved, good_guard, good_ptr, 0x40), "rsp_drift")
    _expect_raises(AssertionError, lambda: _verify_call_state("p", STOP, RSP_INIT + 8, RBP_INIT, good_ptr | (1 << 32), good_saved, good_guard, good_ptr, 0x40), "rax_upper")
    bad_before = bytes([0xEE]) + good_guard[1:]
    _expect_raises(AssertionError, lambda: _verify_call_state("p", STOP, RSP_INIT + 8, RBP_INIT, good_ptr, good_saved, bad_before, good_ptr, 0x40), "guard_before")
    bad_after = good_guard[:-1] + bytes([0xEE])
    _expect_raises(AssertionError, lambda: _verify_call_state("p", STOP, RSP_INIT + 8, RBP_INIT, good_ptr, good_saved, bad_after, good_ptr, 0x40), "guard_after")
    probes += 5
    for reg_name, sentinel in CALLEE_SAVED_SENTINELS:
        trunc_saved = dict(good_saved)
        trunc_saved[reg_name] = sentinel & 0xFFFFFFFF
        _expect_raises(AssertionError, lambda s=trunc_saved: _verify_call_state("p", STOP, RSP_INIT + 8, RBP_INIT, good_ptr, s, good_guard, good_ptr, 0x40), f"trunc_{reg_name}")
        probes += 1

    # Emulated writes to RX .text and RO .rodata must raise UC_ERR_WRITE_PROT without mutating bytes.
    # mov dword ptr [rdi], 0xdeadbeef; ret
    probe_code_addr = DATA + 0x10000
    oracle.cpu.mem_write(probe_code_addr, b"\xc7\x07\xef\xbe\xad\xde\xc3")
    oracle.cpu.mem_protect(probe_code_addr, 0x1000, UC_PROT_READ | UC_PROT_EXEC)
    for label, target in (("text", TEXT + spec.addr), ("rodata", RODATA + spec.rodata_off)):
        before = bytes(oracle.cpu.mem_read(target, 4))
        oracle.cpu.reg_write(oracle.arg_regs[0], target)
        oracle.cpu.reg_write(oracle._rsp, RSP_INIT)
        oracle.cpu.mem_write(RSP_INIT, struct.pack("<Q", STOP))
        raised = False
        try:
            oracle.cpu.emu_start(probe_code_addr, STOP, count=10)
        except UcError as exc:
            _check_eq(exc.errno, UC_ERR_WRITE_PROT, f"write_prot:{label}")
            raised = True
        _check(raised, f"write_prot:{label} did not fault")
        _check_eq(bytes(oracle.cpu.mem_read(target, 4)), before, f"write_prot:{label} mutated memory")
        probes += 1
    oracle.cpu.mem_protect(DATA + 0x10000, 0x1000, UC_PROT_READ | UC_PROT_WRITE)

    # Stock [A] quirk: p_count == NULL faults immediately at addr 0 (4 B) inside every getter.
    for sym in ROOTS:
        oracle.call_null_out_ptr(sym)
        probes += 1

    # --skip-if-missing must reject existing non-regular paths (directories and broken symlinks).
    with tempfile.TemporaryDirectory() as tmpdir:
        tmp = Path(tmpdir)
        _expect_raises(SystemExit, lambda: _resolve_binary_arg(tmp, True), "skip_if_missing_dir")
        probes += 1
        dangling = tmp / "dangling-nv-kernel.o_binary"
        dangling.symlink_to(tmp / "missing-target")
        _expect_raises(SystemExit, lambda: _resolve_binary_arg(dangling, True), "skip_if_missing_dangling_symlink")
        probes += 1
    return probes


def _resolve_binary_arg(binary_path: Path, skip_if_missing: bool) -> Path | None:
    if not binary_path.exists() and not binary_path.is_symlink():
        if skip_if_missing:
            print(f"SKIP: stock 580.178.04 binary not found: {binary_path}")
            return None
        raise SystemExit(f"reference 580.178.04 binary not found: {binary_path}")
    if not binary_path.is_file():
        raise SystemExit(f"reference 580.178.04 binary path is not a regular file: {binary_path}")
    verify_580_binary(binary_path, REFERENCE_580_SHA256)
    return binary_path


def _decode_u32(raw: bytes, count: int) -> tuple[int, ...]:
    _check_eq(len(raw), count * 4, "u32 table byte length")
    return struct.unpack(f"<{count}I", raw)


def _decode_pairs(raw: bytes, count: int) -> list[tuple[int, int]]:
    _check_eq(len(raw), count * 8, "descriptor table byte length")
    return list(struct.iter_unpack("<II", raw))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if binary path does not exist")
    args = parser.parse_args(argv)

    binary = args.binary if args.binary is not None else resolve_580_binary()
    resolved = _resolve_binary_arg(binary, args.skip_if_missing)
    if resolved is None:
        return 0

    _verify_elf(resolved)
    oracle = ClassDbOracle(resolved)
    probe_count = _run_self_probes(oracle)

    _, base_cnt, base_raw = oracle.call_table("_nv030557rm")
    base_classes = _decode_u32(base_raw, base_cnt)
    _check_eq(base_classes, EXPECTED_BASE_CLASSES, "_nv030557rm base class list")

    extras: dict[str, tuple[int, ...]] = {}
    for sym in ("_nv030663rm", "_nv030664rm", "_nv030665rm"):
        _, cnt, raw = oracle.call_table(sym)
        vals = _decode_u32(raw, cnt)
        _check_eq(vals, EXPECTED_EXTRA_CLASSES, f"{sym} extra class list")
        extras[sym] = vals

    tables: dict[str, list[tuple[int, int]]] = {}
    for sym in ("_nv030504rm", "_nv030505rm", "_nv030506rm"):
        _, cnt, raw = oracle.call_table(sym)
        pairs = _decode_pairs(raw, cnt)
        _check(all(cls != 0xFFFFFFFF for cls, _ in pairs), f"{sym} contains 0xffffffff class")
        invalid = tuple((cls, eng) for cls, eng in pairs if eng == ENG_INVALID)
        _check_eq(invalid, EXPECTED_INVALID_RECORDS, f"{sym} ENG_INVALID records")
        tables[sym] = pairs

    # Exact ordered payload check for GP102/GP104 (and transitively GP106/107 & GP108 via diffs below).
    _check_eq(tables["_nv030504rm"], EXPECTED_GP104_DESCRIPTORS, "_nv030504rm exact descriptor table")

    # Ordered chip-family diffs: GP102/104 -> GP106/107 -> GP108.
    gp104_to_gp106 = [rec for rec in tables["_nv030504rm"] if rec not in GP106_OMITTED]
    _check_eq(gp104_to_gp106, tables["_nv030505rm"], "GP104 minus (0xc0e1, NVENC1) == GP106/107")
    gp106_to_gp108 = [rec for rec in tables["_nv030505rm"] if rec not in GP108_OMITTED]
    _check_eq(gp106_to_gp108, tables["_nv030506rm"], "GP106/107 minus NVENC0 == GP108")

    # Copy-engine, NVENC, and ECC ownership invariants.
    ce_a = [eng for cls, eng in tables["_nv030504rm"] if cls == 0xC0B5]
    ce_b = [eng for cls, eng in tables["_nv030504rm"] if cls == 0xC1B5]
    _check_eq(ce_a, [ENG_COPY + i for i in range(6)], "GP102/GP104 0xc0b5 CE0..=CE5")
    _check_eq(ce_b, [ENG_COPY + i for i in range(4)], "GP102/GP104 0xc1b5 CE0..=CE3")
    _check_eq([eng for cls, eng in tables["_nv030504rm"] if cls == 0xC2B7], [ENG_NVENC, ENG_NVENC + 1], "GP102/GP104 NVENC")
    _check_eq([eng for cls, eng in tables["_nv030505rm"] if cls == 0xC2B7], [ENG_NVENC], "GP106/GP107 NVENC")
    _check_eq([eng for cls, eng in tables["_nv030506rm"] if cls == 0xC2B7], [], "GP108 NVENC")
    for sym, has_c0e1 in (("_nv030504rm", True), ("_nv030505rm", False), ("_nv030506rm", False)):
        _check_eq((0xC0E1, ENG_ECC) in tables[sym], has_c0e1, f"{sym} 0xc0e1 presence")
        _check((0xA0E0, SW_ENGINE_DESC) in tables[sym], f"{sym} missing 0xa0e0")
        _check((0xA0E1, ENG_ECC) in tables[sym], f"{sym} missing 0xa0e1")

    def assemble(extra_sym: str, desc_sym: str) -> list[tuple[int, int]]:
        return (
            [(c, SW_ENGINE_DESC) for c in base_classes]
            + [(c, SW_ENGINE_DESC) for c in extras[extra_sym]]
            + tables[desc_sym]
        )

    gp102_full = assemble("_nv030663rm", "_nv030504rm")
    gp106_full = assemble("_nv030664rm", "_nv030505rm")
    gp108_full = assemble("_nv030665rm", "_nv030506rm")
    _check_eq(len(gp102_full), 119, "GP102/GP104 full descriptor count")
    _check_eq(len(gp106_full), 117, "GP106/GP107 full descriptor count")
    _check_eq(len(gp108_full), 116, "GP108 full descriptor count")

    repo_root = TOOLS_DIR.parent
    _check_fixture_file(
        repo_root / "tests/oracles/gp10x-class-lists.txt",
        {"132000a1": gp102_full, "136000a1": gp106_full, "137000a1": gp106_full, "138000a1": gp108_full},
        repo_root / "tests/oracles/gp104-rm-enumeration.txt",
    )
    print(
        f"PASS: class_db_gp104 binary oracle "
        f"(7 symbols, 119/117/116 descriptors, 4 chips / 86 fixture lines, {probe_count} self-probes)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
