#!/usr/bin/env python3
"""Unicorn binary oracle for the 6 stock 580.178.04 helpers behind nvdec_caps.rs.

Executes original `nv-kernel.o_binary` machine code under Unicorn (read-only)
with lower-level alloc/memset/memcpy/lock/BAR0/HAL hooks stubbed, verifying
return values, exact fixture-memory mutations, ordered call traces, low-byte vs
32-bit return-width checks, and callee-saved register preservation. Does not
read, compile, or execute any Rust source code, and touches no hardware.

Covered symbols:
  - _nv018405rm (0x12b210, 0x265 B): OBJBSP caps table builder (6 fuse IDs,
    OBJVBIOS+0x1690/91/94/95, vt[0x1f0]/vt[0x200]/vt[0x1f8]/vt[0x3d8]).
  - _nv022147rm (0x12b820, 0x3a5 B): NV0080_CTRL_CMD_NVDEC_GET_CAPS_V2
    (instance > 7 clamp, unconditional caps[0..8] zeroing, copy-out, SLI merge,
    and MIG/SMC instance remap).
  - _nv029007rm (0x5918e0, 0x8cf B): Turing OBJFUSE option reader (0xff000028,
    0xff000090, and 0xff000096..=0x9c status behavior).
  - _nv031119rm (0x5ef7c0, 0x0af B): Maxwell gpu+0x608 strap HAL (sel 0..=10).
  - _nv031120rm (0x5f53f0, 0x160 B): Pascal gpu+0x608 strap HAL (sel 0..=10).
  - _nv031121rm (0x5f6550, 0x188 B): GV100 gpu+0x608 strap HAL (sel 0..=10 and
    OBJVBIOS+0x2de override for sel 2).

Every check runs identically under `python3`, `python3 -O`, and `python3 -OO`
(no bare `assert`).
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402
from _stock_oracle import DATA, STACK, STOP, StockOracle  # noqa: E402

STATUS_OK = 0x00
STATUS_INVALID_STATE = 0x40
STATUS_NO_MEMORY = 0x51
STATUS_NOT_SUPPORTED = 0x56
STATUS_FUSE_UNSUPPORTED = 0xFFFF

REG_STRAP_0 = 0x22408
REG_STRAP_1 = 0x2240C
REG_FUSE_28 = 0x500
REG_FUSE_90 = 0xE04

LOCK_NAME_EXPECTED = b"deviceCtrlCmdBspGetCapsV2_PHYSICAL"

# Strictly non-overlapping fixture addresses inside DATA (0x20000 bytes).
GPU = DATA + 0x0000
GPU2 = DATA + 0x5000
GPU_RS_CTX = DATA + 0xA000
BSP0 = DATA + 0xB000
BSP1 = DATA + 0xC000
FUSE = DATA + 0xD000
VBIOS = DATA + 0xE000
CAPS_ALLOC = DATA + 0x10000
CAPS_BSP0 = DATA + 0x10100
CAPS_BSP1 = DATA + 0x10200
PARAMS = DATA + 0x10300
FUSE_OUT = DATA + 0x10400
MIG_CTX = DATA + 0x10500

# Indirect HAL hook addresses inside STOP region.
HOOK_FUSE_118 = STOP + 0x200
HOOK_FUSE_100 = STOP + 0x210
HOOK_BSP_1F0 = STOP + 0x220
HOOK_BSP_1F8 = STOP + 0x230
HOOK_BSP_200 = STOP + 0x240
HOOK_BSP_3D8 = STOP + 0x250
HOOK_GPU_778 = STOP + 0x260

EXPECTED_ROOTS: dict[str, tuple[int, int]] = {
    "_nv018405rm": (0x12B210, 0x265),
    "_nv022147rm": (0x12B820, 0x3A5),
    "_nv029007rm": (0x5918E0, 0x8CF),
    "_nv031119rm": (0x5EF7C0, 0x0AF),
    "_nv031120rm": (0x5F53F0, 0x160),
    "_nv031121rm": (0x5F6550, 0x188),
}
ROOTS = tuple(EXPECTED_ROOTS)
HOOKED = (
    "_nv030927rm", "_nv031390rm", "_nv031395rm", "_nv031424rm",
    "_nv031426rm", "_nv031478rm", "_nv031482rm", "_nv041776rm",
    "_nv041780rm", "_nv041838rm", "_nv046745rm", "_nv046752rm",
    "_nv047869rm", "_nv052687rm", "_nv052695rm", "_nv052705rm",
    "_nv053907rm",
)


class NvdecCapsOracle(StockOracle):
    def __init__(self, binary_path: Path) -> None:
        super().__init__(
            binary_path,
            ROOTS,
            HOOKED,
            (
                (HOOK_FUSE_118, "FUSE_118"),
                (HOOK_FUSE_100, "FUSE_100"),
                (HOOK_BSP_1F0, "BSP_1F0"),
                (HOOK_BSP_1F8, "BSP_1F8"),
                (HOOK_BSP_200, "BSP_200"),
                (HOOK_BSP_3D8, "BSP_3D8"),
                (HOOK_GPU_778, "GPU_778"),
            ),
        )
        from unicorn.x86_const import (
            UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14,
            UC_X86_REG_R15, UC_X86_REG_RBX,
        )
        self._callee_saved = (
            UC_X86_REG_RBX, UC_X86_REG_R12, UC_X86_REG_R13,
            UC_X86_REG_R14, UC_X86_REG_R15,
        )

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [],
            "fuse_regs": {}, "fuse_reg_reads": [],
            "fuse_opts": {}, "fuse_calls": [],
            "alloc_ret": CAPS_ALLOC, "alloc_sizes": [],
            "bsp_1f0_bytes": b"\x00\x00\x00\x00",
            "bsp_200_ret": 0, "bsp_3d8_ret": 0,
            "gpu_778_ret": 0, "gpu_778_calls": [],
            "calls": [], "diagnostics": [], "locks": [],
            "sli_enabled": False, "mig_enabled": False,
            "mig_find_ret": 0, "mig_remap_ret": 0, "mig_remapped_id": 0x1D,
            "gpu_iter": [], "gpu_iter_idx": 0, "gpu_mask": 0x01,
            "dev_gpu": GPU, "gpu_mode": 0x20, "gpu_idx": 0,
            "skip_gpu_ids": set(),
        }
        self.cpu.mem_write(DATA, bytes(0x11000))
        self.q(GPU + 0x1E78, FUSE)
        self.q(GPU + 0x20C8, VBIOS)
        self.q(GPU + 0x778, HOOK_GPU_778)
        self.d(GPU + 0xCAC, 0x20)
        self.q(FUSE + 0x118, HOOK_FUSE_118)
        self.q(FUSE + 0x100, HOOK_FUSE_100)
        self.q(BSP0 + 0x1F0, HOOK_BSP_1F0)
        self.q(BSP0 + 0x1F8, HOOK_BSP_1F8)
        self.q(BSP0 + 0x200, HOOK_BSP_200)
        self.q(BSP0 + 0x3D8, HOOK_BSP_3D8)
        self.q(GPU_RS_CTX + 0x128, GPU_RS_CTX + 0x200)
        self.q(GPU_RS_CTX + 0x2E0, GPU)

    def u64(self, addr: int) -> int:
        return struct.unpack("<Q", self.cpu.mem_read(addr, 8))[0]

    def _cstr(self, addr: int) -> bytes:
        raw = bytes(self.cpu.mem_read(addr, 64))
        end = raw.find(b"\x00")
        return raw if end == -1 else raw[:end]

    def call_checked(self, name: str, *arguments: int) -> int:
        sentinels = {
            reg: 0xC100_0000_0000_0001 + (idx << 48)
            for idx, reg in enumerate(self._callee_saved)
        }
        for reg, val in sentinels.items():
            self.cpu.reg_write(reg, val)
        ret = self.call(name, *arguments)
        # StockOracle.call sets RBP to STACK + 0x8000 without validating it on return.
        expected_rbp = STACK + 0x8000
        got_rbp = self.cpu.reg_read(self._rbp)
        if got_rbp != expected_rbp:
            raise RuntimeError(f"{name} clobbered rbp: {got_rbp:#x} != {expected_rbp:#x}")
        for reg, expected in sentinels.items():
            got = self.cpu.reg_read(reg)
            if got != expected:
                raise RuntimeError(f"{name} clobbered callee-saved reg {reg}: {got:#x} != {expected:#x}")
        return ret

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv052687rm":
                self.state["alloc_sizes"].append(args[0] & 0xFFFFFFFF)
                self.state["calls"].append(("alloc", args[0] & 0xFFFFFFFF))
                ret = self.state["alloc_ret"]
            elif name == "_nv052705rm":
                dst, fill, count = args[0], args[1] & 0xFF, args[2] & 0xFFFFFFFF
                self.state["calls"].append(("memset", dst, fill, count))
                emu.mem_write(dst, bytes([fill]) * count)
            elif name == "_nv052695rm":
                dst, dlen, src, slen = args[0], args[1] & 0xFFFFFFFF, args[2], args[3] & 0xFFFFFFFF
                self.state["calls"].append(("memcpy", dst, dlen, src, slen))
                emu.mem_write(dst, bytes(emu.mem_read(src, min(dlen, slen))))
            elif name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert45", args[0] & 0xFFFFFFFF))
            elif name == "_nv046752rm":
                self.state["diagnostics"].append(("assert52", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF))
            elif name == "_nv053907rm":
                ret = self._read_bar0(args[3])
            elif name == "FUSE_118":
                opt, out_ptr = args[2] & 0xFFFFFFFF, args[3]
                self.state["fuse_calls"].append(opt)
                self.state["calls"].append(("fuse_118", opt))
                st, val = self.state["fuse_opts"].get(opt, (STATUS_FUSE_UNSUPPORTED, None))
                if val is not None:
                    self.d(out_ptr, val)
                ret = st
            elif name == "FUSE_100":
                reg, out_ptr = args[2] & 0xFFFFFFFF, args[3]
                self.state["fuse_reg_reads"].append(reg)
                self.d(out_ptr, self.state["fuse_regs"].get(reg, 0))
            elif name == "BSP_1F0":
                dst, count = args[2], args[3] & 0xFFFFFFFF
                self.state["calls"].append(("bsp_1f0", count))
                emu.mem_write(dst, self.state["bsp_1f0_bytes"][:count])
            elif name == "BSP_1F8":
                self.state["calls"].append(("bsp_1f8", args[2]))
            elif name == "BSP_200":
                self.state["calls"].append(("bsp_200",))
                ret = self.state["bsp_200_ret"]
            elif name == "BSP_3D8":
                self.state["calls"].append(("bsp_3d8",))
                ret = self.state["bsp_3d8_ret"]
            elif name == "GPU_778":
                self.state["gpu_778_calls"].append(args[1] & 0xFFFFFFFF)
                ret = self.state["gpu_778_ret"]
            elif name == "_nv031395rm":
                ret = self.state["gpu_mask"]
            elif name == "_nv031426rm":
                ret = self.state["dev_gpu"]
            elif name == "_nv031390rm":
                ret = 1 if self.state["sli_enabled"] else 0
            elif name == "_nv031478rm":
                self.state["locks"].append(("lock", args[1] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF, self._cstr(args[4])))
            elif name == "_nv031482rm":
                self.state["locks"].append(("unlock", args[1] & 0xFFFFFFFF))
            elif name == "_nv031424rm":
                idx = self.state["gpu_iter_idx"]
                if idx < len(self.state["gpu_iter"]):
                    ret = self.state["gpu_iter"][idx]
                    self.state["gpu_iter_idx"] = idx + 1
            elif name == "_nv030927rm":
                ret = 1 if args[0] not in self.state["skip_gpu_ids"] else 0
            elif name == "_nv041838rm":
                ret = 1 if self.state["mig_enabled"] else 0
            elif name == "_nv041776rm":
                self.q(args[3], MIG_CTX)
                self.q(args[3] + 8, 0xCAFE)
                ret = self.state["mig_find_ret"]
            elif name == "_nv041780rm":
                self.state["calls"].append(("mig_remap", args[4] & 0xFFFFFFFF))
                self.d(args[5], self.state["mig_remapped_id"])
                ret = self.state["mig_remap_ret"]
            else:
                raise AssertionError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run


def run_checks(h: NvdecCapsOracle) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 0. Exact stock symbol offsets and sizes.
    for sym, (addr, size) in EXPECTED_ROOTS.items():
        info = h.by_name[sym]
        check(
            f"sym_{sym}",
            info["st_value"] == addr and info["st_size"] == size,
            f"got ({info['st_value']:#x}, {info['st_size']:#x}) expected ({addr:#x}, {size:#x})",
        )

    # 1. _nv018405rm guards (already initialized, OOM).
    h.reset_state()
    h.q(BSP0 + 0x4B8, CAPS_BSP0)
    rc = h.call_checked("_nv018405rm", GPU, BSP0)
    check(
        "nv018405_already_init",
        rc == STATUS_INVALID_STATE
        and h.state["diagnostics"] == [("log", 0xE07A19B, 0x930000, 0), ("assert45", 0x93)]
        and not h.state["alloc_sizes"] and not h.state["fuse_calls"],
        f"rc={rc:#x} diag={h.state['diagnostics']}",
    )

    h.reset_state()
    h.state["alloc_ret"] = 0
    rc = h.call_checked("_nv018405rm", GPU, BSP0)
    check(
        "nv018405_oom",
        rc == STATUS_NO_MEMORY
        and h.state["alloc_sizes"] == [8]
        and h.state["diagnostics"] == [("log", 0xE07A19B, 0x960000, 0), ("assert45", 0x96)]
        and h.u64(BSP0 + 0x4B8) == 0 and not h.state["fuse_calls"],
        f"rc={rc:#x} diag={h.state['diagnostics']}",
    )

    # 2. _nv018405rm fuse queries, order, stale-stack protection, and active-low bit 0.
    h.reset_state()
    h.state["fuse_opts"] = {
        0xFF000028: (STATUS_OK, 0),
        0xFF000090: (STATUS_OK, 1),
        0xFF000099: (STATUS_OK, 0),
        0xFF00009A: (STATUS_OK, 1),
        0xFF00009B: (STATUS_OK, 1),
        0xFF00009C: (STATUS_OK, 1),
    }
    h.state["bsp_1f0_bytes"] = b"\x03\x02\x01\x00"
    h.state["bsp_3d8_ret"] = 0x101  # low byte 1 -> sets bit 6
    rc = h.call_checked("_nv018405rm", GPU, BSP0)
    caps = bytes(h.cpu.mem_read(CAPS_ALLOC, 8))
    check(
        "nv018405_all_fuses_set",
        rc == STATUS_OK
        and h.u64(BSP0 + 0x4B8) == CAPS_ALLOC
        and h.state["fuse_calls"] == [0xFF000028, 0xFF000090, 0xFF000099, 0xFF00009A, 0xFF00009B, 0xFF00009C]
        and caps == bytes([0x41, 0x01, 0x01, 0x03, 0x03, 0x02, 0x01, 0x00])
        and ("bsp_1f0", 4) in h.state["calls"]
        and ("bsp_1f8", CAPS_ALLOC) in h.state["calls"],
        f"rc={rc:#x} caps={caps.hex()} calls={h.state['calls']}",
    )

    h.reset_state()
    h.state["fuse_opts"] = {
        0xFF000028: (STATUS_FUSE_UNSUPPORTED, 0),  # non-zero status suppresses active-low bit 0
        0xFF000090: (STATUS_OK, 0),
        0xFF000099: (STATUS_FUSE_UNSUPPORTED, 1),  # non-zero status suppresses bit
        0xFF00009A: (STATUS_FUSE_UNSUPPORTED, 1),
        0xFF00009B: (STATUS_FUSE_UNSUPPORTED, 1),
        0xFF00009C: (STATUS_FUSE_UNSUPPORTED, 1),
    }
    h.state["bsp_200_ret"] = 0x100  # low byte 0 -> must NOT mask caps[4], must call vt[0x1f8]
    h.state["bsp_3d8_ret"] = 0x100  # low byte 0 -> must NOT set bit 6
    h.state["bsp_1f0_bytes"] = b"\xFF\x00\x00\x00"
    rc = h.call_checked("_nv018405rm", GPU, BSP0)
    caps = bytes(h.cpu.mem_read(CAPS_ALLOC, 8))
    check(
        "nv018405_low_byte_and_status_gate",
        rc == STATUS_OK
        and caps == bytes([0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00])
        and ("bsp_1f8", CAPS_ALLOC) in h.state["calls"],
        f"caps={caps.hex()} calls={h.state['calls']}",
    )

    # 3. _nv018405rm VP8 fused mask (0xeb) and OBJVBIOS+0x1690/91/94/95 one-hot + NULL vbios.
    h.reset_state()
    h.q(GPU + 0x20C8, 0)
    h.state["bsp_1f0_bytes"] = b"\xFF\xAA\x55\x00"
    h.state["bsp_200_ret"] = 0x101  # low byte 1 -> clears bits 2 & 4 (0x14), skips vt[0x1f8]
    rc = h.call_checked("_nv018405rm", GPU, BSP0)
    caps = bytes(h.cpu.mem_read(CAPS_ALLOC, 8))
    check(
        "nv018405_vp8_fused_and_null_vbios",
        rc == STATUS_OK
        and caps == bytes([0x00, 0x00, 0x00, 0x00, 0xEB, 0xAA, 0x55, 0x00])
        and all(c[0] != "bsp_1f8" for c in h.state["calls"]),
        f"caps={caps.hex()} calls={h.state['calls']}",
    )

    for vb_off, exp_prefix in (
        (0x1690, bytes([0x00, 0x00, 0x01, 0x00])),
        (0x1691, bytes([0x00, 0x01, 0x00, 0x00])),
        (0x1694, bytes([0x00, 0x00, 0x00, 0x02])),
        (0x1695, bytes([0x00, 0x00, 0x00, 0x01])),
    ):
        h.reset_state()
        h.cpu.mem_write(VBIOS + vb_off, b"\x02")
        rc = h.call_checked("_nv018405rm", GPU, BSP0)
        got_prefix = bytes(h.cpu.mem_read(CAPS_ALLOC, 4))
        check(
            f"nv018405_vbios_{vb_off:#x}",
            rc == STATUS_OK and got_prefix == exp_prefix,
            f"got={got_prefix.hex()} expected={exp_prefix.hex()}",
        )

    # 4. _nv022147rm single-GPU copy, instance > 7 clamp, missing decoder/caps zeroing.
    h.reset_state()
    caps0 = bytes([0x41, 0x01, 0x01, 0x03, 0x16, 0x00, 0x00, 0x00])
    h.cpu.mem_write(CAPS_BSP0, caps0)
    h.q(BSP0 + 0x4B8, CAPS_BSP0)
    h.q(GPU + 0x2080, BSP0)
    h.cpu.mem_write(PARAMS, b"\xAA" * 8 + struct.pack("<I", 0))
    rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
    check(
        "nv022147_single_ok",
        rc == STATUS_OK
        and bytes(h.cpu.mem_read(PARAMS, 8)) == caps0
        and h.u32(PARAMS + 8) == 0
        and h.state["locks"] == [
            ("lock", 0, 1, LOCK_NAME_EXPECTED),
            ("lock", 0, 0, LOCK_NAME_EXPECTED),
        ],
        f"rc={rc:#x} params={bytes(h.cpu.mem_read(PARAMS, 12)).hex()} locks={h.state['locks']}",
    )

    for bad_inst in (8, 0xFFFFFFFF):
        h.reset_state()
        h.cpu.mem_write(CAPS_BSP0, caps0)
        h.q(BSP0 + 0x4B8, CAPS_BSP0)
        h.q(GPU + 0x2080, BSP0)
        h.cpu.mem_write(PARAMS, b"\xAA" * 8 + struct.pack("<I", bad_inst))
        rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
        check(
            f"nv022147_clamp_inst_{bad_inst:#x}",
            rc == STATUS_OK
            and bytes(h.cpu.mem_read(PARAMS, 8)) == caps0
            and h.u32(PARAMS + 8) == 0
            and ("log", 0xE07A19B, 0x1CA1000, bad_inst) in h.state["diagnostics"],
            f"rc={rc:#x} inst={h.u32(PARAMS + 8)}",
        )

    h.reset_state()
    h.cpu.mem_write(PARAMS, b"\xAA" * 8 + struct.pack("<I", 1))
    rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
    check(
        "nv022147_missing_decoder_zeroes_caps",
        rc == STATUS_NOT_SUPPORTED
        and bytes(h.cpu.mem_read(PARAMS, 8)) == b"\x00" * 8
        and h.u32(PARAMS + 8) == 1,
        f"rc={rc:#x} params={bytes(h.cpu.mem_read(PARAMS, 12)).hex()}",
    )

    h.reset_state()
    h.q(GPU + 0x2080, BSP0)  # bsp exists, bsp+0x4b8 == 0
    h.cpu.mem_write(PARAMS, b"\xAA" * 8 + struct.pack("<I", 8))
    rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
    check(
        "nv022147_null_caps_zeroes_and_clamps",
        rc == STATUS_NOT_SUPPORTED
        and bytes(h.cpu.mem_read(PARAMS, 12)) == b"\x00" * 12,
        f"rc={rc:#x} params={bytes(h.cpu.mem_read(PARAMS, 12)).hex()}",
    )

    # 5. _nv022147rm SLI two-GPU bitwise-AND merge mask.
    h.reset_state()
    caps_a = bytes([0x41, 0x01, 0x01, 0x03, 0x36, 0xAA, 0x55, 0xFF])
    caps_b = bytes([0x00, 0x00, 0x01, 0x01, 0x20, 0x00, 0x00, 0x00])
    h.cpu.mem_write(CAPS_BSP0, caps_a)
    h.cpu.mem_write(CAPS_BSP1, caps_b)
    h.q(BSP0 + 0x4B8, CAPS_BSP0)
    h.q(BSP1 + 0x4B8, CAPS_BSP1)
    h.q(GPU + 0x2080, BSP0)
    h.q(GPU2 + 0x2080, BSP1)
    h.d(GPU + 0xCAC, 0x01)
    h.state["sli_enabled"] = True
    h.state["dev_gpu"] = GPU
    h.state["gpu_iter"] = [GPU, GPU2]
    h.cpu.mem_write(PARAMS, b"\x00" * 12)
    rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
    merged = bytes(h.cpu.mem_read(PARAMS, 8))
    check(
        "nv022147_sli_merge_mask",
        rc == STATUS_OK and merged == bytes([0x40, 0x00, 0x01, 0x01, 0x22, 0xAA, 0x55, 0xFF]),
        f"rc={rc:#x} merged={merged.hex()}",
    )

    # 6. _nv022147rm MIG/SMC remap and error path.
    h.reset_state()
    h.cpu.mem_write(CAPS_BSP1, caps0)
    h.q(BSP1 + 0x4B8, CAPS_BSP1)
    h.q(GPU + 0x2080 + 8, BSP1)
    h.q(GPU + 0x1FC8, MIG_CTX)
    h.state["mig_enabled"] = True
    h.state["mig_remapped_id"] = 0x1E  # 0x1e - 0x1d == physical decoder 1
    h.cpu.mem_write(PARAMS, b"\x00" * 8 + struct.pack("<I", 0))
    rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
    check(
        "nv022147_mig_remap_ok",
        rc == STATUS_OK
        and ("mig_remap", 0x1D) in h.state["calls"]
        and bytes(h.cpu.mem_read(PARAMS, 8)) == caps0,
        f"rc={rc:#x} calls={h.state['calls']}",
    )

    h.reset_state()
    h.q(GPU + 0x1FC8, MIG_CTX)
    h.state["mig_enabled"] = True
    h.state["mig_find_ret"] = STATUS_INVALID_STATE
    h.cpu.mem_write(PARAMS, b"\xAA" * 8 + struct.pack("<I", 0))
    rc = h.call_checked("_nv022147rm", GPU_RS_CTX, PARAMS)
    check(
        "nv022147_mig_find_fail",
        rc == STATUS_INVALID_STATE
        and ("log", 0xE07A19B, 0x1DE1000, STATUS_INVALID_STATE) in h.state["diagnostics"]
        and ("assert52", 4, STATUS_INVALID_STATE, 0x1DE) in h.state["diagnostics"],
        f"rc={rc:#x} diag={h.state['diagnostics']}",
    )

    # 7. _nv029007rm (Turing fuse reader): 0xff000028, 0xff000090, 0xff000096..=0x9c.
    for opt, reg in ((0xFF000028, REG_FUSE_28), (0xFF000090, REG_FUSE_90)):
        for raw, exp in ((0xFFFFFFFE, 0), (0x00000001, 1)):
            h.reset_state()
            h.state["fuse_regs"] = {reg: raw}
            h.d(FUSE_OUT, 0xDEADBEEF)
            rc = h.call_checked("_nv029007rm", GPU, FUSE, opt, FUSE_OUT)
            check(
                f"nv029007_{opt:#x}_{exp}",
                rc == STATUS_OK and h.u32(FUSE_OUT) == exp and h.state["fuse_reg_reads"] == [reg],
                f"rc={rc:#x} val={h.u32(FUSE_OUT):#x} reads={h.state['fuse_reg_reads']}",
            )

    for opt, exp_rc in (
        (0xFF000096, STATUS_NOT_SUPPORTED),
        (0xFF000097, STATUS_NOT_SUPPORTED),
        (0xFF000099, STATUS_FUSE_UNSUPPORTED),
        (0xFF00009A, STATUS_FUSE_UNSUPPORTED),
        (0xFF00009B, STATUS_FUSE_UNSUPPORTED),
        (0xFF00009C, STATUS_FUSE_UNSUPPORTED),
    ):
        h.reset_state()
        h.d(FUSE_OUT, 0xDEADBEEF)
        rc = h.call_checked("_nv029007rm", GPU, FUSE, opt, FUSE_OUT)
        check(
            f"nv029007_unsupported_{opt:#x}",
            rc == exp_rc and h.u32(FUSE_OUT) == 0xDEADBEEF and not h.state["fuse_reg_reads"],
            f"rc={rc:#x} expected={exp_rc:#x}",
        )

    # 8. Strap HALs: _nv031119rm (Maxwell), _nv031120rm (Pascal), _nv031121rm (GV100).
    base_sels = (
        (0, REG_STRAP_0, 0),
        (1, REG_STRAP_1, 0),
        (2, REG_STRAP_1, 1),
    )
    ext_sels = (
        (3, REG_STRAP_0, 28),
        (4, REG_STRAP_0, 29),
        (5, REG_STRAP_0, 30),
        (6, REG_STRAP_0, 31),
    )
    for fn, log_pair, has_ext in (
        ("_nv031119rm", (0xE2F585D, 0x44B1000), False),
        ("_nv031120rm", (0xE1E8AB8, 0x0EB1000), True),
        ("_nv031121rm", (0xEBE3200, 0x1921000), True),
    ):
        for sel, reg, bit in base_sels + (ext_sels if has_ext else ()):
            for bit_val in (0, 1):
                h.reset_state()
                h.q(GPU + 0x20C8, 0)
                h.state["bar0"] = {reg: (1 << bit) if bit_val else (0xFFFFFFFF ^ (1 << bit))}
                got = h.call_checked(fn, GPU, sel)
                check(
                    f"{fn}_sel{sel}_b{bit_val}",
                    got == bit_val and h.state["bar0_reads"] == [reg],
                    f"got={got} reads={[hex(x) for x in h.state['bar0_reads']]}",
                )
        zero_sels = range(7, 10) if has_ext else range(3, 10)
        for sel in zero_sels:
            h.reset_state()
            h.state["bar0"] = {REG_STRAP_0: 0xFFFFFFFF, REG_STRAP_1: 0xFFFFFFFF}
            got = h.call_checked(fn, GPU, sel)
            check(
                f"{fn}_sel{sel}_zero",
                got == 0 and not h.state["bar0_reads"] and not h.state["diagnostics"],
                f"got={got} reads={h.state['bar0_reads']} diag={h.state['diagnostics']}",
            )
        h.reset_state()
        got = h.call_checked(fn, GPU, 10)
        check(
            f"{fn}_sel10_log",
            got == 0 and h.state["diagnostics"] == [("log", log_pair[0], log_pair[1], 10)],
            f"got={got} diag={h.state['diagnostics']}",
        )

    # _nv031121rm sel=2 OBJVBIOS+0x2de override tail-calls gpu->vt[0x778].
    h.reset_state()
    h.cpu.mem_write(VBIOS + 0x2DE, b"\x01")
    h.state["gpu_778_ret"] = 1
    got = h.call_checked("_nv031121rm", GPU, 2)
    check(
        "nv031121_sel2_vbios_override",
        got == 1 and h.state["gpu_778_calls"] == [2] and not h.state["bar0_reads"],
        f"got={got} calls={h.state['gpu_778_calls']} reads={h.state['bar0_reads']}",
    )

    h.reset_state()
    h.cpu.mem_write(VBIOS + 0x2DE, b"\x00")
    h.state["bar0"] = {REG_STRAP_1: 0x2}
    got = h.call_checked("_nv031121rm", GPU, 2)
    check(
        "nv031121_sel2_no_override",
        got == 1 and not h.state["gpu_778_calls"] and h.state["bar0_reads"] == [REG_STRAP_1],
        f"got={got} reads={h.state['bar0_reads']}",
    )

    return passed


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__.splitlines()[0] if __doc__ else "Unicorn binary oracle for nvdec_caps stock helpers."
    )
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
    args = parser.parse_args()

    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.exists():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing and args.binary is None:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1
    if not binary.is_file():
        print(f"ERROR: reference 580.178.04 binary is not a regular file: {binary}", file=sys.stderr)
        return 1

    verify_580_binary(binary, REFERENCE_580_SHA256)
    passed = run_checks(NvdecCapsOracle(binary))
    print(f"OK: {passed} nvdec_caps Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
