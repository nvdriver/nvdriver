#!/usr/bin/env python3
"""Unicorn binary oracle for 8 stock 580.178.04 helpers in gp104_ram.rs.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only)
and verifies return values, register/memory accesses, call ordering, frame
balance (`RSP`, `RBP`), and 64-bit callee-saved register preservation. Does not
read, compile, or execute any Rust source code, and touches no hardware.

Covered symbols (8 of 9 previously uncovered `_nv*rm` symbols in `gp104_ram.rs`):
  - _nv029027rm (0x58dc30,   20 B): FUSE aperture predicate (0x21001..=0x21fff)
  - _nv053905rm (0x5dee50,   27 B): direct BAR0 8-bit read wrapper (r8d=8)
  - _nv053906rm (0x5dee70,   27 B): direct BAR0 16-bit read wrapper (r8d=16)
  - _nv049611rm (0xd61220,   66 B): 16-bit halfword buffer read (bit 0 ignored)
  - _nv060177rm (0x2bdfe0,   87 B): GP104 HAL direct strap read (0x10ebb0 & 0x1f)
  - _nv000919rm (0x2656d0, 2613 B): virtual register descriptor dispatcher
                                    (calls real _nv053905rm/_nv053906rm)
  - _nv000354rm (0x266180, 1064 B): Virtual Fields token & strap reader
                                    (calls real _nv000919rm)
  - _nv000180rm (0x279f60, 2336 B): memory table parser & strap selector
                                    (calls real _nv000354rm/_nv000919rm/_nv053906rm)

Deferred: `_nv060116rm` (2334 B, 16 callees, 28 non-text relocs).

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO`
(no bare `assert` statements).
"""
from __future__ import annotations

import argparse
import bisect
import struct
import sys
from pathlib import Path
from typing import Callable

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402

TEXT, RODATA, DATA, STACK, STOP, STUBS = (
    0x10000000, 0x20000000, 0x30000000, 0x40000000, 0x50000000, 0x70000000,
)
GPU, VBIOS, FB, MEMSYS = DATA, DATA + 0x6000, DATA + 0x8000, DATA + 0x12000
REG_DESC, BUF_HDR, BUF_DATA = DATA + 0x14000, DATA + 0x15000, DATA + 0x15100
HAL_OBJ, ALLOC_BASE = DATA + 0x16000, DATA + 0x18000
DATA_MAP_SIZE, STACK_MAP_SIZE = 0x20000, 0x20000
# SysV x86-64 ABI entry alignment: RSP % 16 == 8 before callee prologue.
RSP_INIT, RBP_INIT, BAR0_CTX, STRAP_REG = STACK + 0x18008, STACK + 0x8000, GPU + 0x4120, 0x10EBB0

INDIRECT_RAX = STUBS
STUB_HAL_160, STUB_HAL_128, STUB_HAL_100, STUB_HAL_170, STUB_DISP_50 = (
    STUBS + 0x20 + 0x10 * i for i in range(5)
)
EXPECTED_SYMBOLS = {
    "_nv029027rm": (0x58DC30, 20), "_nv053905rm": (0x5DEE50, 27),
    "_nv053906rm": (0x5DEE70, 27), "_nv049611rm": (0xD61220, 66),
    "_nv060177rm": (0x2BDFE0, 87), "_nv000919rm": (0x2656D0, 2613),
    "_nv000354rm": (0x266180, 1064), "_nv000180rm": (0x279F60, 2336),
}
ROOTS = tuple(EXPECTED_SYMBOLS)
HOOKED_SYMS = (
    "_nv000299rm", "_nv015884rm", "_nv028943rm", "_nv030169rm",
    "_nv046745rm", "_nv047868rm", "_nv047869rm", "_nv052687rm",
    "_nv053907rm", "_nv053910rm", "_nv053911rm", "_nv053912rm",
    "_nv060099rm", "_nv060166rm", "_nv060179rm",
)
# Exact anonymous STT_SECTION .rodata destinations (offset -> byte span) permitted per function.
ALLOWED_ANON_RODATA_DESTS: dict[str, dict[int, int]] = {
    "_nv000354rm": {0x4C4A92C: 3, 0x4C4A920: 5, 0x4C4A90F: 5},  # "3b", "1b1w", "1b3d"
    "_nv000180rm": {
        0x4C4B32A: 3, 0x4C4B30F: 5, 0x4C4B304: 11, 0x4C4B301: 3,
        0x4C4B314: 9, 0x4C4B2FA: 7, 0x4C4B31D: 13,
    },
}
# Distinct 64-bit sentinels with nonzero upper halves (bit 63 set) for RBX, R12..R15.
CALLEE_SAVED_SENTINELS = (
    0xA5A51111_B6B60001, 0xB4B42222_C7C70002, 0xC3C33333_D8D80003,
    0xD2D24444_E9E90004, 0xE1E15555_FAFA0005,
)
R_X86_64_PC32, R_X86_64_PLT32, R_X86_64_32S = 2, 4, 11
STATUS_OK, STATUS_ERR_40, STATUS_ERR_4A, STATUS_NOT_SUPP, STATUS_ERR_FFFF = 0, 0x40, 0x4A, 0x56, 0xFFFF
EXPECTED_RAM_TYPES = (3, 7, 11, 8, 12, 14, 15, 13, 16, 17, 18, 22, 20, 21, 0, 0)
FMT_SIZES = {"b": 1, "w": 2, "d": 4}


