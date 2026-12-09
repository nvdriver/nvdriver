#!/usr/bin/env python3
"""Generate safe byte codecs; layout oracle remains independent C evidence."""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "src/common/abi/src/lib.rs"
KERNEL_TARGET = ROOT / "src/common/abi/src/kernel.rs"
C_HEADER_TARGET = ROOT / "kernel-open/nvidia/nv_rs_kernel_abi.h"

# The Rust<->C kernel-shim lease. This is the one source for the Rust type and
# the C header; the C `_Static_assert`s and the Rust layout test use these values.
KERNEL_FIELDS = [
    ("gpu", "u32", 0),
    ("key", "u64", 8),
    ("offset", "u64", 16),
    ("io_phys", "u64", 24),
    ("bytes", "u64", 32),
]
KERNEL_SIZE = 40
KERNEL_ALIGN = 8

# field name, Rust type, wire offset. u8 flags deliberately preserve unknown values.
S = [
    (
        "PciInfo",
        12,
        [
            ("domain", "u32", 0),
            ("bus", "u8", 4),
            ("slot", "u8", 5),
            ("function", "u8", 6),
            ("vendor_id", "u16", 8),
            ("device_id", "u16", 10),
        ],
    ),
    ("IoctlXfer", 16, [("cmd", "u32", 0), ("size", "u32", 4), ("ptr", "u64", 8)]),
    (
        "CardInfo",
        72,
        [
            ("valid", "u8", 0),
            ("pci_info", "PciInfo", 4),
            ("gpu_id", "u32", 16),
            ("interrupt_line", "u16", 20),
            ("reg_address", "u64", 24),
            ("reg_size", "u64", 32),
            ("fb_address", "u64", 40),
            ("fb_size", "u64", 48),
            ("minor_number", "u32", 56),
            ("dev_name", "[u8; 10]", 60),
        ],
    ),
    (
        "AllocOsEvent",
        16,
        [
            ("h_client", "u32", 0),
            ("h_device", "u32", 4),
            ("fd", "u32", 8),
            ("status", "u32", 12),
        ],
    ),
    (
        "FreeOsEvent",
        16,
        [
            ("h_client", "u32", 0),
            ("h_device", "u32", 4),
            ("fd", "u32", 8),
            ("status", "u32", 12),
        ],
    ),
    (
        "StatusCode",
        12,
        [
            ("domain", "u32", 0),
            ("bus", "u8", 4),
            ("slot", "u8", 5),
            ("status", "u32", 8),
        ],
    ),
    (
        "RmApiVersion",
        72,
        [("cmd", "u32", 0), ("reply", "u32", 4), ("version_string", "[u8; 64]", 8)],
    ),
    ("QueryDeviceIntr", 8, [("intr_status", "u32", 0), ("status", "u32", 4)]),
    ("SysParams", 8, [("memblock_size", "u64", 0)]),
    ("RegisterFd", 4, [("ctl_fd", "i32", 0)]),
    (
        "ExportDmaBuf",
        2608,
        [
            ("fd", "i32", 0),
            ("h_client", "u32", 4),
            ("total_objects", "u32", 8),
            ("num_objects", "u32", 12),
            ("index", "u32", 16),
            ("total_size", "u64", 24),
            ("mapping_type", "u8", 32),
            ("allow_mmap", "u8", 33),
            ("handles", "[u32; 128]", 36),
            ("offsets", "[u64; 128]", 552),
            ("sizes", "[u64; 128]", 1576),
            ("status", "u32", 2600),
        ],
    ),
    ("WaitOpenComplete", 8, [("rc", "i32", 0), ("adapter_status", "u32", 4)]),
    (
        "RmControl",
        32,
        [
            ("h_client", "u32", 0),
            ("h_object", "u32", 4),
            ("cmd", "u32", 8),
            ("flags", "u32", 12),
            ("params", "u64", 16),
            ("params_size", "u32", 24),
            ("status", "u32", 28),
        ],
    ),
    (
        "RmAlloc",
        48,
        [
            ("h_root", "u32", 0),
            ("h_parent", "u32", 4),
            ("h_new", "u32", 8),
            ("class", "u32", 12),
            ("params", "u64", 16),
            ("rights", "u64", 24),
            ("params_size", "u32", 32),
            ("flags", "u32", 36),
            ("status", "u32", 40),
        ],
    ),
    (
        "RmFree",
        16,
        [
            ("h_root", "u32", 0),
            ("h_parent", "u32", 4),
            ("h_object", "u32", 8),
            ("status", "u32", 12),
        ],
    ),
    # Kernel-mode NvRmMapMemory (`_nv014202rm`): 0x38 B, status at 0x28, the
    # dispatcher-normalized caching flags at 0x2c, the DMA descriptor at 0x30.
    (
        "Nvos33",
        0x38,
        [
            ("h_client", "u32", 0),
            ("h_device", "u32", 4),
            ("h_memory", "u32", 8),
            ("flags", "u32", 12),
            ("offset", "u64", 16),
            ("length", "u64", 24),
            ("linear_address", "u64", 32),
            ("status", "u32", 40),
            ("flags2", "u32", 44),
            ("descriptor", "u32", 48),
            ("reserved", "u32", 52),
        ],
    ),
    # NVOS46 (`_nv000659rm`): 0x40 B, flags at 0x20, kindOverride at 0x28,
    # dmaOffset at 0x30, status at 0x38.
    (
        "Nvos46",
        0x40,
        [
            ("h_client", "u32", 0),
            ("h_device", "u32", 4),
            ("h_dma", "u32", 8),
            ("h_memory", "u32", 12),
            ("offset", "u64", 16),
            ("length", "u64", 24),
            ("flags", "u32", 32),
            ("flags2", "u32", 36),
            ("kind_override", "u32", 40),
            ("reserved", "u32", 44),
            ("dma_offset", "u64", 48),
            ("status", "u32", 56),
            ("reserved2", "u32", 60),
        ],
    ),
    # NVOS54 (`_nv000652rm`): 0x20 B; offsets also asserted against the
    # shipped `NVOS54_PARAMETERS` by tests/oracles/compat-layout.c.
    (
        "Nvos54",
        0x20,
        [
            ("h_client", "u32", 0),
            ("h_object", "u32", 4),
            ("cmd", "u32", 8),
            ("flags", "u32", 12),
            ("params", "u64", 16),
            ("params_size", "u32", 24),
            ("status", "u32", 28),
        ],
    ),
    # NVOS34 (`_nv000666rm`): 0x20 B unmap, status at 0x18. Unmaps the
    # `pLinearAddress` a NVOS33 returned.
    (
        "Nvos34",
        0x20,
        [
            ("h_client", "u32", 0),
            ("h_device", "u32", 4),
            ("h_memory", "u32", 8),
            ("flags", "u32", 12),
            ("linear_address", "u64", 16),
            ("status", "u32", 24),
            ("reserved", "u32", 28),
        ],
    ),
    # NVOS47 (`_nv000664rm`): 0x30 B unmap of a NVOS46 DMA mapping,
    # status at 0x28; flags at 0x10, dmaOffset at 0x18, size at 0x20.
    (
        "Nvos47",
        0x30,
        [
            ("h_client", "u32", 0),
            ("h_device", "u32", 4),
            ("h_dma", "u32", 8),
            ("h_memory", "u32", 12),
            ("flags", "u32", 16),
            ("reserved", "u32", 20),
            ("dma_offset", "u64", 24),
            ("size", "u64", 32),
            ("status", "u32", 40),
            ("reserved2", "u32", 44),
        ],
    ),
    # NVOS55 (`_nv000654rm`): 0x1c B dup-object, status at 0x18.
    (
        "Nvos55",
        0x1C,
        [
            ("h_client", "u32", 0),
            ("h_parent", "u32", 4),
            ("h_object_new", "u32", 8),
            ("h_client_src", "u32", 12),
            ("h_object_src", "u32", 16),
            ("reserved", "u32", 20),
            ("status", "u32", 24),
        ],
    ),
    # NVOS57 (`_nv000663rm`): 0x18 B share, status at 0x14. The policy
    # starts at +8: target, accessMask, type (u16), action (u8).
    (
        "Nvos57",
        0x18,
        [
            ("h_client", "u32", 0),
            ("h_object", "u32", 4),
            ("target", "u32", 8),
            ("access_mask", "u32", 12),
            ("share_type", "u16", 16),
            ("action", "u8", 18),
            ("reserved", "u8", 19),
            ("status", "u32", 20),
        ],
    ),
    # NVOS39 (`_nv000643rm`): 0x38 B deprecated alloc-context-DMA2,
    # status at 0x30.
    (
        "Nvos39",
        0x38,
        [
            ("h_client", "u32", 0),
            ("h_subdev", "u32", 4),
            ("h_object_new", "u32", 8),
            ("h_class", "u32", 12),
            ("flags", "u32", 16),
            ("reserved", "u32", 20),
            ("h_memory", "u32", 24),
            ("offset", "u64", 32),
            ("limit", "u64", 40),
            ("status", "u32", 48),
            ("reserved2", "u32", 52),
        ],
    ),
    # NVOS49 (`_nv000648rm`): 0x10 B deprecated bind-context-DMA, status
    # at 0x0c.
    (
        "Nvos49",
        0x10,
        [
            ("h_client", "u32", 0),
            ("h_channel", "u32", 4),
            ("h_ctx_dma", "u32", 8),
            ("status", "u32", 12),
        ],
    ),
]

