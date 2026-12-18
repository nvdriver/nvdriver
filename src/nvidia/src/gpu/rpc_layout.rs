//! Versioned GSP RPC payloads.
//!
//! Stock picks the struct with `rpc_iGrp_ipVersions_Wrapup`: each
//! `IsIPVersionInRange` arm assigns one HAL slot, and the last arm that contains
//! the driver's VGX version wins (`tools/rpc_abi.py` evaluates that chain).
//! The active profile names the arm in [`RpcAbi`]. Encoding matches on that
//! name, so a release whose arm has no variant here does not compile.
//!
//! Offsets below are the ones measured for those variants. `rpc_abi_gen` repeats
//! them from the compiler, and the tests require the two to agree.

use crate::gpu::gsp_rpc::{
    func, AllocMemoryHeader, Error, MapMemoryDmaPayload, ALLOC_MEMORY_HEADER_BYTES,
    ALLOC_ROOT_PAYLOAD_BYTES, DUP_OBJECT_PAYLOAD_BYTES, FREE_PAYLOAD_BYTES,
    GSP_SET_SYSTEM_INFO_BYTES, MAP_MEMORY_DMA_PAYLOAD_BYTES, RM_ALLOC_HEADER_BYTES,
    RM_CONTROL_HEADER_BYTES, UNLOADING_GUEST_DRIVER_V1_BYTES,
};
use crate::le::idx;
use crate::rmapi::control_table::ControlMethod;

/// `RM_PAGE_SIZE` (`gpu/mem_mgr/rm_page_size.h`), written as `pageArrayGranularity`.
pub const ALLOC_PAGE_GRANULARITY: u32 = 4096;
/// `NV0000_CTRL_NO_NUMA_NODE` (`ctrl0000gpu.h`). `mem_desc.c` stores this on a new
/// memdesc; `rpcAllocMemory_v30_0A` sends `memdescGetNumaNode`, which is this value
/// when the allocation named no node.
pub const ALLOC_NO_NUMA_NODE: u32 = 0xffff_ffff;

/// `rpcAllocMemory` variants this tree encodes.
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocMemoryId {
    /// `rpc_alloc_memory_v13_01`. PTE array at byte 56.
    V13_01,
    /// `rpc_alloc_memory_v30_0A`. Granularity at 44, NUMA node at 48, PTE array at 64.
    V30_0A,
}

impl AllocMemoryId {
    /// Bytes before the PTE array (`sizeof` of the stock struct).
    pub const fn header_bytes(self) -> usize {
        match self {
            Self::V13_01 => ALLOC_MEMORY_HEADER_BYTES,
            Self::V30_0A => 64,
        }
    }
}

/// `rpcMapMemoryDma` variants this tree encodes. Both are 56 bytes;
/// `v2C_05` stores `kindOverride` in the padding `v03_00` left at byte 36.
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapMemoryDmaId {
    V03_00,
    V2C_05,
}

impl MapMemoryDmaId {
    pub const fn bytes(self) -> usize {
        match self {
            Self::V03_00 | Self::V2C_05 => MAP_MEMORY_DMA_PAYLOAD_BYTES,
        }
    }
}

/// One release's RPC wire sizes. Field offsets of 0 mean that variant has no such field.
#[derive(Clone, Copy, Debug)]
pub struct RpcAbi {
    pub version: &'static str,
    pub vgx: u32,
    pub alloc_memory: AllocMemoryId,
    pub map_memory_dma: MapMemoryDmaId,
    pub alloc_header: usize,
    pub alloc_length: usize,
    pub alloc_page_count: usize,
    pub alloc_granularity: usize,
    pub alloc_numa: usize,
    pub alloc_pte: usize,
    pub alloc_pte_array: usize,
    pub map_bytes: usize,
    pub map_flags: usize,
    pub map_kind: usize,
    pub map_dma_offset: usize,
    pub gsp_rm_control: usize,
    pub gsp_rm_control_cmd: usize,
    pub gsp_rm_control_params_size: usize,
    pub gsp_rm_control_params: usize,
    pub gsp_rm_alloc: usize,
    pub gsp_rm_alloc_params_size: usize,
    pub gsp_rm_alloc_params: usize,
    pub free_bytes: usize,
    pub dup_bytes: usize,
    pub alloc_root_bytes: usize,
    pub unloading_bytes: usize,
    /// `sizeof(GspSystemInfo)` when the probe compiled it, else 0 (no size check).
    pub system_info_bytes: usize,
}