def _parse_fmt(fmt: bytes) -> list[str]:
    out: list[str] = []
    i = 0
    while i < len(fmt):
        start_i, num = i, 0
        while i < len(fmt) and 0x30 <= fmt[i] <= 0x39:
            num, i = num * 10 + (fmt[i] - 0x30), i + 1
        if i >= len(fmt):
            raise RuntimeError(f"trailing digits in VBIOS format {fmt!r}")
        if i > start_i and num == 0:
            raise RuntimeError(f"zero repeat count in VBIOS format {fmt!r}")
        ch = chr(fmt[i]); i += 1
        if ch not in FMT_SIZES:
            raise RuntimeError(f"unsupported VBIOS format char {ch!r} in {fmt!r}")
        out.extend([ch] * (num or 1))
    if not out:
        raise RuntimeError("empty VBIOS format string")
    return out


class Gp104RamOracle:
    def __init__(self, binary_path: Path) -> None:
        from elftools.elf.elffile import ELFFile
        from unicorn import (
            UC_ARCH_X86, UC_ERR_WRITE_PROT, UC_HOOK_CODE, UC_MODE_64,
            UC_PROT_EXEC, UC_PROT_READ, UC_PROT_WRITE, Uc, UcError,
        )
        from unicorn.x86_const import (
            UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R12, UC_X86_REG_R13,
            UC_X86_REG_R14, UC_X86_REG_R15, UC_X86_REG_RAX, UC_X86_REG_RBP,
            UC_X86_REG_RBX, UC_X86_REG_RCX, UC_X86_REG_RDI, UC_X86_REG_RDX,
            UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP,
        )

        self._uc_err_cls, self._uc_err_write_prot = UcError, UC_ERR_WRITE_PROT
        self._rax, self._rbp, self._rsp, self._rip = UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RSP, UC_X86_REG_RIP
        self._arg_regs = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX, UC_X86_REG_R8, UC_X86_REG_R9)
        self._callee_saved = (UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14, UC_X86_REG_R15)
        self._callee_names = ("RBX", "R12", "R13", "R14", "R15")
        self.checks, self.trace, self.state = 0, [], {}
        self.check(set(ROOTS).isdisjoint(HOOKED_SYMS), "ROOTS and HOOKED_SYMS must be disjoint")

        with binary_path.open("rb") as stream:
            elf = ELFFile(stream)
            symbols = list(elf.get_section_by_name(".symtab").iter_symbols())
            self.by_name = {s.name: s for s in symbols if s.name}
            text = bytearray(elf.get_section_by_name(".text").data())
            rodata = elf.get_section_by_name(".rodata").data()
            text_shndx, rodata_shndx = elf.get_section_index(".text"), elf.get_section_index(".rodata")
            relas = sorted(
                (r["r_offset"], r["r_info_type"], r["r_info_sym"], r["r_addend"])
                for r in elf.get_section_by_name(".rela.text").iter_relocations()
            )
        self.rodata = rodata
        starts = {s["st_value"]: s.name for s in symbols if s["st_shndx"] == text_shndx and s["st_size"] and s.name}
        offsets = [r[0] for r in relas]

        for name, (exp_addr, exp_size) in EXPECTED_SYMBOLS.items():
            sym = self.by_name.get(name)
            self.check(sym is not None and sym["st_shndx"] == text_shndx, f"missing/.text stock symbol {name}")
            self.check(
                sym["st_value"] == exp_addr and sym["st_size"] == exp_size,
                f"{name} expected (0x{exp_addr:x}, {exp_size}), got (0x{sym['st_value']:x}, {sym['st_size']})",
            )
        for name in HOOKED_SYMS:
            sym = self.by_name.get(name)
            self.check(sym is not None and sym["st_shndx"] == text_shndx, f"missing/.text hooked symbol {name}")
        for name in ROOTS:
            sym = self.by_name[name]
            start, size = sym["st_value"], sym["st_size"]
            for off, kind, symidx, addend in relas[bisect.bisect_left(offsets, start):bisect.bisect_left(offsets, start + size)]:
                tgt, rel_off = symbols[symidx], off - start
                self.check(start <= off and off + 4 <= start + size, f"reloc out of bounds in {name}+0x{rel_off:x}")
                if tgt.name == "__x86_indirect_thunk_rax":
                    op = text[off - 1] if off > 0 else None
                    self.check(
                        op in (0xE8, 0xE9) and kind in (R_X86_64_PC32, R_X86_64_PLT32) and addend == -4,
                        f"bad indirect thunk reloc at {name}+0x{rel_off:x}: op={op} kind={kind} addend={addend}",
                    )
                    addr = INDIRECT_RAX + addend
                elif tgt["st_shndx"] == rodata_shndx:
                    dest, allowed = tgt["st_value"] + addend, ALLOWED_ANON_RODATA_DESTS.get(name, {})
                    self.check(
                        not tgt.name and kind == R_X86_64_32S and dest in allowed and dest + allowed[dest] <= len(rodata),
                        f"disallowed rodata reloc in {name}+0x{rel_off:x}: name={tgt.name!r} dest=0x{dest:x} kind={kind}",
                    )
                    addr = RODATA + dest
                elif tgt["st_shndx"] == text_shndx:
                    op = text[off - 1] if off > 0 else None
                    self.check(
                        kind in (R_X86_64_PC32, R_X86_64_PLT32) and op in (0xE8, 0xE9),
                        f"unexpected .text reloc at {name}+0x{rel_off:x}: op={op} kind={kind} addend={addend}",
                    )
                    dest = tgt["st_value"] + addend
                    callee = starts.get(dest + 4)
                    self.check(callee in EXPECTED_SYMBOLS or callee in HOOKED_SYMS, f"unexpected callee {callee!r} in {name}+0x{rel_off:x}")
                    addr = TEXT + dest
                else:
                    raise RuntimeError(f"unsupported reloc section {tgt['st_shndx']} in {name}+0x{rel_off:x}")
                val = (addr - (TEXT + off)) if kind in (R_X86_64_PC32, R_X86_64_PLT32) else addr
                if not (-0x80000000 <= val <= 0x7FFFFFFF):
                    raise RuntimeError(f"reloc overflow {val:#x} in {name}+0x{rel_off:x}")
                struct.pack_into("<i", text, off, val)

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self._text_size, self._rodata_size = (len(text) + 4095) & ~4095, (len(rodata) + 4095) & ~4095
        rw, rx = UC_PROT_READ | UC_PROT_WRITE, UC_PROT_READ | UC_PROT_EXEC
        self.uc.mem_map(TEXT, self._text_size, rw | UC_PROT_EXEC)
        self.uc.mem_map(RODATA, self._rodata_size, rw)
        self.uc.mem_map(DATA, DATA_MAP_SIZE, rw)
        self.uc.mem_map(STACK, STACK_MAP_SIZE, rw)
        self.uc.mem_map(STOP, 0x1000, rx)
        self.uc.mem_map(STUBS, 0x1000, rx)
        self.uc.mem_write(TEXT, bytes(text))
        self.uc.mem_write(RODATA, rodata)
        self.uc.mem_write(STOP, b"\x90" * 16)
        self.uc.mem_write(INDIRECT_RAX, b"\xFF\xE0")  # jmp rax
        for stub in (STUB_HAL_160, STUB_HAL_128, STUB_HAL_100, STUB_HAL_170, STUB_DISP_50):
            self.uc.mem_write(stub, b"\xC3")
        self.uc.mem_protect(TEXT, self._text_size, rx)
        self.uc.mem_protect(RODATA, self._rodata_size, UC_PROT_READ)

        self.hooks: dict[int, Callable[[], int]] = {
            TEXT + self.by_name[n]["st_value"]: getattr(self, f"_hook_{n}") for n in HOOKED_SYMS
        }
        self.hooks.update({
            STUB_HAL_160: lambda: (self.trace.append(("hal_160", self._args()[2] & 0xFFFFFFFF)) or int(self.state.get("hal_160_ret", 0x1A))),
            STUB_HAL_128: lambda: (self.trace.append(("hal_128",)) or 0),
            STUB_HAL_100: lambda: (self.trace.append(("hal_100",)) or 0),
            STUB_HAL_170: lambda: (self.trace.append(("hal_170",)) or 0),
            STUB_DISP_50: lambda: (self.trace.append(("disp_50",)) or 0),
        })
        self.uc.hook_add(UC_HOOK_CODE, self._on_code)

    def check(self, cond: bool, msg: str) -> None:
        self.checks += 1
        if not cond:
            raise AssertionError(msg)

    def _req_rw(self, addr: int, n: int) -> None:
        ok = n >= 0 and (
            (DATA <= addr and addr + n <= DATA + DATA_MAP_SIZE)
            or (STACK <= addr and addr + n <= STACK + STACK_MAP_SIZE)
        )
        self.check(ok, f"out-of-bounds RW access 0x{addr:x}+{n}")

    def _on_code(self, uc, addr: int, _size: int, _user_data) -> None:
        fn = self.hooks.get(addr)
        if fn is None:
            return
        uc.reg_write(self._rax, fn() & 0xFFFFFFFFFFFFFFFF)
        rsp = uc.reg_read(self._rsp)
        self._req_rw(rsp, 8)
        uc.reg_write(self._rip, struct.unpack("<Q", uc.mem_read(rsp, 8))[0])
        uc.reg_write(self._rsp, rsp + 8)

    def _args(self) -> list[int]:
        return [self.uc.reg_read(r) for r in self._arg_regs]

    def _read_cstr(self, addr: int) -> bytes:
        self.check(RODATA <= addr < RODATA + len(self.rodata), f"format ptr out of .rodata: 0x{addr:x}")
        off = addr - RODATA
        end = self.rodata.find(b"\x00", off)
        self.check(end >= 0, f"unterminated .rodata string at 0x{addr:x}")
        return self.rodata[off:end]

    def _wq(self, addr: int, val: int) -> None:
        self._req_rw(addr, 8); self.uc.mem_write(addr, struct.pack("<Q", val & 0xFFFFFFFFFFFFFFFF))

    def _wd(self, addr: int, val: int) -> None:
        self._req_rw(addr, 4); self.uc.mem_write(addr, struct.pack("<I", val & 0xFFFFFFFF))

    def _wb(self, addr: int, val: int) -> None:
        self._req_rw(addr, 1); self.uc.mem_write(addr, struct.pack("<B", val & 0xFF))

    def _rd(self, addr: int) -> int:
        self._req_rw(addr, 4); return struct.unpack("<I", self.uc.mem_read(addr, 4))[0]

    def _rb(self, addr: int) -> int:
        self._req_rw(addr, 1); return self.uc.mem_read(addr, 1)[0]

    def _rom_bytes(self) -> bytes:
        rom = self.state.get("rom", b"")
        return rom if isinstance(rom, (bytes, bytearray)) else b""

    def _hook__nv000299rm(self) -> int:
        self.trace.append(("init_fb_strap",)); return 0
    def _hook__nv015884rm(self) -> int:
        rdi, esi, edx, ecx, r8, r9 = self._args()
        addr, width = ecx & 0xFFFFFFFF, r8 & 0xFFFFFFFF
        self.trace.append(("bar0_r", width, addr, rdi, esi & 0xFFFFFFFF, edx & 0xFFFFFFFF, r9 & 0xFFFFFFFF))
        reads = self.state.get("reads", {})
        val = int(reads[addr]) if isinstance(reads, dict) and addr in reads else int(self.state.get("default_read", 0))
        if width == 8:
            return (val >> ((addr & 3) * 8)) & 0xFF
        return ((val >> ((addr & 2) * 8)) & 0xFFFF) if width == 16 else (val & 0xFFFFFFFF)
    def _hook__nv053907rm(self) -> int:
        rdi, esi, edx, ecx, r8, _ = self._args()
        addr = ecx & 0xFFFFFFFF
        self.trace.append(("r32", addr, rdi, esi & 0xFFFFFFFF, edx & 0xFFFFFFFF, r8 & 0xFFFFFFFF))
        reads = self.state.get("reads", {})
        return (int(reads[addr]) if isinstance(reads, dict) and addr in reads else int(self.state.get("default_read", 0))) & 0xFFFFFFFF
    def _hook__nv053910rm(self) -> int:
        rdi, _, _, ecx, r8, _ = self._args(); self.trace.append(("w8", ecx & 0xFFFFFFFF, r8 & 0xFF, rdi)); return 0
    def _hook__nv053911rm(self) -> int:
        rdi, _, _, ecx, r8, _ = self._args(); self.trace.append(("w16", ecx & 0xFFFFFFFF, r8 & 0xFFFF, rdi)); return 0
    def _hook__nv053912rm(self) -> int:
        rdi, _, _, ecx, r8, r9 = self._args(); self.trace.append(("w32", ecx & 0xFFFFFFFF, r8 & 0xFFFFFFFF, rdi, r9 & 0xFFFFFFFF)); return 0
    def _hook__nv028943rm(self) -> int:
        self.trace.append(("nv028943",)); return 1
    def _hook__nv030169rm(self) -> int:
        self.trace.append(("nv030169",)); return 1
    def _hook__nv046745rm(self) -> int:
        self.trace.append(("assert", self._args()[0] & 0xFFFFFFFF)); return 0
    def _hook__nv047868rm(self) -> int:
        rdi, esi, edx, ecx, _, _ = self._args(); self.trace.append(("log68", rdi & 0xFFFFFFFF, esi & 0xFFFFFFFF, edx & 0xFFFFFFFF, ecx & 0xFFFFFFFF)); return 0
    def _hook__nv047869rm(self) -> int:
        rdi, esi, edx, _, _, _ = self._args(); self.trace.append(("log", rdi & 0xFFFFFFFF, esi & 0xFFFFFFFF, edx & 0xFFFFFFFF)); return 0

    def _hook__nv052687rm(self) -> int:
        size = self._args()[0] & 0xFFFFFFFF
        if self.state.get("alloc_fail"):
            return 0
        ptr, aligned = int(self.state["alloc_ptr"]), (size + 15) & ~15
        self.check(size > 0 and DATA <= ptr and ptr + aligned <= DATA + DATA_MAP_SIZE, f"bad alloc 0x{ptr:x}+{aligned}")
        self.state["alloc_ptr"] = ptr + aligned
        self.trace.append(("alloc", size, ptr)); return ptr

    def _hook__nv060099rm(self) -> int:
        _, out_field, out_reg = self._args()[:3]
        self.trace.append(("virt_ptrs",))
        if self.state.get("virt_ptrs_err"):
            return STATUS_ERR_40
        self._wd(out_field, int(self.state.get("field_ptr", 0)))
        self._wd(out_reg, int(self.state.get("reg_ptr", 0)))
        return STATUS_OK

    def _hook__nv060166rm(self) -> int:
        _, off = self._args()[:2]
        rom, off = self._rom_bytes(), off & 0xFFFFFFFF
        return rom[off] if off < len(rom) else 0

    def _hook__nv060179rm(self) -> int:
        _, out_ptr, off, out_hdr_len, fmt_ptr = self._args()[:5]
        off &= 0xFFFFFFFF
        fmt = self._read_cstr(fmt_ptr)
        fields = _parse_fmt(fmt)
        need = sum(FMT_SIZES[c] for c in fields)
        rom = self._rom_bytes()
        self.trace.append(("unpack", off, fmt.decode("ascii")))
        if off + need > len(rom):
            return STATUS_ERR_40
        cur = off
        for idx, ch in enumerate(fields):
            sz = FMT_SIZES[ch]
            val = rom[cur] if sz == 1 else struct.unpack_from("<H" if sz == 2 else "<I", rom, cur)[0]
            self._wd(out_ptr + idx * 4, val)
            cur += sz
        if out_hdr_len:
            self._wd(out_hdr_len, need)
        return STATUS_OK

    def reset(self) -> None:
        self.trace.clear()
        self.state = {"alloc_ptr": ALLOC_BASE, "reads": {}, "default_read": 0}
        self.uc.mem_write(DATA, b"\x00" * DATA_MAP_SIZE)
        self.uc.mem_write(STACK, b"\x00" * STACK_MAP_SIZE)
        self._wq(GPU + 0x1EC0, FB); self._wq(GPU + 0x20C8, VBIOS); self._wq(GPU + 0x1E78, HAL_OBJ)
        self._wq(VBIOS + 0x160, STUB_HAL_160); self._wq(VBIOS + 0x170, STUB_HAL_170); self._wb(VBIOS + 0x2E7, 1)
        self._wq(FB + 0x8A78, 1); self._wd(FB + 0x8A80, 1); self._wd(FB + 0x8A84, 0)
        self._wq(HAL_OBJ + 0x100, STUB_HAL_100); self._wq(HAL_OBJ + 0x128, STUB_HAL_128)

    def call(self, name: str, *args: int) -> int:
        self.check(len(args) <= 6, f"too many args for {name}")
        for reg, val in zip(self._arg_regs, args):
            self.uc.reg_write(reg, val & 0xFFFFFFFFFFFFFFFF)
        for reg, sentinel in zip(self._callee_saved, CALLEE_SAVED_SENTINELS):
            self.uc.reg_write(reg, sentinel)
        self._wq(RSP_INIT, STOP)
        self.uc.reg_write(self._rsp, RSP_INIT); self.uc.reg_write(self._rbp, RBP_INIT)
        self.uc.emu_start(TEXT + self.by_name[name]["st_value"], STOP, count=200_000)
        self.check(self.uc.reg_read(self._rip) == STOP, f"{name} did not return to STOP")
        self.check(self.uc.reg_read(self._rsp) == RSP_INIT + 8, f"{name} RSP imbalance")
        self.check(self.uc.reg_read(self._rbp) == RBP_INIT, f"{name} callee-saved RBP imbalance")
        for rname, reg, sentinel in zip(self._callee_names, self._callee_saved, CALLEE_SAVED_SENTINELS):
            got_r = self.uc.reg_read(reg)
            self.check(got_r == sentinel, f"{name} clobbered {rname}: 0x{got_r:x} != 0x{sentinel:x}")
        return self.uc.reg_read(self._rax) & 0xFFFFFFFFFFFFFFFF

    def _probe_protections(self) -> None:
        probe_addr = STUBS + 0x100
        self.uc.mem_write(probe_addr, b"\xC6\x00\x00\xC3")  # mov byte ptr [rax], 0; ret
        for addr, label in ((TEXT, ".text"), (RODATA, ".rodata")):
            orig = bytes(self.uc.mem_read(addr, 1))
            self.uc.reg_write(self._rax, addr)
            raised = False
            try:
                self.uc.emu_start(probe_addr, probe_addr + 3, count=1)
            except self._uc_err_cls as exc:
                raised = exc.errno == self._uc_err_write_prot
            self.check(raised, f"expected UC_ERR_WRITE_PROT writing {label}")
            self.check(bytes(self.uc.mem_read(addr, 1)) == orig, f"{label} mutated despite RO/RX")

    def _v_nv029027rm(self) -> None:
        for addr, want in ((0, 0), (0x20FFF, 0), (0x21000, 0), (0x21001, 1), (0x21555, 1), (0x21FFF, 1), (0x22000, 0), (0xFFFFFFFF, 0)):
            self.reset()
            got = self.call("_nv029027rm", GPU, 0, addr) & 0xFF
            self.check(got == want, f"_nv029027rm(0x{addr:x})={got} != {want}")

    def _v_bar0_narrow_wrappers(self) -> None:
        for fn, width, mask in (("_nv053905rm", 8, 0xFF), ("_nv053906rm", 16, 0xFFFF)):
            for addr in (0x1234, 0x1235, 0x1236, 0x1237):
                self.reset(); word = 0xDDCCBBAA; self.state["reads"] = {addr: word}
                got = self.call(fn, BAR0_CTX, 0, 0, addr) & 0xFFFFFFFF
                want = (word >> (((addr & 3) if width == 8 else (addr & 2)) * 8)) & mask
                self.check(got == want, f"{fn}(0x{addr:x})=0x{got:x} != 0x{want:x}")
                self.check(self.trace == [("bar0_r", width, addr, BAR0_CTX, 0, 0, 0)], f"{fn} trace={self.trace}")

    def _v_nv049611rm(self) -> None:
        buf = bytes((0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22))
        for off, want in ((0, 0xBBAA), (1, 0xBBAA), (2, 0xDDCC), (3, 0xDDCC), (4, 0x2211), (5, 0x2211)):
            self.reset(); self._wq(BUF_HDR, BUF_DATA); self._wd(BUF_HDR + 0x10, len(buf)); self.uc.mem_write(BUF_DATA, buf)
            self.check((self.call("_nv049611rm", GPU, BUF_HDR, off) & 0xFFFFFFFF) == want, f"off={off}")
            self.check(not self.trace, f"unexpected trace {self.trace}")
        for off in (len(buf), len(buf) + 4):
            self.reset(); self._wq(BUF_HDR, BUF_DATA); self._wd(BUF_HDR + 0x10, len(buf))
            self.check((self.call("_nv049611rm", GPU, BUF_HDR, off) & 0xFFFFFFFF) == 0, f"OOB off={off}")
            self.check(self.trace == [("log", 0xED2AD0A, 0x7D50000, off), ("assert", 0x7D5)], f"OOB trace={self.trace}")

    def _v_nv060177rm(self) -> None:
        for sel in (4, 5):
            self.reset(); self.state["reads"] = {STRAP_REG: 0xDEADBEFF}
            self.check((self.call("_nv060177rm", GPU, VBIOS, sel) & 0xFFFFFFFF) == 0x1F, f"sel={sel}")
            self.check(self.trace == [("r32", STRAP_REG, BAR0_CTX, 0, 0, 0)], f"sel={sel} trace={self.trace}")
        self.reset()
        self.check((self.call("_nv060177rm", GPU, VBIOS, 2) & 0xFFFFFFFF) == 0 and not self.trace, "sel=2 -> 0")
        for sel in (0, 1, 3, 6):
            self.reset()
            self.check((self.call("_nv060177rm", GPU, VBIOS, sel) & 0xFFFFFFFF) == 0, f"sel={sel} -> 0")
            self.check(self.trace == [("log", 0xE165941, 0x301000, sel)], f"sel={sel} trace={self.trace}")

    def _set_reg_desc(self, flags: int, addr: int, idx_addr: int = 0, idx_val: int = 0) -> None:
        self.uc.mem_write(REG_DESC, struct.pack("<IIII", flags, addr, idx_addr, idx_val))

    def _v_nv000919rm(self) -> None:
        for width, exp_val, exp_trace in (
            (0, 0xBB, [("hal_128",), ("bar0_r", 8, 0x1235, BAR0_CTX, 0, 0, 0)]),
            (1, 0xDDCC, [("hal_128",), ("bar0_r", 16, 0x1237, BAR0_CTX, 0, 0, 0)]),
            (2, 0xDDCCBBAA, [("hal_128",), ("r32", 0x1237, BAR0_CTX, 0, 0, 0)]),
            (3, 0, [("hal_128",), ("log", 0xEC5ED94, 0xFC1000, 3)]),
        ):
            self.reset(); self.state["reads"] = {0x1235: 0xDDCCBBAA, 0x1237: 0xDDCCBBAA}
            self._set_reg_desc((1 << 5) | (width << 3), 0x1237 if width >= 1 else 0x1235)
            got = self.call("_nv000919rm", GPU, REG_DESC, 0, 0) & 0xFFFFFFFF
            self.check(got == exp_val and self.trace == exp_trace, f"direct w={width}: got=0x{got:x} trace={self.trace}")

        for width, w_op, r_op, exp_val in (
            (0, ("w8", 0x2001, 0x17, BAR0_CTX), ("bar0_r", 8, 0x2006, BAR0_CTX, 0, 0, 0), 0xCC),
            (1, ("w16", 0x2001, 0x17, BAR0_CTX), ("bar0_r", 16, 0x2006, BAR0_CTX, 0, 0, 0), 0xDDCC),
            (2, ("w32", 0x2001, 0x17, BAR0_CTX, 0), ("r32", 0x2006, BAR0_CTX, 0, 0, 0), 0xDDCCBBAA),
        ):
            self.reset(); self.state["reads"] = {0x2006: 0xDDCCBBAA}
            self._set_reg_desc((2 << 5) | (width << 3), 0x2006, 0x2001, 0x17)
            got = self.call("_nv000919rm", GPU, REG_DESC, 0, 0) & 0xFFFFFFFF
            self.check(got == exp_val and self.trace == [w_op, r_op], f"indexed w={width}: got=0x{got:x} trace={self.trace}")

        for flags in (0x00, 0x60, 0xC0, 0xE0, 0x88, 0x90, 0xA8, 0xB0):
            self.reset(); self._set_reg_desc(flags, 0x1234, 0x2000, 1)
            got = self.call("_nv000919rm", GPU, REG_DESC, 0, 0) & 0xFFFFFFFF
            self.check(got == 0 and not any(t[0] in ("r32", "bar0_r", "w8", "w16", "w32") for t in self.trace), f"flags=0x{flags:x}")

    def _build_virt_rom(self, fields: list[tuple[int, int]], regs: list[tuple[int, int, int, int]],
                        field_stride: int = 3, reg_stride: int = 13) -> tuple[bytes, int, int]:
        rom, f_ptr, r_ptr = bytearray(128), 8, 64
        rom[f_ptr:f_ptr + 3] = bytes((1, field_stride, len(fields)))
        for i, (sel, bits) in enumerate(fields):
            struct.pack_into("<BH", rom, f_ptr + 3 + i * field_stride, sel, bits)
        rom[r_ptr:r_ptr + 3] = bytes((1, reg_stride, len(regs)))
        for i, (fl, addr, idx_a, idx_v) in enumerate(regs):
            struct.pack_into("<BIII", rom, r_ptr + 3 + i * reg_stride, fl, addr, idx_a, idx_v)
        return bytes(rom), f_ptr, r_ptr

    def _v_nv000354rm(self) -> None:
        self.reset(); self._wq(GPU + 0x20C8, 0)
        self.check((self.call("_nv000354rm", GPU, 5, 0, 0) & 0xFFFFFFFF) == 0, "null vbios -> 0")
        for sel, want in ((5, 0x1A), (4, 0x1A), (2, 0), (0, 0)):
            self.reset(); self.state["virt_ptrs_err"] = True
            got = self.call("_nv000354rm", GPU, sel, 0, 0) & 0xFFFFFFFF
            exp_hal = [("hal_160", sel)] if sel in (2, 4, 5) else []
            self.check(got == want and [t for t in self.trace if t[0] == "hal_160"] == exp_hal, f"fallback sel={sel}: {got:#x}")

        # Wider strides (field=5, reg=15) and selector 5 bitfield extraction.
        rom, fp, rp = self._build_virt_rom([(1, 0), (5, 0x0082)], [(0x30, 0x21004, 0, 0)], field_stride=5, reg_stride=15)
        self.reset(); self.state.update({"rom": rom, "field_ptr": fp, "reg_ptr": rp, "reads": {0x21004: 0b10100}})
        self.check((self.call("_nv000354rm", GPU, 5, 0, 0) & 0xFFFFFFFF) == 5, "wide-stride sel=5 -> 5")

        # Multi-selector-5 concat: read path sets [rbp+0x28] = cur_width (0x26646f) -> (0b10 << 3) | 0b101 = 0b10101.
        rom, fp, rp = self._build_virt_rom([(5, 0x0020), (5, 0x0440)], [(0x30, 0x1234, 0, 0), (0x30, 0x1238, 0, 0)])
        self.reset(); self.state.update({"rom": rom, "field_ptr": fp, "reg_ptr": rp, "reads": {0x1234: 0b10, 0x1238: 0b101}})
        self.check((self.call("_nv000354rm", GPU, 5, 0, 0) & 0xFFFFFFFF) == 0b10101, "multi-field cur_width shift")
        self.check(len([t for t in self.trace if t[0] == "unpack" and t[2] == "1b3d"]) == 2, "expected 2 reg unpacks")

        # Same reg index skips re-unpacking the register entry.
        rom, fp, rp = self._build_virt_rom([(5, 0x0020), (5, 0x0040)], [(0x30, 0x1234, 0, 0)])
        self.reset(); self.state.update({"rom": rom, "field_ptr": fp, "reg_ptr": rp, "reads": {0x1234: 0b101}})
        self.check((self.call("_nv000354rm", GPU, 5, 0, 0) & 0xFFFFFFFF) == 0b1101, "same-reg cached unpack")
        self.check(len([t for t in self.trace if t[0] == "unpack" and t[2] == "1b3d"]) == 1, "expected 1 cached reg unpack")

        # high < low still reads BAR0 and shifts with wrapped mask (0xffffffff) in stock _nv000354rm;
        # gp104_ram.rs line 116 guards against underflow and skips the field.
        rom, fp, rp = self._build_virt_rom([(5, (2 << 5) | 5)], [(0x30, 0x1234, 0, 0)])
        self.reset(); self.state.update({"rom": rom, "field_ptr": fp, "reg_ptr": rp, "reads": {0x1234: 0x12345678}})
        hl_ret = self.call("_nv000354rm", GPU, 5, 0, 0) & 0xFFFFFFFF
        self.check(hl_ret == (0x12345678 >> 5) and any(t[0] == "r32" and t[1] == 0x1234 for t in self.trace), f"high<low got=0x{hl_ret:x} trace={self.trace}")

        # OOB register index breaks before later fields and falls back to HAL.
        rom, fp, rp = self._build_virt_rom([(1, 0xFC00), (5, 0x0080)], [(0x30, 0x1234, 0, 0)])
        self.reset(); self.state.update({"rom": rom, "field_ptr": fp, "reg_ptr": rp, "hal_160_ret": 7})
        self.check((self.call("_nv000354rm", GPU, 5, 0, 0) & 0xFFFFFFFF) == 7, "OOB reg break -> HAL 7")

        # Selector 0 mapping: 0->0xcdfe60, 1->0xda7a64, 2->0x19bfcc0.
        for raw, want in ((0, 0xCDFE60), (1, 0xDA7A64), (2, 0x19BFCC0)):
            rom, fp, rp = self._build_virt_rom([(0, 0x0020)], [(0x30, 0x1234, 0, 0)])
            self.reset(); self.state.update({"rom": rom, "field_ptr": fp, "reg_ptr": rp, "reads": {0x1234: raw}})
            self.check((self.call("_nv000354rm", GPU, 0, 0, 0) & 0xFFFFFFFF) == want, f"sel=0 raw={raw}")

    def _build_mem_table(self, ver: int, hdr_sz: int, stride: int, rows: list[bytes]) -> bytes:
        hdr = bytearray(hdr_sz); hdr[0], hdr[1], hdr[2], hdr[3] = ver, hdr_sz, stride, len(rows)
        return bytes(hdr) + b"".join(r.ljust(stride, b"\x00")[:stride] for r in rows)

    def _v_nv000180rm(self) -> None:
        tbl_off, pad = 0x10, b"\x00" * 0x10
        self.reset(); self._wd(VBIOS + 0x3DC, 0)
        self.check((self.call("_nv000180rm", GPU, VBIOS, MEMSYS) & 0xFFFFFFFF) == STATUS_NOT_SUPP, "zero table off -> 0x56")

        for rom, want in (
            (pad + self._build_mem_table(0x20, 5, 5, [b"\x13\x00\x00\x00\x00"]), STATUS_NOT_SUPP),
            (pad + self._build_mem_table(0x10, 4, 5, [b"\x13\x00\x00\x00\x00"]), STATUS_ERR_FFFF),
            (pad + self._build_mem_table(0x10, 5, 5, []), STATUS_ERR_FFFF),
        ):
            self.reset(); self._wd(VBIOS + 0x3DC, tbl_off); self.state["rom"] = rom
            self.check((self.call("_nv000180rm", GPU, VBIOS, MEMSYS) & 0xFFFFFFFF) == want, f"bad hdr -> 0x{want:x}")

        # Exhaustive stride matrix 0..=25 plus max 255: stock accepts 4|5|7..=12|14|22.. (parity gap: gp104_ram.rs:185 rejects >=22).
        valid_strides = {4, 5, 7, 8, 9, 10, 11, 12, 14, 22, 23, 24, 25, 255}
        for stride in (*range(26), 255):
            self.reset(); self._wd(VBIOS + 0x3DC, tbl_off)
            self.state.update({"rom": pad + self._build_mem_table(0x10, 5, stride, [b"\x13\x00\x00\x00\x00"]), "virt_ptrs_err": True, "hal_160_ret": 1})
            got = self.call("_nv000180rm", GPU, VBIOS, MEMSYS) & 0xFFFFFFFF
            if stride in valid_strides:
                self.check(
                    got == STATUS_OK and self._rd(MEMSYS + 0xBC) == 1 and self._rd(MEMSYS + 0x0C) == 8,
                    f"stride={stride} got=0x{got:x} cnt={self._rd(MEMSYS + 0xBC)} ram={self._rd(MEMSYS + 0x0C)}",
                )
            else:
                self.check(got == STATUS_ERR_FFFF and any(t == ("assert", 0x5E3) for t in self.trace), f"stride={stride} got 0x{got:x}")

        # All 16 kind nibble encodings 0..=15 -> EXPECTED_RAM_TYPES.
        rows = [bytes(((1 << 4) | k, 0, 0, 0, 0)) for k in range(16)]
        self.reset(); self._wd(VBIOS + 0x3DC, tbl_off)
        self.state.update({"rom": pad + self._build_mem_table(0x10, 5, 5, rows), "virt_ptrs_err": True, "hal_160_ret": 1})
        self.check((self.call("_nv000180rm", GPU, VBIOS, MEMSYS) & 0xFFFFFFFF) == STATUS_ERR_4A, "16-kind count mismatch -> 0x4a")
        entries_ptr = struct.unpack("<Q", self.uc.mem_read(MEMSYS, 8))[0]
        self.check(self._rd(MEMSYS + 0xBC) == 15, "kind=15 skipped -> 15 entries")
        for k in range(15):
            self.check(self._rd(entries_ptr + k * 0x24 + 4) == EXPECTED_RAM_TYPES[k], f"kind={k} mismatch")
        self.check(any(t[:3] == ("log", 0xE6999A7, 0x65A0000) for t in self.trace), "kind=14 log missing")

        # End-to-end: _nv000180rm -> _nv000354rm -> _nv000919rm -> _nv053906rm (16-bit strap 0x12 -> GDDR5X=16).
        tbl = pad + self._build_mem_table(0x10, 5, 5, [bytes((0x28, 0, 0, 0, 0x10)), bytes((0x23, 0, 0, 0, 0x00))])
        vrom, fp, rp = self._build_virt_rom([(5, 4 << 5)], [(0x28, 0x1236, 0, 0)])
        self.reset(); self._wd(VBIOS + 0x3DC, tbl_off)
        self.state.update({"rom": tbl + vrom, "field_ptr": len(tbl) + fp, "reg_ptr": len(tbl) + rp, "reads": {0x1236: 0x00120000}})
        self.check((self.call("_nv000180rm", GPU, VBIOS, MEMSYS) & 0xFFFFFFFF) == STATUS_OK, "end-to-end OK")
        self.check(self._rd(MEMSYS + 0x0C) == 16 and self._rb(MEMSYS + 0x10) == 0x12, "selected RAM type=16, strap=0x12")
        self.check(any(t[0] == "bar0_r" and t[1] == 16 and t[2] == 0x1236 for t in self.trace), "did not reach _nv053906rm")

    def run_all(self) -> int:
        self._probe_protections()
        for fn in (self._v_nv029027rm, self._v_bar0_narrow_wrappers, self._v_nv049611rm,
                   self._v_nv060177rm, self._v_nv000919rm, self._v_nv000354rm, self._v_nv000180rm):
            fn()
        return self.checks


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=None, help="Path to 580.178.04 nv-kernel.o_binary")
    parser.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if reference binary is absent")
    args = parser.parse_args()
    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.exists():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing:
            print(f"SKIP: {msg}"); return 0
        print(f"ERROR: {msg}", file=sys.stderr); return 1
    if not binary.is_file():
        print(f"ERROR: reference 580.178.04 binary path is not a regular file: {binary}", file=sys.stderr); return 1
    if not args.no_verify:
        verify_580_binary(binary, REFERENCE_580_SHA256)
    print(f"OK: {Gp104RamOracle(binary).run_all()} gp104_ram binary oracle checks passed ({len(ROOTS)} functions)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