HEAD = """//! NVIDIA 580.178.04 native x86_64 wire layouts. Generated by tools/generate_abi.py.
//! Pointer-shaped fields are opaque integers. Codecs never access caller addresses.
#![no_std]
#![forbid(unsafe_code)]
pub mod kernel;
pub use kernel::{Bar1Lease, LeaseKey};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError { Length { expected: usize, actual: usize } }
pub trait Wire: Sized { const SIZE: usize; fn decode(bytes: &[u8]) -> Result<Self, WireError>; fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError>; }
fn check(bytes: &[u8], expected: usize) -> Result<(), WireError> { if bytes.len() == expected { Ok(()) } else { Err(WireError::Length { expected, actual: bytes.len() }) } }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct NvStatus(pub u32);
impl NvStatus { pub const OK: Self = Self(0); pub const INVALID_ARGUMENT: Self = Self(0x1f); pub const INVALID_CLASS: Self = Self(0x22); pub const INVALID_LOCK_STATE: Self = Self(0x2f); pub const INSUFFICIENT_RESOURCES: Self = Self(0x1a); pub const NOT_SUPPORTED: Self = Self(0x56); pub const STATE_IN_USE: Self = Self(0x63); }
pub const RM_CONTROL_IOCTL: u32 = 0xc020462a;
pub const RM_ALLOC_IOCTL: u32 = 0xc030462b;
pub const RM_FREE_IOCTL: u32 = 0xc0104629;
pub const DRIVER_VERSION: &[u8] = b"580.178.04";
"""