/// Encode `ALLOC_MEMORY` in the layout `id` names.
#[inline(never)]
pub fn encode_alloc(
    id: AllocMemoryId,
    hdr: &AllocMemoryHeader,
    pages: &[u64],
    out: &mut [u8],
) -> Result<usize, Error> {
    match id {
        AllocMemoryId::V13_01 => encode_alloc_v13_01(hdr, pages, out),
        AllocMemoryId::V30_0A => encode_alloc_v30_0a(hdr, pages, out),
    }
}

/// Encode `MAP_MEMORY_DMA`. `kind_override` is written only for `v2C_05`
/// (`rpcMapMemoryDma_v2C_05` copies `NVOS46_PARAMETERS.kindOverride`).
#[inline(never)]
pub fn encode_map(
    id: MapMemoryDmaId,
    payload: &MapMemoryDmaPayload,
    kind_override: u32,
    out: &mut [u8],
) -> Result<usize, Error> {
    let n = payload.encode(out)?;
    match id {
        MapMemoryDmaId::V03_00 => Ok(n),
        MapMemoryDmaId::V2C_05 => {
            idx::put_u32(out, 36, kind_override);
            Ok(n)
        }
    }
}

/// A payload the active profile will not forward. `what` is a NUL-terminated log name.
#[derive(Clone, Copy, Debug)]
pub struct AbiMismatch {
    pub what: &'static [u8],
    pub a: u64,
    pub b: u64,
    pub c: u64,
}

/// Reject a request whose size is not the active profile's, when that size is known.
///
/// Fixed RPC payloads must match the measured struct. `ALLOC_MEMORY` must be the
/// selected header plus a whole number of PTEs. `GSP_RM_CONTROL` must name a
/// `paramsSize` the method table lists for that command, when every non-zero row
/// for the command agrees or the caller's size is one of them. A command the
/// table does not list is left to GSP-RM. A `param_size` of 0 is variable.
#[inline(never)]
pub fn check_tx(
    abi: &RpcAbi,
    methods: &[ControlMethod],
    function: u32,
    tx: &[u8],
) -> Result<(), AbiMismatch> {
    match function {
        func::ALLOC_MEMORY => check_alloc(abi, tx),
        func::MAP_MEMORY_DMA => exact(
            tx,
            abi.map_bytes,
            b"rpc abi: MAP_MEMORY_DMA size (fn, got, expect)\0",
            function,
        ),
        func::FREE => exact(
            tx,
            abi.free_bytes,
            b"rpc abi: FREE size (fn, got, expect)\0",
            function,
        ),
        func::DUP_OBJECT => exact(
            tx,
            abi.dup_bytes,
            b"rpc abi: DUP_OBJECT size (fn, got, expect)\0",
            function,
        ),
        func::ALLOC_ROOT => exact(
            tx,
            abi.alloc_root_bytes,
            b"rpc abi: ALLOC_ROOT size (fn, got, expect)\0",
            function,
        ),
        func::UNLOADING_GUEST_DRIVER => exact(
            tx,
            abi.unloading_bytes,
            b"rpc abi: UNLOADING_GUEST_DRIVER size (fn, got, expect)\0",
            function,
        ),
        func::GSP_SET_SYSTEM_INFO if abi.system_info_bytes != 0 => exact(
            tx,
            abi.system_info_bytes,
            b"rpc abi: GSP_SET_SYSTEM_INFO size (fn, got, expect)\0",
            function,
        ),
        func::GSP_RM_CONTROL => check_rm_control(abi, methods, tx),
        func::GSP_RM_ALLOC => check_rm_alloc(abi, tx),
        _ => Ok(()),
    }
}

fn exact(tx: &[u8], expect: usize, what: &'static [u8], function: u32) -> Result<(), AbiMismatch> {
    if expect != 0 && tx.len() == expect {
        Ok(())
    } else {
        Err(AbiMismatch {
            what,
            a: u64::from(function),
            b: tx.len() as u64,
            c: expect as u64,
        })
    }
}

fn check_alloc(abi: &RpcAbi, tx: &[u8]) -> Result<(), AbiMismatch> {
    let header = abi.alloc_memory.header_bytes();
    let ok = header != 0 && tx.len() >= header && (tx.len() - header).is_multiple_of(8);
    if ok {
        Ok(())
    } else {
        Err(AbiMismatch {
            what: b"rpc abi: ALLOC_MEMORY size (fn, got, header)\0",
            a: u64::from(func::ALLOC_MEMORY),
            b: tx.len() as u64,
            c: header as u64,
        })
    }
}

fn check_rm_control(abi: &RpcAbi, methods: &[ControlMethod], tx: &[u8]) -> Result<(), AbiMismatch> {
    let header = abi.gsp_rm_control;
    let cmd_at = abi.gsp_rm_control_cmd;
    let size_at = abi.gsp_rm_control_params_size;
    let params_at = abi.gsp_rm_control_params;
    if header == 0 || tx.len() < header || cmd_at + 4 > tx.len() || size_at + 4 > tx.len() {
        return Err(AbiMismatch {
            what: b"rpc abi: GSP_RM_CONTROL header (fn, got, header)\0",
            a: u64::from(func::GSP_RM_CONTROL),
            b: tx.len() as u64,
            c: header as u64,
        });
    }
    let cmd = idx::u32(tx, cmd_at);
    let params = idx::u32(tx, size_at) as usize;
    let Some(need) = params_at.checked_add(params) else {
        return Err(AbiMismatch {
            what: b"rpc abi: GSP_RM_CONTROL param size (cmd, got, example)\0",
            a: u64::from(cmd),
            b: params as u64,
            c: 0,
        });
    };
    if tx.len() < need {
        return Err(AbiMismatch {
            what: b"rpc abi: GSP_RM_CONTROL param size (cmd, got, example)\0",
            a: u64::from(cmd),
            b: params as u64,
            c: 0,
        });
    }
    let mut saw = false;
    let mut example = 0u64;
    let mut i = 0;
    while i < methods.len() {
        let row = methods[i];
        if row.id == cmd && row.param_size != 0 {
            if row.param_size as usize == params {
                return Ok(());
            }
            saw = true;
            if example == 0 {
                example = u64::from(row.param_size);
            }
        }
        i += 1;
    }
    if saw {
        Err(AbiMismatch {
            what: b"rpc abi: GSP_RM_CONTROL param size (cmd, got, example)\0",
            a: u64::from(cmd),
            b: params as u64,
            c: example,
        })
    } else {
        Ok(())
    }
}

fn check_rm_alloc(abi: &RpcAbi, tx: &[u8]) -> Result<(), AbiMismatch> {
    let header = abi.gsp_rm_alloc;
    let size_at = abi.gsp_rm_alloc_params_size;
    let params_at = abi.gsp_rm_alloc_params;
    if header == 0 || tx.len() < header || size_at + 4 > tx.len() {
        return Err(AbiMismatch {
            what: b"rpc abi: GSP_RM_ALLOC header (fn, got, header)\0",
            a: u64::from(func::GSP_RM_ALLOC),
            b: tx.len() as u64,
            c: header as u64,
        });
    }
    let params = idx::u32(tx, size_at) as usize;
    match params_at.checked_add(params) {
        Some(need) if tx.len() >= need => Ok(()),
        _ => Err(AbiMismatch {
            what: b"rpc abi: GSP_RM_ALLOC param size (fn, got, params)\0",
            a: u64::from(func::GSP_RM_ALLOC),
            b: tx.len() as u64,
            c: params as u64,
        }),
    }
}