SIZE = {"u8": 1, "u16": 2, "u32": 4, "i32": 4, "u64": 8, "PciInfo": 12}


def find_rustfmt() -> str:
    env_rustfmt = os.environ.get("RUSTFMT")
    if env_rustfmt:
        return env_rustfmt
    which = shutil.which("rustfmt")
    if which:
        return which
    candidates = []
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        candidates.append(Path(cargo_home) / "bin/rustfmt")
    candidates.append(Path.home() / ".cargo/bin/rustfmt")
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    raise SystemExit("rustfmt not found; set RUSTFMT or add rustfmt to PATH")


def render_source() -> str:
    code = [HEAD]
    for name, n, fields in S:
        code += (
            [
                "#[derive(Clone, Copy, Debug, PartialEq, Eq)]",
                "#[repr(C)]",
                f"pub struct {name} {{",
            ]
            + [f"    pub {f}: {t}," for f, t, o in fields]
            + [
                "}",
                f"impl {name} {{",
            ]
            + [f"    pub const OFFSET_{f.upper()}: usize = {o};" for f, t, o in fields]
            + [
                "}",
                f"impl Wire for {name} {{",
                f"const SIZE: usize = {n};",
                "fn decode(bytes: &[u8]) -> Result<Self, WireError> { check(bytes, Self::SIZE)?;",
            ]
        )
        for f, t, o in fields:
            a = re.fullmatch(r"\[(\w+); (\d+)\]", t)
            if a:
                base, count = a[1], int(a[2])
                w = SIZE[base]
                code.append(
                    f"let mut {f} = [0; {count}]; for (i, value) in {f}.iter_mut().enumerate() "
                    f"{{ *value = {base}::from_le_bytes(bytes[{o}+i*{w}..{o}+(i+1)*{w}].try_into().unwrap()); }}"
                )
            elif t == "PciInfo":
                code.append(f"let {f} = PciInfo::decode(&bytes[{o}..{o + 12}])?;")
            else:
                code.append(
                    f"let {f} = {t}::from_le_bytes(bytes[{o}..{o + SIZE[t]}].try_into().unwrap());"
                )
        code += [
            "Ok(Self {" + ",".join(f for f, t, o in fields) + "})",
            "}",
            "fn encode(&self, bytes: &mut [u8]) -> Result<(), WireError> { check(bytes, Self::SIZE)?; bytes.fill(0);",
        ]
        for f, t, o in fields:
            a = re.fullmatch(r"\[(\w+); (\d+)\]", t)
            if a:
                w = SIZE[a[1]]
                code.append(
                    f"for (i,value) in self.{f}.iter().enumerate() "
                    f"{{ bytes[{o}+i*{w}..{o}+(i+1)*{w}].copy_from_slice(&value.to_le_bytes()); }}"
                )
            elif t == "PciInfo":
                code.append(f"self.{f}.encode(&mut bytes[{o}..{o + 12}])?;")
            else:
                code.append(
                    f"bytes[{o}..{o + SIZE[t]}].copy_from_slice(&self.{f}.to_le_bytes());"
                )
        code += ["Ok(())", "}", "}"]
    # Verify every C field offset independently fixed above, not merely total size.
    code += [
        "#[cfg(test)] mod tests { use super::*; use core::mem::{size_of,align_of,offset_of};",
        "#[test] fn native_layouts() {",
    ]
    for name, n, fields in S:
        code.append(f"assert_eq!(size_of::<{name}>(),{n});")
        align = (
            8 if any(t == "u64" or t.startswith("[u64") for f, t, o in fields) else 4
        )
        code.append(f"assert_eq!(align_of::<{name}>(),{align});")
        for f, t, o in fields:
            code.append(f"assert_eq!(offset_of!({name},{f}),{o});")
    code += ["}", "#[test] fn malformed_lengths_and_roundtrip() {"]
    for name, n, fields in S:
        code.append(
            f"assert!({name}::decode(&[0; {n - 1}]).is_err()); "
            f"let value={name}::decode(&[0xa5; {n}]).unwrap(); "
            f"let mut out=[0;{n}]; value.encode(&mut out).unwrap(); "
            f"assert_eq!({name}::decode(&out).unwrap(),value);"
        )
    code += ["}", "}"]
    return re.sub(r"\*1(?!\d)", "", "\n".join(code)) + "\n"