fn alloc_total(
    hdr: &AllocMemoryHeader,
    pages: &[u64],
    out: &mut [u8],
    header: usize,
) -> Result<usize, Error> {
    if hdr.page_count as usize != pages.len() || pages.len() > u16::MAX as usize {
        return Err(Error::BadLength);
    }
    let pte_bytes = pages.len().checked_mul(8).ok_or(Error::BadLength)?;
    let total = header.checked_add(pte_bytes).ok_or(Error::BadLength)?;
    if out.len() < total {
        return Err(Error::BufferTooSmall);
    }
    idx::zero(&mut out[..header]);
    Ok(total)
}

/// `hClient` through `pageCount`. Same offsets in `v13_01` and `v30_0A`.
fn write_alloc_prefix(hdr: &AllocMemoryHeader, out: &mut [u8]) {
    idx::put_u32(out, 0x00, hdr.client);
    idx::put_u32(out, 0x04, hdr.device);
    idx::put_u32(out, 0x08, hdr.memory);
    idx::put_u32(out, 0x0c, hdr.class);
    idx::put_u32(out, 0x10, hdr.flags);
    idx::put_u32(out, 0x14, hdr.pte_adjust);
    idx::put_u32(out, 0x18, hdr.format);
    idx::put_u64(out, 0x20, hdr.length);
    idx::put_u32(out, 0x28, hdr.page_count);
}

/// `pte_desc`: `idr` stays 0, `length` is the PTE count, then `pte_pde[]` of `pa >> 12`.
fn write_ptes(out: &mut [u8], pte_at: usize, pages: &[u64]) {
    idx::put_u16(out, pte_at + 2, pages.len() as u16);
    let array_at = pte_at + 8;
    let mut i = 0;
    while i < pages.len() {
        idx::put_u64(out, array_at + i * 8, pages[i] >> 12);
        i += 1;
    }
}

fn encode_alloc_v13_01(
    hdr: &AllocMemoryHeader,
    pages: &[u64],
    out: &mut [u8],
) -> Result<usize, Error> {
    let total = alloc_total(hdr, pages, out, ALLOC_MEMORY_HEADER_BYTES)?;
    write_alloc_prefix(hdr, out);
    write_ptes(out, 0x30, pages);
    Ok(total)
}

fn encode_alloc_v30_0a(
    hdr: &AllocMemoryHeader,
    pages: &[u64],
    out: &mut [u8],
) -> Result<usize, Error> {
    let total = alloc_total(hdr, pages, out, AllocMemoryId::V30_0A.header_bytes())?;
    write_alloc_prefix(hdr, out);
    idx::put_u32(out, 0x2c, ALLOC_PAGE_GRANULARITY);
    idx::put_u32(out, 0x30, ALLOC_NO_NUMA_NODE);
    write_ptes(out, 0x38, pages);
    Ok(total)
}