def render_kernel() -> str:
    fields = "\n".join(f"    pub {f}: {t}," for f, t, _ in KERNEL_FIELDS)
    consts = "\n".join(
        f"    pub const OFFSET_{f.upper()}: usize = {o};" for f, _, o in KERNEL_FIELDS
    )
    offsets = "\n".join(
        f"        assert_eq!(offset_of!(Bar1Lease, {f}), Bar1Lease::OFFSET_{f.upper()});"
        for f, _, _ in KERNEL_FIELDS
    )
    return f"""//! Generated by tools/generate_abi.py. Do not edit.
//!
//! The C shim includes the generated `nv_rs_kernel_abi.h`; both sides use the
//! same layout table and the C side checks it with `_Static_assert`.
#![forbid(unsafe_code)]

/// A BAR1 window lease. `gpu` names the GPU; `offset` is the window offset within
/// BAR1; `io_phys` is the bus address the kernel mapping uses; `bytes` is the
/// leased length. The C shim stores it and hands it back verbatim.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Bar1Lease {{
{fields}
}}

impl Bar1Lease {{
    pub const SIZE: usize = {KERNEL_SIZE};
    pub const ALIGN: usize = {KERNEL_ALIGN};
{consts}

    /// The opaque identity used by `nv_rs_rmapi_bar1_give`.
    pub const fn key(&self) -> LeaseKey {{
        LeaseKey(self.key)
    }}
}}

/// Opaque identity of one live BAR1 lease. The C shim stores the `u64` token and
/// hands it back to `nv_rs_rmapi_bar1_give`; `slot` selects the allocator entry and
/// `generation` rejects a stale or double-given token. GPU ids are the full RM
/// `gpu_id` (commonly `0xb300`), so the GPU field is 32 bits; the lease table has
/// 1024 entries (10 bits) and the generation is 22 bits, taken from a global
/// counter so a token from a table that was reset stays stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct LeaseKey(pub u64);

impl LeaseKey {{
    pub const NONE: Self = Self(0);

    pub const fn from_parts(gpu: u32, slot: u32, generation: u32) -> Self {{
        Self(
            ((gpu as u64) << 32)
                | ((generation as u64 & 0x3f_ffff) << 10)
                | (slot as u64 & 0x3ff),
        )
    }}

    pub const fn gpu(self) -> u32 {{
        (self.0 >> 32) as u32
    }}

    pub const fn slot(self) -> u32 {{
        (self.0 & 0x3ff) as u32
    }}

    pub const fn generation(self) -> u32 {{
        ((self.0 >> 10) & 0x3f_ffff) as u32
    }}
}}

#[cfg(test)]
mod tests {{
    use super::*;
    use core::mem::{{align_of, offset_of, size_of}};

    #[test]
    fn c_layout() {{
        assert_eq!(size_of::<Bar1Lease>(), Bar1Lease::SIZE);
        assert_eq!(align_of::<Bar1Lease>(), Bar1Lease::ALIGN);
{offsets}
    }}

    #[test]
    fn lease_key_bit_layout() {{
        // RM GPU ids are 32-bit (`0xb300`, `0x1060`, ...), not an 8-bit index.
        let key = LeaseKey::from_parts(0xb300, 0x2ff, 0xcdef);
        assert_eq!(key.gpu(), 0xb300);
        assert_eq!(key.slot(), 0x2ff);
        assert_eq!(key.generation(), 0xcdef);
        assert_ne!(key, LeaseKey::NONE);
        assert_eq!(LeaseKey::NONE.gpu(), 0);
        assert_eq!(LeaseKey::NONE.slot(), 0);
        assert_eq!(LeaseKey::NONE.generation(), 0);
        // Slot is 10 bits and generation 22 bits; neither reaches the GPU field.
        assert_eq!(LeaseKey::from_parts(1, 0x400, 1).slot(), 0);
        assert_eq!(LeaseKey::from_parts(1, 0, 0x40_0000).generation(), 0);
        assert_eq!(LeaseKey::from_parts(1, 0, 0x40_0000).gpu(), 1);
    }}
}}
"""


def render_c_header() -> str:
    fields = "\n".join(f"    {t} {f};" for f, t, _ in KERNEL_FIELDS)
    checks = "\n".join(
        f"_Static_assert(__builtin_offsetof(struct nv_rs_bar1_lease, {f}) == {o}, "
        f'"{f} offset");'
        for f, _, o in KERNEL_FIELDS
    )
    return f"""/* Generated by tools/generate_abi.py. Do not edit. */
#ifndef NV_RS_KERNEL_ABI_H
#define NV_RS_KERNEL_ABI_H

#include <linux/types.h>

struct nv_rs_bar1_lease {{
{fields}
}};
_Static_assert(sizeof(struct nv_rs_bar1_lease) == {KERNEL_SIZE},
               "nv_rs_bar1_lease must match nv_rs_abi::Bar1Lease");
{checks}

#endif
"""


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check", action="store_true", help="fail if generated files differ"
    )
    args = parser.parse_args(argv)
    rustfmt = find_rustfmt()
    config = str(ROOT / "rustfmt.toml")
    if args.check:
        stale: list[Path] = []
        with tempfile.TemporaryDirectory() as tmp:
            fresh_files = []
            for path, text in (
                (TARGET, render_source()),
                (KERNEL_TARGET, render_kernel()),
            ):
                fresh = Path(tmp) / path.name
                fresh.write_text(text, encoding="utf-8")
                fresh_files.append(fresh)
            for fresh in fresh_files:
                subprocess.run(
                    [rustfmt, "--edition", "2024", "--config-path", config, str(fresh)],
                    check=True,
                )
            for path, fresh in zip((TARGET, KERNEL_TARGET), fresh_files):
                if path.read_text(encoding="utf-8") != fresh.read_text(
                    encoding="utf-8"
                ):
                    stale.append(path)
        if C_HEADER_TARGET.read_text(encoding="utf-8") != render_c_header():
            stale.append(C_HEADER_TARGET)
        if stale:
            print("stale generated files (run tools/generate_abi.py):")
            for path in stale:
                print(f"  {path}")
            return 1
        print("generated ABI is up to date")
        return 0
    formatted = subprocess.check_output(
        [rustfmt, "--edition", "2024", "--emit", "stdout", "--config-path", config],
        input=render_source(),
        text=True,
    )
    TARGET.write_text(formatted, encoding="utf-8")
    KERNEL_TARGET.write_text(render_kernel(), encoding="utf-8")
    C_HEADER_TARGET.write_text(render_c_header(), encoding="utf-8")
    subprocess.run(
        [rustfmt, "--edition", "2024", str(KERNEL_TARGET), "--config-path", config],
        check=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