const _: () = assert!(RM_CONTROL_HEADER_BYTES == 0x28);
const _: () = assert!(RM_ALLOC_HEADER_BYTES == 0x20);
const _: () = assert!(FREE_PAYLOAD_BYTES == 0x10);
const _: () = assert!(DUP_OBJECT_PAYLOAD_BYTES == 0x1c);
const _: () = assert!(ALLOC_ROOT_PAYLOAD_BYTES == 0x6c);
const _: () = assert!(UNLOADING_GUEST_DRIVER_V1_BYTES == 8);
const _: () = assert!(GSP_SET_SYSTEM_INFO_BYTES == 0x3a8);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::gsp_rpc::AllocMemoryHeader;
    use crate::gpu::rpc_abi_gen::{self, ABIS};

    fn sample_hdr(pages: u32) -> AllocMemoryHeader {
        AllocMemoryHeader {
            client: 0xc1d0_0001,
            device: 0x0001_0001,
            memory: 0x0002_0001,
            class: 0x0082,
            flags: 0x100,
            pte_adjust: 0x100,
            format: 0x40,
            length: 0x1000,
            page_count: pages,
        }
    }

    fn abi(version: &str) -> &'static RpcAbi {
        ABIS.iter()
            .find(|row| row.0 == version)
            .map(|row| row.1)
            .unwrap_or_else(|| panic!("no rpc abi for {version}"))
    }

    #[test]
    fn measured_selection_matches_the_encoders() {
        assert!(matches!(
            abi("580.178.04").alloc_memory,
            AllocMemoryId::V13_01
        ));
        assert!(matches!(
            abi("615.71.09").alloc_memory,
            AllocMemoryId::V13_01
        ));
        assert!(matches!(
            abi("620.73.04").alloc_memory,
            AllocMemoryId::V30_0A
        ));
        assert!(matches!(
            abi("620.85.02").alloc_memory,
            AllocMemoryId::V30_0A
        ));
        assert!(matches!(
            abi("621.73.03").alloc_memory,
            AllocMemoryId::V30_0A
        ));
        assert!(matches!(
            abi("580.178.04").map_memory_dma,
            MapMemoryDmaId::V03_00
        ));
        assert!(matches!(
            abi("615.71.09").map_memory_dma,
            MapMemoryDmaId::V2C_05
        ));
        assert!(matches!(
            abi("620.73.04").map_memory_dma,
            MapMemoryDmaId::V2C_05
        ));
        assert_eq!(rpc_abi_gen::PAGE_ARRAY_GRANULARITY, ALLOC_PAGE_GRANULARITY);
        assert_eq!(rpc_abi_gen::NO_NUMA_NODE, ALLOC_NO_NUMA_NODE);
        for (_, abi) in ABIS {
            assert_eq!(abi.alloc_memory.header_bytes(), abi.alloc_header);
            assert_eq!(abi.alloc_length, 0x20);
            assert_eq!(abi.alloc_page_count, 0x28);
            assert_eq!(abi.alloc_pte_array, abi.alloc_header);
            assert_eq!(abi.alloc_pte_array, abi.alloc_pte + 8);
            assert_eq!(abi.map_memory_dma.bytes(), abi.map_bytes);
            assert_eq!(abi.map_bytes, MAP_MEMORY_DMA_PAYLOAD_BYTES);
            assert_eq!(abi.map_flags, 0x20);
            assert_eq!(abi.map_dma_offset, 0x28);
            assert_eq!(abi.free_bytes, FREE_PAYLOAD_BYTES);
            assert_eq!(abi.dup_bytes, DUP_OBJECT_PAYLOAD_BYTES);
            assert_eq!(abi.alloc_root_bytes, ALLOC_ROOT_PAYLOAD_BYTES);
            assert_eq!(abi.unloading_bytes, UNLOADING_GUEST_DRIVER_V1_BYTES);
            assert_eq!(abi.gsp_rm_control, RM_CONTROL_HEADER_BYTES);
            assert_eq!(abi.gsp_rm_control_cmd, 8);
            assert_eq!(abi.gsp_rm_control_params_size, 16);
            assert_eq!(abi.gsp_rm_control_params, RM_CONTROL_HEADER_BYTES);
            assert_eq!(abi.gsp_rm_alloc, RM_ALLOC_HEADER_BYTES);
            assert_eq!(abi.gsp_rm_alloc_params_size, 20);
            assert_eq!(abi.gsp_rm_alloc_params, RM_ALLOC_HEADER_BYTES);
            match abi.alloc_memory {
                AllocMemoryId::V13_01 => {
                    assert_eq!(abi.alloc_granularity, 0);
                    assert_eq!(abi.alloc_numa, 0);
                    assert_eq!(abi.alloc_pte, 0x30);
                }
                AllocMemoryId::V30_0A => {
                    assert_eq!(abi.alloc_granularity, 0x2c);
                    assert_eq!(abi.alloc_numa, 0x30);
                    assert_eq!(abi.alloc_pte, 0x38);
                }
            }
            match abi.map_memory_dma {
                MapMemoryDmaId::V03_00 => assert_eq!(abi.map_kind, 0),
                MapMemoryDmaId::V2C_05 => assert_eq!(abi.map_kind, 36),
            }
            if abi.vgx == 0x2b13_0000 {
                // GspSystemInfo grows after 580. Only the 580 path sends this RPC.
                assert_eq!(abi.system_info_bytes, GSP_SET_SYSTEM_INFO_BYTES);
            }
        }
    }

    #[test]
    fn alloc_v13_and_v30_write_the_measured_fields() {
        let hdr = sample_hdr(1);
        let pa = 0x0000_0001_2345_6000u64;
        let mut buf = [0u8; 128];

        let v13 = abi("580.178.04");
        let n = encode_alloc(v13.alloc_memory, &hdr, &[pa], &mut buf).unwrap();
        assert_eq!(n, v13.alloc_header + 8);
        assert_eq!(idx::u32(&buf, 0), hdr.client);
        assert_eq!(idx::u64(&buf, v13.alloc_length), hdr.length);
        assert_eq!(idx::u32(&buf, v13.alloc_page_count), 1);
        assert_eq!(idx::u16(&buf, v13.alloc_pte + 2), 1);
        assert_eq!(idx::u64(&buf, v13.alloc_pte_array), pa >> 12);
        assert_eq!(idx::u32(&buf, 0x2c), 0);

        let v30 = abi("620.73.04");
        buf = [0u8; 128];
        let n = encode_alloc(v30.alloc_memory, &hdr, &[pa], &mut buf).unwrap();
        assert_eq!(n, v30.alloc_header + 8);
        assert_eq!(
            idx::u32(&buf, v30.alloc_granularity),
            ALLOC_PAGE_GRANULARITY
        );
        assert_eq!(idx::u32(&buf, v30.alloc_numa), ALLOC_NO_NUMA_NODE);
        assert_eq!(idx::u16(&buf, v30.alloc_pte + 2), 1);
        assert_eq!(idx::u64(&buf, v30.alloc_pte_array), pa >> 12);
        assert_eq!(n, 72);
    }

    #[test]
    fn map_v2c_writes_kind_override_and_v03_leaves_that_padding_zero() {
        let payload = MapMemoryDmaPayload {
            client: 0xc1d0_0001,
            device: 0x0001_0001,
            dma: 0x0003_0001,
            memory: 0x0002_0001,
            offset: 0x1000,
            length: 0x2000,
            flags: 0x3,
            dma_offset: 0x7f00_0000_0000,
        };
        let mut buf = [0u8; 64];
        let v03 = abi("580.178.04");
        let n = encode_map(v03.map_memory_dma, &payload, 0x11, &mut buf).unwrap();
        assert_eq!(n, v03.map_bytes);
        assert_eq!(idx::u32(&buf, v03.map_flags), payload.flags);
        assert_eq!(idx::u32(&buf, 36), 0);
        assert_eq!(idx::u64(&buf, v03.map_dma_offset), payload.dma_offset);

        let v2c = abi("620.73.04");
        buf = [0u8; 64];
        let n = encode_map(v2c.map_memory_dma, &payload, 0x11, &mut buf).unwrap();
        assert_eq!(n, v2c.map_bytes);
        assert_eq!(idx::u32(&buf, v2c.map_kind), 0x11);
        assert_eq!(idx::u64(&buf, v2c.map_dma_offset), payload.dma_offset);
    }

    #[test]
    fn check_tx_rejects_the_wrong_alloc_header_and_control_size() {
        let v30 = abi("620.73.04");
        let short = [0u8; 56];
        assert!(check_tx(v30, &[], func::ALLOC_MEMORY, &short).is_err());
        let ok = [0u8; 72];
        assert!(check_tx(v30, &[], func::ALLOC_MEMORY, &ok).is_ok());

        let methods = [ControlMethod {
            class: 0x4b01b3,
            id: 0x2080_0102,
            flags: 0,
            access_right: 0,
            param_size: 4,
            handler: 0,
        }];
        let mut tx = [0u8; 48];
        idx::put_u32(&mut tx, 8, 0x2080_0102);
        idx::put_u32(&mut tx, 16, 4);
        assert!(check_tx(v30, &methods, func::GSP_RM_CONTROL, &tx).is_ok());
        idx::put_u32(&mut tx, 16, 8);
        assert!(check_tx(v30, &methods, func::GSP_RM_CONTROL, &tx).is_err());
        idx::put_u32(&mut tx, 8, 0x2080_9999);
        assert!(check_tx(v30, &methods, func::GSP_RM_CONTROL, &tx).is_ok());
    }
}
