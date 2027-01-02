//! GV100 replayable MMU fault buffer ring parser, coalescer, hardware register
//! controller, and fault-service replay state machine.
//!
//! Matches NVIDIA 580.178.04:
//! - `hwref/volta/gv100/dev_fb.h`: `NV_PFB_PRI_MMU_FAULT_BUFFER_*(1)` (`0x100e38..0x100e48`)
//! - `hwref/volta/gv100/dev_fault.h`: `NV_PFAULT_FAULT_TYPE_*`
//! - `hwref/pascal/gp100/dev_fb.h`: `NV_PFB_PRI_MMU_INVALIDATE_*` (`0x100cbc`)
//! - `clc369.h` & `uvm_volta_fault_buffer.c`: 32-byte `NVC369_BUF_ENTRY`, two-step `GET` write
//! - `uvm_gpu_replayable_faults.c`: pending check, batch fetch, duplicate coalescing, replay.
use crate::gpu::registers::RegisterIo;
use crate::uvm::fault_packet::{AccessType, FaultPacket, InstAperture};
use crate::uvm::gp100_fault_ring;
use crate::uvm::status::INVALID_STATE;
use nv_rs_abi::NvStatus;

/// Hardware queue index for the GV100 replayable fault buffer (`0` = non-replayable, `1` = replayable).
pub const FAULT_BUFFER_REPLAYABLE_INDEX: u32 = 1;
/// Stride in bytes between fault buffer 0 and fault buffer 1 registers (`20 = 0x14`).
pub const FAULT_BUFFER_STRIDE: u32 = 20;

/// `NV_PFB_PRI_MMU_FAULT_BUFFER_LO(1)` (`0x100e24 + 20`).
pub const FAULT_BUFFER_LO: u32 = 0x0010_0e38;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_HI(1)` (`0x100e28 + 20`).
pub const FAULT_BUFFER_HI: u32 = 0x0010_0e3c;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_GET(1)` (`0x100e2c + 20`).
pub const FAULT_BUFFER_GET: u32 = 0x0010_0e40;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT(1)` (`0x100e30 + 20`).
pub const FAULT_BUFFER_PUT: u32 = 0x0010_0e44;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_SIZE(1)` (`0x100e34 + 20`).
pub const FAULT_BUFFER_SIZE: u32 = 0x0010_0e48;

/// `NV_PFB_PRI_MMU_FAULT_BUFFER_LO` bitfields (`hwref/volta/gv100/dev_fb.h:31-39`).
pub const LO_ADDR_MODE_VIRTUAL: u32 = 0;
pub const LO_ADDR_MODE_PHYSICAL: u32 = 1 << 0;
pub const LO_PHYS_APERTURE_LOCAL: u32 = 0 << 1;
pub const LO_PHYS_APERTURE_SYS_COH: u32 = 2 << 1;
pub const LO_PHYS_APERTURE_SYS_NCOH: u32 = 3 << 1;
pub const LO_PHYS_VOL: u32 = 1 << 3;

/// `GET`/`PUT`/`SIZE` pointer/count field mask (`bits 19:0`).
pub const PTR_MASK: u32 = 0x000f_ffff;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_GET_GETPTR_CORRUPTED_CLEAR` (`bit 30`).
pub const GET_GETPTR_CORRUPTED_CLEAR: u32 = 1 << 30;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_GET_OVERFLOW_CLEAR` (`bit 31`).
pub const GET_OVERFLOW_CLEAR: u32 = 1 << 31;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT_GETPTR_CORRUPTED` (`bit 30`).
pub const PUT_GETPTR_CORRUPTED: u32 = 1 << 30;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT_OVERFLOW` (`bit 31`).
pub const PUT_OVERFLOW: u32 = 1 << 31;

/// `NV_PFB_PRI_MMU_FAULT_BUFFER_SIZE` control bits (`hwref/volta/gv100/dev_fb.h:69-77`).
pub const SIZE_OVERFLOW_INTR_ENABLE: u32 = 1 << 29;
pub const SIZE_SET_DEFAULT: u32 = 1 << 30;
pub const SIZE_ENABLE: u32 = 1 << 31;

/// HUB MMU interrupt status / enable set / enable clear registers (`_nv040801rm`).
pub const HUB_INTR_STATUS: u32 = 0x0010_0a20;
pub const HUB_INTR_EN_SET: u32 = 0x0010_0a2c;
pub const HUB_INTR_EN_CLEAR: u32 = 0x0010_0a34;
/// Replayable fault interrupt bit in HUB MMU interrupt enable (`1 << 27` = `0x0800_0000`,
/// verified bit-for-bit against `_nv040801rm` `kmmufaultbufferGetRegisterMappings_GV100`).
pub const HUB_INTR_REPLAYABLE: u32 = 1 << 27;
/// `NV_PFB_PRI_MMU_FAULT_STATUS` (`0x100cf8`, `_nv040800rm` / `_nv040801rm`).
pub const MMU_FAULT_STATUS: u32 = 0x0010_0cf8;
/// `NV_PMC_INTR_0` HUB/MMU fault bit (`bit 9`).
pub const PMC_BIT_HUB: u32 = 1 << 9;

/// Architecture-parameterized MMU fault buffer BAR0 register mapping matching
/// `_nv040800rm` (Pascal), `_nv040801rm` (Volta/Turing/Ampere GA100), and
/// `_nv040802rm` (Ampere GA102+/Ada/Hopper/Blackwell).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultBufferRegMap {
    pub get: u32,
    pub put: u32,
    /// Status of the ring on Pascal, or 0 where `PUT` carries the overflow flag. NVIDIA's open
    /// `nv_uvm_types.h` lists it as `pFaultBufferInfo`, between `pFaultBufferPut` and `pPmcIntr`.
    pub info: u32,
    pub intr_status: u32,
    pub intr_en_set: u32,
    pub intr_en_clear: u32,
    pub replayable_mask: u32,
    pub fault_status: u32,
}

impl FaultBufferRegMap {
    /// Pascal GP100 register mapping (`_nv040800rm`).
    pub const fn gp100() -> Self {
        Self {
            get: 0x0000_2a7c,
            put: 0x0000_2a80,
            info: 0x0000_2a84,
            intr_status: 0x0000_0100,
            intr_en_set: 0x0000_0160,
            intr_en_clear: 0x0000_0180,
            replayable_mask: 0x0000_0200,
            fault_status: MMU_FAULT_STATUS,
        }
    }

    /// Volta GV100 / Turing / Ampere GA100 register mapping (`_nv040801rm`).
    pub const fn gv100(buffer_index: u32, gmmu_base: u32) -> Result<Self, NvStatus> {
        if buffer_index > 1 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let stride = buffer_index * FAULT_BUFFER_STRIDE;
        Ok(Self {
            get: gmmu_base.wrapping_add(0x0010_0e2c + stride),
            put: gmmu_base.wrapping_add(0x0010_0e30 + stride),
            info: 0,
            intr_status: gmmu_base.wrapping_add(HUB_INTR_STATUS),
            intr_en_set: gmmu_base.wrapping_add(HUB_INTR_EN_SET),
            intr_en_clear: gmmu_base.wrapping_add(HUB_INTR_EN_CLEAR),
            replayable_mask: if buffer_index == 1 {
                HUB_INTR_REPLAYABLE
            } else {
                0
            },
            fault_status: if buffer_index == 1 {
                MMU_FAULT_STATUS
            } else {
                0
            },
        })
    }

    /// Ampere GA102+ / Ada / Hopper / Blackwell VF-window register mapping (`_nv040802rm`).
    pub const fn gh100(
        buffer_index: u32,
        vf_base: u32,
        intr_vector: u32,
    ) -> Result<Self, NvStatus> {
        if buffer_index > 1 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let word_off = (intr_vector >> 5) * 4;
        Ok(Self {
            get: vf_base.wrapping_add(0x0000_3008 + buffer_index * 0x20),
            put: vf_base.wrapping_add(0x0000_300c + buffer_index * 0x20),
            info: 0,
            intr_status: vf_base.wrapping_add(0x0000_1000 + word_off),
            intr_en_set: vf_base.wrapping_add(0x0000_1200 + word_off),
            intr_en_clear: vf_base.wrapping_add(0x0000_1400 + word_off),
            replayable_mask: if buffer_index == 1 {
                1u32 << (intr_vector & 0x1f)
            } else {
                0
            },
            fault_status: if buffer_index == 1 {
                vf_base.wrapping_add(0x0000_3070)
            } else {
                0
            },
        })
    }
}

/// GV100 MMU TLB invalidate & replay registers (`hwref/pascal/gp100/dev_fb.h`).
pub const MMU_INVALIDATE_STATUS: u32 = 0x0010_0c80;
pub const MMU_INVALIDATE_PDB: u32 = 0x0010_0cb8;
pub const MMU_INVALIDATE: u32 = 0x0010_0cbc;
pub const MMU_INVALIDATE_UPPER: u32 = 0x0010_0cec;
pub const FB_FLUSH_REG: u32 = 0x0007_0000;

/// Exact `NV_PFB_PRI_MMU_INVALIDATE_REPLAY_*` values (bits `5:3` of `0x100cbc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ReplayType {
    None = 0,
    Start = 1,
    StartAckAll = 2,
    CancelTargeted = 3,
    CancelGlobal = 4,
}

/// Encodes `NV_PFB_PRI_MMU_INVALIDATE` (`0x100cbc`) per `hwref/pascal/gp100/dev_fb.h:29-65`.
#[inline]
pub const fn encode_mmu_invalidate(
    all_va: bool,
    all_pdb: bool,
    replay: ReplayType,
    sys_membar: bool,
    ack_globally: bool,
) -> u32 {
    (1u32 << 31)
        | (if all_va { 1 } else { 0 })
        | (if all_pdb { 1 << 1 } else { 0 })
        | ((replay as u32) << 3)
        | (if sys_membar { 1 << 6 } else { 0 })
        | (if ack_globally { 1 << 7 } else { 0 })
}

/// Decoded `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT(1)` register snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PutStatus {
    pub index: u32,
    pub getptr_corrupted: bool,
    pub overflow: bool,
}

/// Fatal fault type (`PDE_SIZE`) that `invalidate_unread_ring_inst` stamps on a scrubbed packet.
const SCRUBBED_FAULT_TYPE: u8 = 1;

/// Returns `true` if `fault_type` (`NV_PFAULT_FAULT_TYPE_*`, `hwref/volta/gv100/dev_fault.h:68-83`)
/// is a fatal MMU fault that cannot be resolved by mapping a page.
///
/// Serviceable types: `0` (PDE), `2` (PTE), `6` (RO_VIOLATION), `7` (WO_VIOLATION),
/// `15` (ATOMIC_VIOLATION). All others are fatal.
#[inline]
pub const fn is_fatal_fault_type(fault_type: u8) -> bool {
    !matches!(fault_type, 0 | 2 | 6 | 7 | 15)
}

/// Returns the UVM access-type intrusiveness rank (`uvm_gpu_replayable_faults.c:831`):
/// `AtomicStrong > AtomicWeak > Write > Read > Prefetch`.
#[inline]
pub const fn access_intrusiveness(access: AccessType) -> u8 {
    match access {
        AccessType::Prefetch => 0,
        AccessType::Read => 1,
        AccessType::Write => 2,
        AccessType::AtomicWeak => 3,
        AccessType::AtomicStrong => 4,
        AccessType::Unknown(_) => 0,
    }
}

/// Bitmask bit for `AccessType` inside `CoalescedFault::access_type_mask`.
#[inline]
pub const fn access_type_mask_bit(access: AccessType) -> u8 {
    match access {
        AccessType::Prefetch => 1 << 0,
        AccessType::Read => 1 << 1,
        AccessType::Write => 1 << 2,
        AccessType::AtomicWeak => 1 << 3,
        AccessType::AtomicStrong => 1 << 4,
        AccessType::Unknown(_) => 1 << 5,
    }
}

/// Enables the GV100 hardware replayable fault buffer (`queue 1`, `0x100e38..0x100e48`)
/// pointing directly at a 4 KiB-aligned coherent physical sysmem ring of `max_entries`
/// 32-byte `NVC369_BUF_ENTRY` packets.
///
/// Sequence:
/// 1. Disable `FAULT_BUFFER_SIZE(1)` first so address/size changes happen quiescently.
/// 2. Program `LO(1)` with `ADDR_MODE_PHYSICAL | PHYS_APERTURE_SYS_COH | PHYS_VOL` (`0x0d`)
///    and `HI(1)` with upper 32 bits.
/// 3. Reset `GET(1)` to `0` using the two-step write (index first, then clear `OVERFLOW` +
///    `GETPTR_CORRUPTED`).
/// 4. Write `SIZE(1)` with `max_entries | OVERFLOW_INTR_ENABLE | ENABLE` (`SET_DEFAULT = 0`).
/// 5. Read back `SIZE(1)` to flush, and optionally enable `HUB_INTR_REPLAYABLE` in `0x100a2c`.
fn enable_replayable_fault_buffer(
    io: &mut impl RegisterIo,
    phys_addr: u64,
    max_entries: u32,
    enable_hub_intr: bool,
) -> Result<u32, NvStatus> {
    // 1. Ensure disabled before reprogramming base address and size.
    io.write32(FAULT_BUFFER_SIZE, 0)?;
    let _ = io.read32(FAULT_BUFFER_SIZE)?;

    // 2. Physical coherent volatile sysmem ring base.
    let lo = ((phys_addr as u32) & 0xffff_f000)
        | LO_ADDR_MODE_PHYSICAL
        | LO_PHYS_APERTURE_SYS_COH
        | LO_PHYS_VOL;
    let hi = (phys_addr >> 32) as u32;
    io.write32(FAULT_BUFFER_LO, lo)?;
    io.write32(FAULT_BUFFER_HI, hi)?;

    // 3. Reset GET pointer and clear any latched overflow/corrupt flags.
    write_get(io, 0, true)?;

    // 4. Enable with explicit entry count (SET_DEFAULT = 0).
    let size_val = (max_entries & PTR_MASK) | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE;
    io.write32(FAULT_BUFFER_SIZE, size_val)?;
    let readback = io.read32(FAULT_BUFFER_SIZE)?;

    // 5. Optionally enable HUB replayable fault interrupt routing to NV_PMC_INTR_0 bit 9.
    if enable_hub_intr {
        io.write32(HUB_INTR_EN_SET, HUB_INTR_REPLAYABLE)?;
    }

    Ok(readback)
}

/// Disables the GV100 hardware replayable fault buffer (`queue 1`) and masks its HUB interrupt.
/// Fails when the buffer does not read as disabled. All ones (a lost card) and a PRI error have the
/// enable bit set too.
fn disable_replayable_fault_buffer(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.write32(HUB_INTR_EN_CLEAR, HUB_INTR_REPLAYABLE)?;
    io.write32(FAULT_BUFFER_SIZE, 0)?;
    if io.read32(FAULT_BUFFER_SIZE)? & SIZE_ENABLE != 0 {
        return Err(INVALID_STATE);
    }
    Ok(())
}

/// Reads `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT(1)` (`0x100e44`).
pub fn read_put(io: &mut impl RegisterIo) -> Result<PutStatus, NvStatus> {
    let raw = io.read32(FAULT_BUFFER_PUT)?;
    Ok(PutStatus {
        index: raw & PTR_MASK,
        getptr_corrupted: (raw & PUT_GETPTR_CORRUPTED) != 0,
        overflow: (raw & PUT_OVERFLOW) != 0,
    })
}

/// Reads `NV_PFB_PRI_MMU_FAULT_BUFFER_GET(1)` (`0x100e40`).
pub fn read_get(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    Ok(io.read32(FAULT_BUFFER_GET)? & PTR_MASK)
}

/// Writes `NV_PFB_PRI_MMU_FAULT_BUFFER_GET(1)` (`0x100e40`) using the exact two-step
/// sequence from `uvm_volta_fault_buffer.c:57-86`:
/// 1. Write `index` alone so HW observes free space in the ring first.
/// 2. If `clear_flags` is true, write `index | GETPTR_CORRUPTED_CLEAR | OVERFLOW_CLEAR`
///    so clearing overflow cannot race with an arriving fault on the same cycle.
pub fn write_get(io: &mut impl RegisterIo, index: u32, clear_flags: bool) -> Result<(), NvStatus> {
    let ptr = index & PTR_MASK;
    io.write32(FAULT_BUFFER_GET, ptr)?;
    if clear_flags {
        io.write32(
            FAULT_BUFFER_GET,
            ptr | GET_GETPTR_CORRUPTED_CLEAR | GET_OVERFLOW_CLEAR,
        )?;
    }
    Ok(())
}

/// Issues a GV100 MMU TLB invalidate and/or fault replay (`0x100c80` -> `0x100cb8`/`0x100cec`
/// -> `0x100cbc` -> ACK poll -> `0x70000` FB flush).
///
/// - When `pdb_phys` is `Some(pdb)`: invalidates that sysmem PDB (`APERTURE = SYS_MEM = 1`,
///   `ALL_VA = true`, `ALL_PDB = false`) and issues `replay`.
/// - When `pdb_phys` is `None`: sets `ALL_VA = true, ALL_PDB = true` (global invalidate + replay).
pub fn issue_mmu_replay(
    io: &mut impl RegisterIo,
    pdb_phys: Option<u64>,
    replay: ReplayType,
) -> Result<(), NvStatus> {
    issue_mmu_invalidate(io, pdb_phys, replay)?;
    fb_flush(io)
}

/// Steps 1-4 of [`issue_mmu_replay`]: the invalidate with `replay`, done once the global ACK was seen. A cancel has
/// taken effect then: stock's cancel ends when the invalidate completed (`kgmmuFaultCancelIssueInvalidate_GP100` ->
/// `kgmmuCommitTlbInvalidate`, open-gpu-kernel-modules 580.178.04), whatever the FB flush after it returns.
fn issue_mmu_invalidate(
    io: &mut impl RegisterIo,
    pdb_phys: Option<u64>,
    replay: ReplayType,
) -> Result<(), NvStatus> {
    // 1. Wait for MMU invalidate FIFO space (`0x100c80 & 0x00ff_0000 != 0`).
    let mut fifo_ready = false;
    for _ in 0..10_000 {
        if (io.read32(MMU_INVALIDATE_STATUS)? & 0x00ff_0000) != 0 {
            fifo_ready = true;
            break;
        }
    }
    if !fifo_ready {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }

    // 2. Program PDB address (or 0 for ALL_PDB).
    let all_pdb = match pdb_phys {
        Some(pdb) => {
            let lo = (((pdb >> 12) as u32) << 4) | 0x2;
            let hi = ((pdb >> 40) & 0x000f_ffff) as u32;
            io.write32(MMU_INVALIDATE_PDB, lo)?;
            io.write32(MMU_INVALIDATE_UPPER, hi)?;
            false
        }
        None => {
            io.write32(MMU_INVALIDATE_PDB, 0)?;
            io.write32(MMU_INVALIDATE_UPPER, 0)?;
            true
        }
    };

    // 3. Trigger invalidate + replay with SYS_MEMBAR and global ACK.
    let trigger = encode_mmu_invalidate(true, all_pdb, replay, true, true);
    io.write32(MMU_INVALIDATE, trigger)?;

    // 4. Wait for global ACK (`0x100c80 & 0x8000 != 0`).
    let mut acked = false;
    for _ in 0..10_000 {
        if (io.read32(MMU_INVALIDATE_STATUS)? & 0x8000) != 0 {
            acked = true;
            break;
        }
    }
    if !acked {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }
    Ok(())
}

/// Step 5 of [`issue_mmu_replay`].
fn fb_flush(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    // 5. FB flush (`0x70000 = 1`, poll `& 3 == 0`).
    io.write32(FB_FLUSH_REG, 1)?;
    let mut flushed = false;
    for _ in 0..10_000 {
        if (io.read32(FB_FLUSH_REG)? & 3) == 0 {
            flushed = true;
            break;
        }
    }
    if !flushed {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }

    Ok(())
}

/// One coalesced replayable fault entry representing one or more hardware faults on
/// the same `(inst_ptr, page_va)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalescedFault {
    pub inst_aperture: InstAperture,
    pub inst_ptr: u64,
    pub page_va: u64,
    pub fault_type: u8,
    pub access_type: AccessType,
    pub access_type_mask: u8,
    pub engine_id: u16,
    pub client_id: u8,
    pub gpc_id: u8,
    pub is_fatal: bool,
    pub num_instances: u32,
}

impl CoalescedFault {
    pub const fn empty() -> Self {
        Self {
            inst_aperture: InstAperture::Video,
            inst_ptr: 0,
            page_va: 0,
            fault_type: 0,
            access_type: AccessType::Read,
            access_type_mask: 0,
            engine_id: 0,
            client_id: 0,
            gpc_id: 0,
            is_fatal: false,
            num_instances: 0,
        }
    }

    const fn from_packet(pkt: &FaultPacket) -> Self {
        Self {
            inst_aperture: pkt.inst_aperture,
            inst_ptr: pkt.inst_ptr,
            page_va: pkt.fault_addr & !0xfff,
            fault_type: pkt.fault_type,
            access_type: pkt.access_type,
            access_type_mask: access_type_mask_bit(pkt.access_type),
            engine_id: pkt.engine_id,
            client_id: pkt.client_id,
            gpc_id: pkt.gpc_id,
            is_fatal: is_fatal_fault_type(pkt.fault_type),
            num_instances: 1,
        }
    }
}

/// Summary of one `fetch_and_coalesce` pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchSummary {
    pub raw_fetched: u32,
    pub coalesced_count: usize,
    pub overflow_seen: bool,
    pub getptr_corrupted_seen: bool,
}

/// Reads of PUT that [`ReplayableFaultRing::flush_and_refetch`] gives a replayed access to fault again. An access that
/// needs longer is not lost: its packet starts the next pass, which flushes and replays again.
const REFAULT_PUT_READS: u32 = 1_000;

/// Action returned by the page mapper for a single coalesced fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultMapResult {
    /// Page was newly mapped into the GPU page table for `pdb_phys`.
    Mapped { pdb_phys: u64 },
    /// Page was already mapped (e.g. duplicate fault before previous replay landed).
    AlreadyMapped { pdb_phys: u64 },
    /// No live range covers the page. The packet may be a stale repeat of an access that an earlier replay resolved,
    /// left in the ring until its range was freed, so it is cancelled only if the access faults again after a flush
    /// of the ring and a replay ([`ReplayableFaultRing::flush_and_refetch`]).
    NoRange,
    /// Fault cannot be serviced and must be cancelled.
    Cancel,
}

/// Fault servicing strategy for ATS / unified-memory (`ZERO_FB`) GPUs.
///
/// Matches `uvm_ats_faults.c` (`service_ats_requests`): on integrated /
/// unified-memory GPUs (e.g. GB10 / DGX Spark) where residency is a CPU NUMA
/// node, populating the range in place preserves 2 MiB transparent huge pages
/// (THP) via `handle_mm_fault()` instead of splitting to 4 KiB order-0 pages
/// through `migrate_vma`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtsServiceMode {
    /// Populate the faulting range in place, preserving 2 MiB THP PMDs.
    PopulateInPlaceThp,
    /// Use the standard pageable migration path (discrete GPUs, non-CPU
    /// residency, or access-counter servicing).
    MigratePageable,
}

/// Selects the ATS fault-servicing mode for a single request.
#[inline]
pub const fn select_ats_service_mode(
    is_fault_service: bool,
    is_integrated_gpu: bool,
    residency_is_cpu: bool,
) -> AtsServiceMode {
    if is_fault_service && is_integrated_gpu && residency_is_cpu {
        AtsServiceMode::PopulateInPlaceThp
    } else {
        AtsServiceMode::MigratePageable
    }
}

/// Returns the 2 MiB-aligned base VA if `va` falls within a full 2 MiB-aligned
/// sub-range of `[range_base, range_base + range_pages * 4096)`, allowing a
/// single 2 MiB PMD/PDE0 mapping instead of 512 × 4 KiB PTEs.
#[inline]
pub const fn coalesce_2m_pmd_base(va: u64, range_base: u64, range_pages: u32) -> Option<u64> {
    const PAGE_4K: u64 = 4096;
    const PAGE_2M: u64 = 2 * 1024 * 1024;
    let range_end = range_base.saturating_add((range_pages as u64).saturating_mul(PAGE_4K));
    if va < range_base || va >= range_end {
        return None;
    }
    let aligned_va = va & !(PAGE_2M - 1);
    let aligned_end = aligned_va.saturating_add(PAGE_2M);
    if aligned_va >= range_base && aligned_end <= range_end {
        Some(aligned_va)
    } else {
        None
    }
}

/// Callback trait connecting `ReplayableFaultRing` to the UVM page-table tree.
pub trait FaultPageMapper {
    fn set_faulting_gpu(&mut self, _gpu_id: u32) {}
    fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult;
}

/// Compact identity of a cancelled replayable MMU fault awaiting RC recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CancelledFault {
    pub inst_ptr: u64,
    pub page_va: u64,
}

impl CancelledFault {
    pub const fn empty() -> Self {
        Self {
            inst_ptr: 0,
            page_va: 0,
        }
    }

    const fn to_coalesced(self) -> CoalescedFault {
        let mut fault = CoalescedFault::empty();
        fault.inst_ptr = self.inst_ptr;
        fault.page_va = self.page_va;
        fault.is_fatal = true;
        fault
    }
}

/// Capacity of the per-engine cancelled-fault recovery queue (`16 × 16 B = 256 B`).
/// `service_batch` caps hardware fetches to remaining queue capacity so no fault-buffer
/// entry is ever consumed without space to retain its recovery identity.
pub const MAX_QUEUED_CANCELLED_FAULTS: usize = 16;

/// How many times a drain cancel waits for an unread packet the GPU has not finished writing before it goes out anyway
/// ([`ReplayableFaultRing::drain_deferrals`]). The GPU finishes the write within microseconds, so one pass is
/// normally enough; the bound keeps a packet that never completes from holding the cancel back for ever.
const MAX_DRAIN_DEFERRALS: u8 = 4;

/// Outcome of one `service_batch` pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceSummary {
    pub raw_fetched: u32,
    pub coalesced_count: u32,
    pub pages_mapped: u32,
    pub already_mapped: u32,
    pub cancelled: u32,
    pub replay_issued: ReplayType,
    pub first_cancelled: Option<CoalescedFault>,
}

/// Which registers and packets the ring has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RingModel {
    /// `0x100e38..0x100e48`, class `0xc369`.
    Gv100,
    /// `0x2a70..0x2a84`, class `0xb069` ([`gp100_fault_ring`]).
    Gp100,
}

/// [`ReplayableFaultRing::acked_cancel`]: a cancel the MMU acknowledged whose FB flush failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AckedCancel {
    /// The identities, after the ready ones, that waited for it then.
    covered: u8,
    /// The first identity it cancelled (`pending_first_cancelled`) was not in the queue then (a full queue held it
    /// only there), so only resync can hand it on.
    first_unqueued: bool,
}

/// Stateful replayable fault buffer ring consumer: GV100's ring after `enable`, Pascal's after
/// `enable_gp100`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayableFaultRing {
    model: RingModel,
    pub enabled: bool,
    /// See [`Self::off_unconfirmed`].
    off_unconfirmed: bool,
    pub max_entries: u32,
    pub cached_get: u32,
    pub cached_put: u32,
    pub total_fetched: u64,
    pub total_coalesced: u64,
    pub total_pages_mapped: u64,
    pub total_replays: u64,
    pub total_cancels: u64,
    pub overflow_count: u64,
    /// Retained replay work when `issue_mmu_replay` times out after faults were
    /// already consumed from the hardware ring, so subsequent passes retry instead
    /// of dropping unreplayed or uncancelled faults.
    pub pending_replay_start: bool,
    pub pending_replay_pdb: Option<u64>,
    pub pending_replay_multi_pdb: bool,
    pub pending_cancel_global: bool,
    pub pending_cancel_count: u32,
    pub pending_first_cancelled: Option<CoalescedFault>,
    /// The owed cancel was acknowledged (it took effect) and only the FB flush after it failed. Those identities are
    /// handed to RC recovery even when the ring is given back before the flush is retried ([`Self::resync`]);
    /// identities queued later were not covered by it.
    acked_cancel: Option<AckedCancel>,
    /// Retained hardware `GET(1)` write when a checked BAR0 `write_get` fails after ring
    /// slots were already consumed (`VALID` cleared); retried before the next pass finishes
    /// so fetched fatal/serviceable entries are never dropped.
    pub pending_get_sync: bool,
    /// A give-back ([`Self::resync`]) whose register reads failed: the ring is serviced only once the hardware GET and
    /// PUT were read, retried before each pass.
    pub needs_resync: bool,
    /// The GET the hardware is known to hold: read at enable and resync, or last written. While a GET write is owed
    /// ([`Self::pending_get_sync`]) it is where the hardware still points, the oldest slot this servicer consumed
    /// without publishing; a give-back that finds GET there keeps the write.
    pub hw_get: u32,
    /// Per-engine ring queue of distinct cancelled fault identities retained until RC
    /// recovery consumes them: indices `0..cancelled_ready_len` have completed hardware
    /// `REPLAY_CANCEL_GLOBAL`; `cancelled_ready_len..cancelled_len` await cancel flush.
    cancelled_queue: [CancelledFault; MAX_QUEUED_CANCELLED_FAULTS],
    cancelled_head: u8,
    cancelled_len: u8,
    cancelled_ready_len: u8,
    /// Identities of `NoRange` faults that a drain pass confirmed (they came back after a flush
    /// and a replay) but held back from `REPLAY_CANCEL_GLOBAL`, because the ring still held unread
    /// packets a global cancel would end without their identity queued. They take no
    /// recovery-queue slot while held. The drain cancels them once it can make no more progress —
    /// a pass that confirms no new identity, i.e. the refetch has cycled past every reachable
    /// waiting access, or the carry is full — so confirmed work is never deferred for ever while
    /// the ring keeps refaulting (the livelock of CodeRabbit comment 5098211254).
    carried: [CancelledFault; MAX_QUEUED_CANCELLED_FAULTS],
    /// Per carried identity: its page mapped at the last re-check but the full [`Self::released`] could not take it.
    /// The MMU's acknowledgement of the next `REPLAY_START` drops it from the carry like a released identity; a
    /// re-check that finds no range, or a refault without one, clears the mark (CodeRabbit comment 5119399070).
    carried_mapped: [bool; MAX_QUEUED_CANCELLED_FAULTS],
    carried_len: u8,
    /// Identities of waiting accesses whose page maps, kept until the MMU acknowledged the `REPLAY_START` that
    /// resolves them ([`Self::issue_pending_replay`]): a carried identity the re-check or the batch released, and a
    /// mapped refault the unread drain consumed. A replay that times out keeps them, and a drain on the retry
    /// re-checks them and queues any whose range closed in between, before the retained cancel ends their access
    /// (CodeRabbit comments 5118333705, 5118814526). They take no carry slot. Bounded like the carry: an identity
    /// that finds the array full stays in the carry instead, and the unread drain stops reading while it is full.
    released: [CancelledFault; MAX_QUEUED_CANCELLED_FAULTS],
    released_len: u8,
    /// A `NoRange` identity was held back by the drain on an earlier pass: the next pass either
    /// confirms more (and keeps holding) or confirms nothing new (and cancels what is held).
    drain_stalled: bool,
    /// Drain cancels deferred since the last one went out, each because the unread-refault read stopped at a packet the
    /// GPU had not finished writing (CodeRabbit comment 5122987844): `REPLAY_CANCEL_GLOBAL` would end that access
    /// without its identity queued. Bounded by [`MAX_DRAIN_DEFERRALS`]; cleared when a drain cancel goes out.
    drain_deferrals: u8,
}

impl Default for ReplayableFaultRing {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayableFaultRing {
    pub const fn new() -> Self {
        Self {
            model: RingModel::Gv100,
            enabled: false,
            off_unconfirmed: false,
            max_entries: 0,
            cached_get: 0,
            cached_put: 0,
            total_fetched: 0,
            total_coalesced: 0,
            total_pages_mapped: 0,
            total_replays: 0,
            total_cancels: 0,
            overflow_count: 0,
            pending_replay_start: false,
            pending_replay_pdb: None,
            pending_replay_multi_pdb: false,
            pending_cancel_global: false,
            pending_cancel_count: 0,
            pending_first_cancelled: None,
            acked_cancel: None,
            pending_get_sync: false,
            needs_resync: false,
            hw_get: 0,
            cancelled_queue: [CancelledFault::empty(); MAX_QUEUED_CANCELLED_FAULTS],
            cancelled_head: 0,
            cancelled_len: 0,
            cancelled_ready_len: 0,
            carried: [CancelledFault::empty(); MAX_QUEUED_CANCELLED_FAULTS],
            carried_mapped: [false; MAX_QUEUED_CANCELLED_FAULTS],
            carried_len: 0,
            released: [CancelledFault::empty(); MAX_QUEUED_CANCELLED_FAULTS],
            released_len: 0,
            drain_stalled: false,
            drain_deferrals: 0,
        }
    }

    fn record_pending_replay_pdb(&mut self, pdb_phys: Option<u64>, multi_pdb: bool) {
        if multi_pdb || pdb_phys.is_none() {
            self.pending_replay_multi_pdb = true;
            self.pending_replay_pdb = None;
        } else if let Some(pdb) = pdb_phys {
            if !self.pending_replay_multi_pdb {
                match self.pending_replay_pdb {
                    None => self.pending_replay_pdb = Some(pdb),
                    Some(prev) if prev != pdb => {
                        self.pending_replay_multi_pdb = true;
                        self.pending_replay_pdb = None;
                    }
                    _ => {}
                }
            }
        }
    }

    fn clear_pending_replay_start(&mut self) {
        self.pending_replay_start = false;
        self.pending_replay_pdb = None;
        self.pending_replay_multi_pdb = false;
    }

    pub fn clear_pending_cancel(&mut self) {
        self.pending_cancel_global = false;
        self.pending_cancel_count = 0;
        self.pending_first_cancelled = None;
        self.acked_cancel = None;
        self.cancelled_head = 0;
        self.cancelled_len = 0;
        self.cancelled_ready_len = 0;
        self.carried_len = 0;
        self.released_len = 0;
        self.drain_stalled = false;
        self.drain_deferrals = 0;
    }

    /// Resets all software state to match [`Self::new`] in place, avoiding large
    /// aggregate zero-stores that LLVM can lower to `memset`/`memcpy` in kernel builds.
    pub fn reset(&mut self) {
        self.enabled = false;
        self.max_entries = 0;
        self.cached_get = 0;
        self.cached_put = 0;
        self.total_fetched = 0;
        self.total_coalesced = 0;
        self.total_pages_mapped = 0;
        self.total_replays = 0;
        self.total_cancels = 0;
        self.overflow_count = 0;
        self.clear_pending_replay_start();
        self.clear_pending_cancel();
        self.pending_get_sync = false;
        for slot in &mut self.cancelled_queue {
            slot.inst_ptr = core::hint::black_box(0);
            slot.page_va = core::hint::black_box(0);
        }
        for slot in &mut self.carried {
            slot.inst_ptr = core::hint::black_box(0);
            slot.page_va = core::hint::black_box(0);
        }
        for mapped in &mut self.carried_mapped {
            *mapped = core::hint::black_box(false);
        }
        for slot in &mut self.released {
            slot.inst_ptr = core::hint::black_box(0);
            slot.page_va = core::hint::black_box(0);
        }
    }

    /// Remaining free slots in the cancelled-fault recovery queue.
    #[inline]
    pub fn free_cancel_slots(&self) -> usize {
        MAX_QUEUED_CANCELLED_FAULTS.saturating_sub(usize::from(self.cancelled_len))
    }

    /// True when at least one already-cancelled fault identity is queued for RC recovery.
    #[inline]
    pub fn has_ready_cancelled(&self) -> bool {
        self.cancelled_ready_len > 0
    }

    fn contains_cancelled(&self, fault: &CoalescedFault, limit: usize) -> bool {
        let head = usize::from(self.cancelled_head);
        for offset in 0..limit {
            let slot = self.cancelled_queue[(head + offset) % MAX_QUEUED_CANCELLED_FAULTS];
            if slot.inst_ptr == fault.inst_ptr && slot.page_va == fault.page_va {
                return true;
            }
        }
        false
    }

    fn enqueue_cancelled(&mut self, fault: &CoalescedFault) -> bool {
        let len = usize::from(self.cancelled_len);
        if self.contains_cancelled(fault, len) {
            return true;
        }
        if len >= MAX_QUEUED_CANCELLED_FAULTS {
            return false;
        }
        let head = usize::from(self.cancelled_head);
        let tail = (head + len) % MAX_QUEUED_CANCELLED_FAULTS;
        self.cancelled_queue[tail] = CancelledFault {
            inst_ptr: fault.inst_ptr,
            page_va: fault.page_va,
        };
        self.cancelled_len = (len + 1) as u8;
        true
    }

    /// The normal fatal path: counts a fatal fault unless the recovery queue already holds its
    /// identity, offers it as the pass's first cancelled fault for RC delivery, and queues it.
    /// `confirmed` is whether the fault came back after a flush and a replay, as in
    /// `service_batch_with_cancel_delivery`. A scrubbed packet (its `inst_ptr` zeroed and its type
    /// stamped `SCRUBBED_FAULT_TYPE` by [`Self::invalidate_unread_ring_inst`]) is the exception:
    /// the channel is gone, so the GPU has no fault left to cancel for it, and it is consumed
    /// without a cancel, a count or a queue slot.
    fn queue_fatal(
        &mut self,
        fault: &CoalescedFault,
        confirmed: bool,
        cancelled: &mut u32,
        first_cancelled: &mut Option<CoalescedFault>,
    ) {
        if fault.inst_ptr == 0 && fault.fault_type == SCRUBBED_FAULT_TYPE {
            return;
        }
        // A fatal fault of the first fetch comes back after the replay: it is already queued and counted.
        let counted = confirmed
            && *cancelled > 0
            && self.contains_cancelled(fault, usize::from(self.cancelled_len));
        if !counted {
            *cancelled += 1;
        }
        if first_cancelled.is_none() {
            *first_cancelled = Some(*fault);
        }
        let _ = self.enqueue_cancelled(fault);
    }

    /// Holds back the identity of a `NoRange` fault a drain pass confirmed but could not cancel
    /// (the ring still held unread packets). Takes no recovery-queue slot. Returns `true` when the
    /// identity is new, so the carry grew: a pass that confirms nothing new has cycled the refetch
    /// past every reachable waiting access, and the held set can cancel.
    fn carry_cancelled(&mut self, fault: &CoalescedFault) -> bool {
        // It faulted again without a range: it no longer waits on a replay.
        self.unrelease(fault);
        let len = usize::from(self.carried_len);
        for offset in 0..len {
            let slot = self.carried[offset];
            if slot.inst_ptr == fault.inst_ptr && slot.page_va == fault.page_va {
                self.carried_mapped[offset] = false;
                return false;
            }
        }
        if len >= MAX_QUEUED_CANCELLED_FAULTS {
            return false;
        }
        self.carried[len] = CancelledFault {
            inst_ptr: fault.inst_ptr,
            page_va: fault.page_va,
        };
        self.carried_mapped[len] = false;
        self.carried_len = (len + 1) as u8;
        true
    }

    /// Keeps the identity of a waiting access whose page maps until its replay is acknowledged ([`Self::released`]).
    /// `false` when the array is full and the identity is not kept: the caller keeps it in the carry.
    fn hold_released(&mut self, fault: &CoalescedFault) -> bool {
        let len = usize::from(self.released_len);
        if self
            .released
            .iter()
            .take(len)
            .any(|slot| slot.inst_ptr == fault.inst_ptr && slot.page_va == fault.page_va)
        {
            return true;
        }
        if len >= MAX_QUEUED_CANCELLED_FAULTS {
            return false;
        }
        self.released[len] = CancelledFault {
            inst_ptr: fault.inst_ptr,
            page_va: fault.page_va,
        };
        self.released_len = (len + 1) as u8;
        true
    }

    /// Drops the carried identities marked mapped ([`Self::carried_mapped`]): the acknowledged replay resolved them.
    fn drop_mapped_carried(&mut self) {
        let len = usize::from(self.carried_len);
        let mut kept = 0;
        for offset in 0..len {
            if self.carried_mapped[offset] {
                continue;
            }
            self.carried[kept] = self.carried[offset];
            self.carried_mapped[kept] = false;
            kept += 1;
        }
        self.carried_len = kept as u8;
        if kept == 0 {
            self.drain_stalled = false;
        }
    }

    fn unrelease(&mut self, fault: &CoalescedFault) {
        let len = usize::from(self.released_len);
        let mut kept = 0;
        for offset in 0..len {
            let slot = self.released[offset];
            if slot.inst_ptr == fault.inst_ptr && slot.page_va == fault.page_va {
                continue;
            }
            self.released[kept] = slot;
            kept += 1;
        }
        self.released_len = kept as u8;
    }

    /// Releases the held-back identity of a fault that now maps: its access is serviced by the replay, so it must not be
    /// cancelled by a later drain. Without a carried identity left, the drain has nothing to hold back.
    /// The identity is kept in [`Self::released`] until that replay is acknowledged.
    fn uncarry(&mut self, fault: &CoalescedFault) {
        let len = usize::from(self.carried_len);
        let mut kept = 0;
        for offset in 0..len {
            let slot = self.carried[offset];
            let mut mark = self.carried_mapped[offset];
            if slot.inst_ptr == fault.inst_ptr && slot.page_va == fault.page_va {
                if self.hold_released(fault) {
                    continue;
                }
                mark = true;
            }
            self.carried[kept] = slot;
            self.carried_mapped[kept] = mark;
            kept += 1;
        }
        self.carried_len = kept as u8;
        if kept == 0 {
            self.drain_stalled = false;
        }
    }

    /// Releases every carried identity whose page now maps, before a `REPLAY_START` goes out (CodeRabbit comment
    /// 5117680477). A path outside the fault ring (a managed-range map, a take backfill) can map a carried access's
    /// page; the replay then completes that access and it never refaults, so no fetch releases the carry. Left
    /// carried, a later drain would re-check it after the application freed the range, see `NoRange` and queue it:
    /// RC recovery would then stop a channel whose access already completed. Re-checking before each replay drops
    /// the identity while its page still maps, so the replay that resolves the access also ends its carry. A
    /// release widens the owed replay to all PDBs: the page may sit in a PDB the batch did not name. A scrubbed
    /// identity (`inst_ptr == 0`) is never probed, as in [`Self::drain_carried_to_queue`].
    ///
    /// A released identity moves to [`Self::released`] until the replay is acknowledged: a replay that times out
    /// keeps it, and a drain on the retry re-checks it, so a page whose range closed in between is queued before a
    /// retained cancel ends its access.
    fn release_mapped_carried(&mut self, mapper: &mut impl FaultPageMapper) {
        let len = usize::from(self.carried_len);
        let mut kept = 0;
        for offset in 0..len {
            let slot = self.carried[offset];
            let fault = slot.to_coalesced();
            if self.recheck_maps(mapper, &fault) {
                if self.hold_released(&fault) {
                    continue;
                }
                self.carried[kept] = slot;
                self.carried_mapped[kept] = true;
                kept += 1;
                continue;
            }
            self.carried[kept] = slot;
            self.carried_mapped[kept] = false;
            kept += 1;
        }
        self.carried_len = kept as u8;
        if kept == 0 {
            self.drain_stalled = false;
        }
    }

    /// Whether the page of a kept or carried identity maps now; a mapped one owes a replay for all PDBs. A scrubbed
    /// identity (`inst_ptr == 0`) is never probed.
    fn recheck_maps(&mut self, mapper: &mut impl FaultPageMapper, fault: &CoalescedFault) -> bool {
        let mapped = fault.inst_ptr != 0
            && matches!(
                mapper.map_fault_page(fault),
                FaultMapResult::Mapped { .. } | FaultMapResult::AlreadyMapped { .. }
            );
        if mapped {
            self.pending_replay_start = true;
            self.record_pending_replay_pdb(None, true);
        }
        mapped
    }

    /// Hands the held-back identities to the recovery queue when the bounded drain cancel goes
    /// out, so `REPLAY_CANCEL_GLOBAL` ends accesses whose identity is then queued. An identity the
    /// queue already holds is dropped; one the full queue cannot take is reported missing through
    /// the NACK path, the bounded loss of a waiting set larger than the queue.
    ///
    /// Each identity is re-checked against the mapping state before it is queued: a path outside
    /// the fault ring (a managed-range map, a take backfill) may have mapped its page since it was
    /// carried, and then the access never refaults, so no fetch released the carry. A carried
    /// identity whose page now maps is released instead of queued: RC recovery must not be asked
    /// for a channel whose access is already resolved. `Mapped` does not prove the waiting access
    /// was resolved by a replay that reached the new mapping — the probe may have installed the
    /// mapping itself, and a page mapped outside the ring may not have been replayed since — so
    /// every release owes a replay for all PDBs: the replay must follow the mapping and precede
    /// the cancel that ends the rest.
    ///
    /// A scrubbed identity (its `inst_ptr` zeroed by [`Self::invalidate_cancelled_inst`]) is never
    /// probed: the production mapper's unknown-owner fallback can select another owner's range for
    /// the VA the scrubbed channel no longer names and release the identity as mapped, dropping
    /// the unattributable report. It is enqueued with its page address intact instead.
    ///
    /// The identities kept for an unacknowledged replay ([`Self::released`]) are re-checked the same way: one whose
    /// page no longer maps is queued (CodeRabbit comments 5118333705, 5118814526), one that still maps stays kept. A
    /// released identity moves there until its replay is acknowledged.
    ///
    /// Returns how many identities the drain handed to the recovery queue, so the caller can decide whether the
    /// cancel this drain serves still owes a `REPLAY_CANCEL_GLOBAL`.
    fn drain_carried_to_queue(&mut self, mapper: &mut impl FaultPageMapper) -> u32 {
        let mut queued = 0u32;
        // The kept identities first, compacted in place (no temporary array: the kernel object must not call
        // `memcpy`/`memset`), then the carry, whose mapped identities join them.
        let held = usize::from(self.released_len);
        let mut kept = 0;
        for offset in 0..held {
            let slot = self.released[offset];
            let fault = slot.to_coalesced();
            if self.recheck_maps(mapper, &fault) {
                self.released[kept] = slot;
                kept += 1;
                continue;
            }
            let _ = self.enqueue_cancelled(&fault);
            queued += 1;
        }
        self.released_len = kept as u8;
        // A mapped identity the full released set cannot take stays in the carry: it is not queued (its access
        // waits on the replay) and the next drain re-checks it.
        let mut carry_kept = 0;
        for offset in 0..usize::from(self.carried_len) {
            let slot = self.carried[offset];
            let fault = slot.to_coalesced();
            if self.recheck_maps(mapper, &fault) {
                if !self.hold_released(&fault) {
                    self.carried[carry_kept] = slot;
                    self.carried_mapped[carry_kept] = true;
                    carry_kept += 1;
                }
                continue;
            }
            let _ = self.enqueue_cancelled(&fault);
            queued += 1;
        }
        self.carried_len = carry_kept as u8;
        self.drain_stalled = false;
        queued
    }

    /// Carries the refault packets a bounded confirming refetch left unread, before a drain's cancel
    /// goes out. `REPLAY_CANCEL_GLOBAL` names no fault and ends every waiting access, so an access
    /// whose refault is still unread would have its access ended without its identity queued even
    /// though the recovery queue has room — the A-before-B loss the repeated-pass regression pins.
    /// The unread packets are post-replay refaults: a confirming drain fires only after
    /// `flush_and_refetch` discarded everything the GPU wrote before the replay, so whatever the
    /// ring still holds comes from accesses that wait. A non-fatal refault is checked against the
    /// mappings first: one whose page maps owes the replay and takes no carry slot. The others'
    /// identities are carried (they take no recovery-queue slot) and the drain's re-check releases
    /// any whose page has since mapped; a
    /// packet whose access was resolved by the replay does not come back, so none is carried that
    /// does not wait. A fatal packet the fetch consumes here goes through the normal fatal
    /// queueing and counting path — [`Self::queue_fatal`], as the batch's own fatal handling does
    /// (`cancelled` and `first_cancelled` are the pass's counters) — because the fetch consumed the
    /// packet (its `VALID` cleared, GET advanced), so leaving it would lose the identity on this
    /// pass and the next. Fatal identities never enter the carry: the carry's re-check asks the
    /// mapper, and a fatal fault must not go through the mapper. Bounded by the carry's free
    /// capacity; a fetch that stalls on a packet the GPU has not finished writing stops the read
    /// and GET never passes it. Returns `(raw_fetched, coalesced_count, complete)` read here: `complete` is false when
    /// the read stopped at such a packet, whose access a global cancel would end without its identity.
    fn carry_unread_refaults(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        scratch: &mut [CoalescedFault],
        mapper: &mut impl FaultPageMapper,
        cancelled: &mut u32,
        first_cancelled: &mut Option<CoalescedFault>,
    ) -> Result<(u32, usize, bool), NvStatus> {
        let mut raw = 0u32;
        let mut coalesced = 0usize;
        let mut complete = true;
        // A packet whose page maps takes no carry slot, so the loop can go on past a full batch of them; it reads at
        // most one ring's worth of packets.
        // Each packet read takes a carry slot or a released slot, so the read is bounded by the free slots of both:
        // a refault read with neither free would lose its identity (CodeRabbit comment 5118333709). A full released
        // set is emptied by issuing the replay its identities owe, and the read goes on, so the cancel does not go out
        // while a range-less refault is still unread (CodeRabbit comment 5119399074). A replay that fails returns the
        // error with the released identities kept for the retry.
        // A cursor read that fails returns its error too: the ring may still hold unread refaults, so the caller keeps
        // the cancel owed for the retry instead of issuing it now (randomchaos7800-hub, PR comment 8291979215).
        // The packets between `cached_get` and PUT when the drain's own replay goes out were written before it
        // (`before_replay` counts those still unread), and the MMU acknowledged that replay before they are read.
        // A non-fatal one whose page maps carries no identity to keep (CodeRabbit comments 5119903558, 5120031477):
        // if the page was mapped at the replay, the replay resolved the access; if it is mapped only now, the access
        // was still waiting at the replay, so the replay made it fault again and that later packet is read and kept
        // as a live refault. The mapper cannot tell the two apart (the production mapper reports `Mapped` for an
        // existing mapping too), and neither needs it. Keeping the old packet's identity would let a later replay
        // that times out and a range that closes bring an access the replay completed to recovery. A mapping made
        // now still owes a replay. One whose page has no range is carried as before: the fault servicer holds the
        // ranges against changes, so its page had no mapping at the replay either and its access still waits.
        let mut before_replay = 0u32;
        while usize::from(self.carried_len) < MAX_QUEUED_CANCELLED_FAULTS
            && !scratch.is_empty()
            && raw < self.max_entries
        {
            if usize::from(self.released_len) >= MAX_QUEUED_CANCELLED_FAULTS {
                let Some(put) = self.unread_put(io)? else {
                    break;
                };
                self.pending_replay_start = true;
                self.record_pending_replay_pdb(None, true);
                self.issue_pending_replay(io)?;
                // Counted from where the fetch reads: a GET write that failed and is still owed leaves the hardware
                // GET behind `cached_get` (CodeRabbit comment 5120223403).
                before_replay = (put + self.max_entries - self.cached_get) % self.max_entries;
            }
            // The ring holds a packet no fetch has read only while PUT != `cached_get`.
            if self.unread_put(io)?.is_none() {
                break;
            }
            let cap = scratch
                .len()
                .min(MAX_QUEUED_CANCELLED_FAULTS - usize::from(self.carried_len))
                .min(MAX_QUEUED_CANCELLED_FAULTS - usize::from(self.released_len));
            let mut max_raw = (cap as u32).saturating_mul(8).max(16);
            // A batch holds only packets from before the replay, or only packets from after it.
            let from_before_replay = before_replay > 0;
            if from_before_replay {
                max_raw = max_raw.min(before_replay);
            }
            let again =
                self.fetch_and_coalesce_inner(io, ring, &mut scratch[..cap], max_raw, true)?;
            before_replay = before_replay.saturating_sub(again.raw_fetched);
            raw = raw.saturating_add(again.raw_fetched);
            coalesced = coalesced.saturating_add(again.coalesced_count);
            if again.coalesced_count == 0 {
                // The fetch stalled on a packet the GPU has not finished writing; GET must not
                // pass it, and the access it belongs to is left for a later pass.
                complete = false;
                break;
            }
            for fault in &scratch[..again.coalesced_count] {
                if fault.is_fatal {
                    // The drain fires only on a confirmed batch, so the fault is confirmed.
                    self.queue_fatal(fault, true, cancelled, first_cancelled);
                    continue;
                }
                // A refault of a page that maps (a repeat of one the batch mapped) is served by the replay the
                // mapping owes and must not take a carry slot: a full carry stops this read before a later
                // range-less refault, whose access the global cancel would then end without its identity
                // (CodeRabbit comment 5118333709).
                match mapper.map_fault_page(fault) {
                    FaultMapResult::Mapped { .. } | FaultMapResult::AlreadyMapped { .. }
                        if from_before_replay =>
                    {
                        self.pending_replay_start = true;
                        self.record_pending_replay_pdb(None, true);
                    }
                    FaultMapResult::Mapped { .. } | FaultMapResult::AlreadyMapped { .. } => {
                        // Its access waits on that replay: the identity is kept until the replay is acknowledged,
                        // so a retry after a timeout re-checks it (CodeRabbit comment 5118814526).
                        self.uncarry(fault);
                        if !self.hold_released(fault) {
                            let _ = self.carry_cancelled(fault);
                        }
                        self.pending_replay_start = true;
                        self.record_pending_replay_pdb(None, true);
                    }
                    FaultMapResult::NoRange | FaultMapResult::Cancel => {
                        let _ = self.carry_cancelled(fault);
                    }
                }
            }
        }
        Ok((raw, coalesced, complete))
    }

    /// Whether a cancelled fault of a channel that `is_member` accepts still waits for its recovery.
    /// One whose cancel the GPU did not confirm does not count: its recovery may never come.
    pub fn has_cancelled(&self, is_member: &dyn Fn(u64) -> bool) -> bool {
        let head = usize::from(self.cancelled_head);
        (0..usize::from(self.cancelled_ready_len))
            .map(|offset| {
                self.cancelled_queue[(head + offset) % MAX_QUEUED_CANCELLED_FAULTS].inst_ptr
            })
            .any(|inst| inst != 0 && is_member(inst))
    }

    /// Scrubs any queued or pending cancelled fault referencing `inst_ptr` before that
    /// channel's instance block is returned to the free pool. Preserves `page_va` with
    /// `inst_ptr = 0` so the fault is still reported as unattributable instead of being
    /// silently dropped or misattributed to a successor channel reusing the instance block.
    pub fn invalidate_cancelled_inst(&mut self, inst_ptr: u64) {
        if inst_ptr == 0 {
            return;
        }
        let len = usize::from(self.cancelled_len);
        let head = usize::from(self.cancelled_head);
        for offset in 0..len {
            let slot = &mut self.cancelled_queue[(head + offset) % MAX_QUEUED_CANCELLED_FAULTS];
            if slot.inst_ptr == inst_ptr {
                slot.inst_ptr = 0;
            }
        }
        for slot in self.carried.iter_mut().take(usize::from(self.carried_len)) {
            if slot.inst_ptr == inst_ptr {
                slot.inst_ptr = 0;
            }
        }
        for slot in self
            .released
            .iter_mut()
            .take(usize::from(self.released_len))
        {
            if slot.inst_ptr == inst_ptr {
                slot.inst_ptr = 0;
            }
        }
        if let Some(ref mut first) = self.pending_first_cancelled
            && first.inst_ptr == inst_ptr
        {
            first.inst_ptr = 0;
        }
    }

    /// Scrubs unread valid hardware ring entries referencing `inst_ptr` before that channel's
    /// instance block is returned to the free pool. Preserves `VALID`, aperture bits, and
    /// `fault_addr` while clearing the instance address to `0` AND marking `fault_type` fatal
    /// (`1 = PDE_SIZE`) so a retired channel's delayed nonfatal packet can never enter
    /// `FaultPageMapper` and modify another client's GPU page tables; instead
    /// `service_batch_with_cancel_delivery` consumes it without a cancel or a report.
    pub fn invalidate_unread_ring_inst(&self, ring: &mut [[u32; 8]], inst_ptr: u64) {
        if inst_ptr == 0 || !self.enabled || self.max_entries == 0 {
            return;
        }
        let limit = (self.max_entries as usize).min(ring.len());
        for slot in &mut ring[..limit] {
            if !FaultPacket::is_valid_raw(slot) {
                continue;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            let w0 = slot[0];
            let w1 = slot[1];
            let pkt_inst = (u64::from(w1) << 32) | u64::from(w0 & !0xfff);
            if pkt_inst == inst_ptr {
                slot[0] = w0 & 0xfff;
                slot[1] = 0;
                // Mark fatal (`is_fatal_fault_type(SCRUBBED_FAULT_TYPE) == true`) while
                // preserving VALID (bit 31) and all other packet metadata bits.
                slot[7] = (slot[7] & !0x1f) | SCRUBBED_FAULT_TYPE as u32;
            }
        }
    }

    /// Before the channel of `inst_ptr` starts again after a confirmed stop. Its unread packets are from
    /// before, and the GPU has no fault of it left to replay or cancel. Queues each fatal one without its
    /// channel, so that it is reported as unattributable, then scrubs them all. `unqueued` gets a fatal packet
    /// for which the queue has no room, once for packets of one page in a row. Returns how many of the others
    /// there are: they ask for a page that the stopped run no longer needs.
    pub fn end_unread_ring_inst(
        &mut self,
        ring: &mut [[u32; 8]],
        inst_ptr: u64,
        mut unqueued: impl FnMut(&[u32; 8]),
    ) -> u32 {
        if inst_ptr == 0 || !self.enabled {
            return 0;
        }
        let mut dropped = 0;
        let mut last = None;
        let limit = (self.max_entries as usize).min(ring.len());
        for slot in &ring[..limit] {
            if !FaultPacket::is_valid_raw(slot) {
                continue;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            let instance = (u64::from(slot[1]) << 32) | u64::from(slot[0] & !0xfff);
            if instance == inst_ptr {
                let mut fault = CoalescedFault::empty();
                fault.page_va = (u64::from(slot[3]) << 32) | u64::from(slot[2] & !0xfff);
                if !is_fatal_fault_type((slot[7] & 0x1f) as u8) {
                    dropped += 1;
                } else if !self.requeue_ready_cancelled(fault)
                    && last.replace(fault.page_va) != Some(fault.page_va)
                {
                    unqueued(slot);
                }
            }
        }
        self.invalidate_unread_ring_inst(ring, inst_ptr);
        dropped
    }

    /// The oldest identity whose cancel completed, for RC recovery. It is the owed cancel's first one too when the same
    /// fault came back before this (the queue holds an identity once): RC recovery gets it once, not again from
    /// [`Self::pending_first_cancelled`] when that cancel's flush completes or the ring is given back.
    fn pop_ready_cancelled(&mut self) -> Option<CoalescedFault> {
        if self.cancelled_ready_len == 0 || self.cancelled_len == 0 {
            return None;
        }
        let head = usize::from(self.cancelled_head);
        let entry = self.cancelled_queue[head];
        self.cancelled_head = ((head + 1) % MAX_QUEUED_CANCELLED_FAULTS) as u8;
        self.cancelled_len -= 1;
        self.cancelled_ready_len -= 1;
        if self
            .pending_first_cancelled
            .is_some_and(|f| f.inst_ptr == entry.inst_ptr && f.page_va == entry.page_va)
        {
            self.pending_first_cancelled = None;
        }
        Some(entry.to_coalesced())
    }

    /// Re-inserts a ready cancelled fault at the front of the queue (for example when RC
    /// recovery could not quiesce the GPU's IRQ line and requested a retry on the next tick).
    pub fn requeue_ready_cancelled(&mut self, fault: CoalescedFault) -> bool {
        let ready = usize::from(self.cancelled_ready_len);
        if self.contains_cancelled(&fault, ready) {
            return true;
        }
        let len = usize::from(self.cancelled_len);
        if len >= MAX_QUEUED_CANCELLED_FAULTS {
            return false;
        }
        let head = usize::from(self.cancelled_head);
        let new_head = (head + MAX_QUEUED_CANCELLED_FAULTS - 1) % MAX_QUEUED_CANCELLED_FAULTS;
        self.cancelled_head = new_head as u8;
        self.cancelled_queue[new_head] = CancelledFault {
            inst_ptr: fault.inst_ptr,
            page_va: fault.page_va,
        };
        self.cancelled_len = (len + 1) as u8;
        self.cancelled_ready_len = self.cancelled_ready_len.saturating_add(1);
        true
    }

    /// Issues the replay still owed (`pending_replay_start`), if any: [`ReplayType::Start`] when it went out.
    ///
    /// Once the MMU acknowledged the invalidate the replay has taken effect, whatever the FB flush after it returns,
    /// so the identities kept for it ([`Self::released`]) are dropped then, and with `drop_carry` the carry too
    /// ([`Self::hand_over`]). A flush that fails keeps the replay owed (CodeRabbit comment 5118814533).
    fn issue_pending_replay(&mut self, io: &mut impl RegisterIo) -> Result<ReplayType, NvStatus> {
        self.issue_pending_replay_then(io, false)
    }

    fn issue_pending_replay_then(
        &mut self,
        io: &mut impl RegisterIo,
        drop_carry: bool,
    ) -> Result<ReplayType, NvStatus> {
        if !self.pending_replay_start {
            return Ok(ReplayType::None);
        }
        // Pascal's MMU drops a replay that names a PDB outside its PDB_ID cache (NVIDIA's
        // `uvm_pascal_host.c`), so it gets one for all PDBs, as in nouveau's
        // `gp100_vmm_fault_replay`. That also needs no aperture for a PDB in video memory.
        let target_pdb = if self.pending_replay_multi_pdb || self.model == RingModel::Gp100 {
            None
        } else {
            self.pending_replay_pdb
        };
        issue_mmu_invalidate(io, target_pdb, ReplayType::Start)?;
        self.released_len = 0;
        if drop_carry {
            self.carried_len = 0;
            self.drain_stalled = false;
        } else {
            self.drop_mapped_carried();
        }
        fb_flush(io)?;
        self.clear_pending_replay_start();
        self.total_replays = self.total_replays.saturating_add(1);
        Ok(ReplayType::Start)
    }

    /// Retries any retained MMU replay/cancel operations from a prior timeout,
    /// returning `(replay_issued, cancelled_count, first_cancelled)` once completed.
    /// When `deliver_cancelled` is `false`, newly flushed cancelled identities remain
    /// ready in the queue without being popped.
    fn flush_pending_replays(
        &mut self,
        io: &mut impl RegisterIo,
        mapper: &mut impl FaultPageMapper,
        deliver_cancelled: bool,
    ) -> Result<(ReplayType, u32, Option<CoalescedFault>), NvStatus> {
        // The carry is drained before the replay goes out: an identity the re-check releases owes a
        // replay for its new mapping, and that replay must follow the mapping and precede the
        // cancel that ends the rest. The pass that fetches already drained the carry, so the drain
        // is a no-op there; a retained cancel that fetches nothing still owes it.
        if self.pending_cancel_global && (self.carried_len > 0 || self.released_len > 0) {
            self.drain_carried_to_queue(mapper);
            // The cancel delivers the identities the drain queued with the rest of the queue; count
            // them now (the ready prefix was delivered by an earlier cancel and is not counted
            // again). A replay that times out below returns with the carry already empty, and the
            // retry that issues the cancel finds nothing left to drain.
            let covered = self.cancelled_len.saturating_sub(self.cancelled_ready_len);
            self.pending_cancel_count = self.pending_cancel_count.max(u32::from(covered));
        } else if self.pending_replay_start && self.carried_len > 0 {
            // A replay without a cancel: a carried identity whose page now maps is resolved by it.
            self.release_mapped_carried(mapper);
        }
        let mut issued = self.issue_pending_replay(io)?;
        let mut cancelled = 0u32;
        let mut first_cancelled = None;
        if self.pending_cancel_global {
            // `REPLAY_CANCEL_GLOBAL` names no fault: it ends every waiting access, the carried
            // ones included. A flush that fetches nothing still owes the drain — the drain above
            // handed the held-back identities to the recovery queue before the cancel goes out, so
            // an access it ends has its identity queued, and counted them with the queue the
            // cancel delivers. The pass that fetches already drained the carry, so the drain above
            // was a no-op there.
            issue_mmu_invalidate(io, None, ReplayType::CancelGlobal)?;
            let queued = usize::from(self.cancelled_len);
            self.acked_cancel = Some(AckedCancel {
                covered: self.cancelled_len - self.cancelled_ready_len,
                first_unqueued: self
                    .pending_first_cancelled
                    .is_some_and(|f| !self.contains_cancelled(&f, queued)),
            });
            fb_flush(io)?;
            self.acked_cancel = None;
            cancelled = self.pending_cancel_count;
            let fallback_first = self.pending_first_cancelled.take();
            self.pending_cancel_global = false;
            self.pending_cancel_count = 0;
            self.cancelled_ready_len = self.cancelled_len;
            if deliver_cancelled {
                first_cancelled = self.pop_ready_cancelled().or(fallback_first);
            }
            self.total_cancels = self.total_cancels.saturating_add(1);
            if issued == ReplayType::None {
                issued = ReplayType::CancelGlobal;
            }
        }
        Ok((issued, cancelled, first_cancelled))
    }

    /// Flushes pending MMU replay/cancel work and, when `deliver_cancelled` is `true`,
    /// pops one ready cancelled identity. If a newer replay/cancel flush fails while an
    /// earlier already-flushed cancellation is ready, delivers that ready identity instead
    /// of withholding it behind the newer error (retaining the pending flush for retry).
    fn finish_service_flush(
        &mut self,
        io: &mut impl RegisterIo,
        mapper: &mut impl FaultPageMapper,
        deliver_cancelled: bool,
    ) -> Result<(ReplayType, u32, Option<CoalescedFault>), NvStatus> {
        let mut get_sync_err: Option<NvStatus> = None;
        if self.pending_get_sync {
            match self.write_get(io, self.cached_get) {
                Ok(()) => {
                    self.pending_get_sync = false;
                    self.hw_get = self.cached_get;
                }
                Err(err) => get_sync_err = Some(err),
            }
        }
        let replays_before = self.total_replays;
        let (replay_issued, cancelled, flushed_cancelled) =
            if self.pending_replay_start || self.pending_cancel_global {
                match self.flush_pending_replays(io, mapper, deliver_cancelled) {
                    Ok(res) => res,
                    Err(err) => {
                        if deliver_cancelled && self.has_ready_cancelled() {
                            let issued = if self.total_replays != replays_before {
                                ReplayType::Start
                            } else {
                                ReplayType::None
                            };
                            return Ok((issued, 0, self.pop_ready_cancelled()));
                        }
                        return Err(err);
                    }
                }
            } else {
                (ReplayType::None, 0, None)
            };
        let first_cancelled = flushed_cancelled.or_else(|| {
            if deliver_cancelled {
                self.pop_ready_cancelled()
            } else {
                None
            }
        });
        if let Some(err) = get_sync_err
            && first_cancelled.is_none()
            && replay_issued == ReplayType::None
        {
            return Err(err);
        }
        Ok((replay_issued, cancelled, first_cancelled))
    }

    /// A hardware disable failed or was deferred. The ring is not in
    /// use, but the hardware may still write to its memory, which must stay until a `disable` succeeds.
    /// Until then the ring does not start again.
    pub const fn off_unconfirmed(&self) -> bool {
        self.off_unconfirmed
    }

    /// Stops software servicing while PCI access is blocked. Keep the allocation until
    /// hardware disable succeeds or DMA is permanently contained.
    pub fn defer_disable(&mut self) {
        self.off_unconfirmed |= core::mem::take(&mut self.enabled);
    }

    /// The device was removed and can do no DMA any more, so nobody writes to the ring.
    pub fn device_removed(&mut self) {
        self.enabled = false;
        self.off_unconfirmed = false;
    }

    /// Initializes the ring software state and enables the hardware fault buffer. After an error it is
    /// disabled again, unless [`Self::off_unconfirmed`] says otherwise.
    pub fn enable(
        &mut self,
        io: &mut impl RegisterIo,
        phys_addr: u64,
        max_entries: u32,
        enable_hub_intr: bool,
    ) -> Result<u32, NvStatus> {
        if (phys_addr & 0xfff) != 0 || max_entries == 0 || max_entries > PTR_MASK {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.select(RingModel::Gv100)?;
        let started = enable_replayable_fault_buffer(io, phys_addr, max_entries, enable_hub_intr)
            .and_then(|rb| Ok((rb, read_get(io)?, read_put(io)?.index)));
        let (rb, get, put) = self.undo_failed(io, started)?;
        self.start(max_entries, get, put);
        Ok(rb)
    }

    /// Like [`Self::enable`] for Pascal's ring. `bar2_va` is the ring's address in BAR2 and
    /// `ring_entries` its size, which must be [`gp100_fault_ring::hardware_entries`].
    pub fn enable_gp100(
        &mut self,
        io: &mut impl RegisterIo,
        bar2_va: u64,
        ring_entries: u32,
        enable_intr: bool,
    ) -> Result<(), NvStatus> {
        gp100_fault_ring::check(io, bar2_va, ring_entries)?;
        self.select(RingModel::Gp100)?;
        let started = gp100_fault_ring::start(io, bar2_va, ring_entries, enable_intr);
        let index = self.undo_failed(io, started)?;
        self.start(ring_entries, index, index);
        Ok(())
    }

    /// Sets the registers of a start that comes next, and of the `disable` that undoes it.
    fn select(&mut self, model: RingModel) -> Result<(), NvStatus> {
        if self.off_unconfirmed {
            return Err(INVALID_STATE);
        }
        self.model = model;
        Ok(())
    }

    fn undo_failed<T>(
        &mut self,
        io: &mut impl RegisterIo,
        started: Result<T, NvStatus>,
    ) -> Result<T, NvStatus> {
        if started.is_err() {
            // `off_unconfirmed` keeps the result.
            let _ = self.disable(io);
        }
        started
    }

    fn start(&mut self, max_entries: u32, get: u32, put: u32) {
        self.enabled = true;
        self.max_entries = max_entries;
        self.cached_get = get;
        self.cached_put = put;
        self.hw_get = get;
        self.pending_get_sync = false;
        self.needs_resync = false;
        self.clear_pending_replay_start();
        self.clear_pending_cancel();
    }

    fn read_put(&self, io: &mut impl RegisterIo) -> Result<PutStatus, NvStatus> {
        match self.model {
            RingModel::Gv100 => read_put(io),
            RingModel::Gp100 => gp100_fault_ring::read_put(io, self.max_entries),
        }
    }

    fn write_get(&self, io: &mut impl RegisterIo, index: u32) -> Result<(), NvStatus> {
        match self.model {
            RingModel::Gv100 => write_get(io, index, true),
            RingModel::Gp100 => gp100_fault_ring::write_get(io, index),
        }
    }

    /// Hands the ring to another servicer (stock nvidia-uvm.ko's `nvUvmInterfaceOwnPageFaultIntr(TRUE)`, which then
    /// reads GET and PUT, `uvm_gpu_replayable_faults.c:128-129`). The GET this servicer owes for packets it consumed
    /// is written first, so the other servicer starts behind no slot whose `VALID` was cleared here, and a replay
    /// still owed is issued (it only retries stalled accesses, which then fault into the other servicer's ring). A
    /// cancel still owed is not issued: `REPLAY_CANCEL_GLOBAL` names no PDB and no address, so at the take it could
    /// cancel faults the other servicer has to answer. It waits for [`Self::resync`], which turns it into a replay;
    /// its identities stay queued for RC recovery, and its faults stay stalled until the replay or the other
    /// servicer's next one. While an earlier give-back is still unsettled ([`Self::needs_resync`]) nothing is done: the
    /// GET and the replay owed are from before that earlier hand-over, and the other servicer may have moved GET since.
    ///
    /// Fails, with the ring still this servicer's, when the owed GET cannot be written: stock nvidia-uvm.ko reads GET
    /// after the take (`fault_buffer_reinit_replayable_faults`, `uvm_gpu_replayable_faults.c:218`) and its fetch spins
    /// on an entry that is not valid (`fetch_fault_buffer_entries`, `:877`), so it would wait forever at a slot whose
    /// `VALID` was cleared here. It fails the same way when the owed replay cannot be issued, after the GET went out:
    /// the accesses it was for faulted into this servicer's ring, which consumed their packets, so they stay stalled
    /// until a replay, and the other servicer receives the ring and its cursors but not that obligation. The replay
    /// stays owed and the next pass here issues it. The caller refuses the take, which stock handles
    /// (`uvm_gpu_replayable_faults.c:188-193`).
    pub fn hand_over(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if !self.enabled || self.max_entries == 0 || self.needs_resync {
            return Ok(());
        }
        if self.pending_get_sync {
            self.write_get(io, self.cached_get)?;
            self.pending_get_sync = false;
            self.hw_get = self.cached_get;
        }
        // The replay can resolve a carried access whose page mapped outside the ring, and there is no mapper here to
        // re-check the carry (CodeRabbit comment 5117680477). If the take is then refused the carry would outlive that
        // access, and a later drain could queue it after its range was freed. The carry is dropped once the MMU
        // acknowledged the replay, even when the FB flush after it fails. A carried access that still waits faults
        // again after this replay and is confirmed afresh.
        self.issue_pending_replay_then(io, true)?;
        Ok(())
    }

    /// Takes the ring back after another servicer had it (stock nvidia-uvm.ko between
    /// `nvUvmInterfaceOwnPageFaultIntr(TRUE)` and `(FALSE)`): GET and PUT are read again as
    /// stock's `fault_buffer_init_replayable_faults` reads them when it starts servicing
    /// (`uvm_gpu_replayable_faults.c:128-129`). A read that fails, an all-ones word (a GPU off the bus) or a cursor
    /// outside the ring keeps the resync owed ([`Self::needs_resync`]) and the ring is not serviced until it succeeds.
    /// The packets the other servicer consumed are behind the hardware GET and are not read again. A GET write still
    /// owed is kept only when GET is where this servicer left it ([`Self::hw_get`]); otherwise the other servicer moved
    /// past it and the write would move GET back. A cancel left from before the hand-over ([`Self::hand_over`] leaves
    /// every owed cancel) is not issued: a global cancel now would hit whatever faults the other servicer left
    /// stalled. A replay is issued in its place
    /// (it only retries stalled accesses): a fault it was for that is still stalled faults again and is serviced here,
    /// and cancelled with the faults of this ownership if it is still fatal. The identities that waited for the
    /// abandoned cancel are dropped, not handed to RC recovery: RC is told only of a cancel the hardware completed
    /// (it then skips its own MMU cancel), and an access still fatal reaches it again through that later cancel.
    /// Identities whose cancel completed before the hand-over stay queued for RC recovery, and so do those of a cancel
    /// the MMU acknowledged whose FB flush failed ([`Self::acked_cancel`]): it took effect, so the accesses it removed
    /// fault no more and only RC can report them; identities queued after it are dropped as above.
    pub fn resync(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if !self.enabled || self.max_entries == 0 {
            self.needs_resync = false;
            return Ok(());
        }
        self.needs_resync = true;
        let (get, put) = self.read_cursors(io)?;
        if !(self.pending_get_sync && get == self.hw_get) {
            self.cached_get = get;
            self.pending_get_sync = false;
        }
        self.hw_get = get;
        self.cached_put = put;
        if self.pending_cancel_global {
            // an acknowledged cancel took effect: what waited for it then goes to RC recovery, as a completed cancel's
            // identities do; the rest is dropped
            let fallback_first = self.pending_first_cancelled.take();
            let acked = self.acked_cancel.take();
            if let Some(a) = acked {
                let waiting = self.cancelled_len - self.cancelled_ready_len;
                self.cancelled_ready_len += a.covered.min(waiting);
            }
            self.cancelled_len = self.cancelled_ready_len;
            // the identity a full queue held only here, as `flush_pending_replays` delivers it: not one the queue held
            // at the acknowledgement, which may have gone to RC recovery since (the fallback itself is delivered only
            // by a flush that completed, which clears it)
            if let Some(first) = fallback_first.filter(|_| {
                acked.is_some_and(|a| a.first_unqueued) && self.cancelled_ready_len == 0
            }) {
                self.requeue_ready_cancelled(first);
            }
            self.pending_cancel_global = false;
            self.pending_cancel_count = 0;
            self.record_pending_replay_pdb(None, true);
            self.pending_replay_start = true;
        }
        // The carried identities belong to the ownership before the hand-over: the other servicer serviced or
        // cancelled their accesses, or a still-waiting one faults again into this ring and is confirmed afresh. A
        // stale carry would let a later drain queue an identity whose access already ended.
        self.carried_len = 0;
        self.released_len = 0;
        self.drain_stalled = false;
        self.needs_resync = false;
        Ok(())
    }

    /// A pass that cannot read the ring (a resync still owed) still hands RC recovery one identity whose cancel the
    /// hardware already completed; it touches no register.
    pub fn take_ready_cancelled(&mut self, deliver_cancelled: bool) -> Option<ServiceSummary> {
        if !deliver_cancelled {
            return None;
        }
        let first_cancelled = self.pop_ready_cancelled()?;
        Some(ServiceSummary {
            raw_fetched: 0,
            coalesced_count: 0,
            pages_mapped: 0,
            already_mapped: 0,
            cancelled: 0,
            replay_issued: ReplayType::None,
            first_cancelled: Some(first_cancelled),
        })
    }

    /// GET and PUT as [`Self::resync`] reads them, without the flags, which stay for the next fetch: on GV100 an
    /// all-ones word (a GPU off the bus) is refused, on Pascal a PRI error; a cursor outside the ring is refused on
    /// both.
    fn read_cursors(&self, io: &mut impl RegisterIo) -> Result<(u32, u32), NvStatus> {
        match self.model {
            RingModel::Gv100 => {
                let raw_get = io.read32(FAULT_BUFFER_GET)?;
                let raw_put = io.read32(FAULT_BUFFER_PUT)?;
                let get = raw_get & PTR_MASK;
                let put = raw_put & PTR_MASK;
                if raw_get == u32::MAX
                    || raw_put == u32::MAX
                    || get >= self.max_entries
                    || put >= self.max_entries
                {
                    return Err(INVALID_STATE);
                }
                Ok((get, put))
            }
            RingModel::Gp100 => gp100_fault_ring::read_cursors(io, self.max_entries),
        }
    }

    /// PUT when the ring holds packets no fetch has read, `None` when it holds none. Unread means between
    /// `cached_get`, where the next fetch reads, and PUT: a GET write that failed and is still owed
    /// (`pending_get_sync`) leaves the hardware GET behind `cached_get`, so comparing PUT with the hardware GET would
    /// count packets already read as unread, and would see an empty ring when PUT wraps to the hardware GET with
    /// packets still unread (randomchaos7800-hub, review 6587999850). The cursors are read with
    /// [`Self::read_cursors`], so a bad GET or PUT word is still refused.
    fn unread_put(&self, io: &mut impl RegisterIo) -> Result<Option<u32>, NvStatus> {
        let (_, put) = self.read_cursors(io)?;
        Ok((put != self.cached_get).then_some(put))
    }

    /// Disables the hardware fault buffer and resets software enable state. When this fails, the
    /// hardware may still write to the ring ([`Self::off_unconfirmed`]).
    pub fn disable(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        self.enabled = false;
        self.pending_get_sync = false;
        self.needs_resync = false;
        self.clear_pending_replay_start();
        self.clear_pending_cancel();
        let disabled = match self.model {
            RingModel::Gv100 => disable_replayable_fault_buffer(io),
            RingModel::Gp100 => gp100_fault_ring::disable(io),
        };
        self.off_unconfirmed = disabled.is_err();
        disabled
    }

    /// Checks whether replayable faults are pending (`uvm_parent_gpu_replayable_faults_pending`,
    /// `uvm_gpu_replayable_faults.c:318-342`):
    /// 0. Retained unreplayed/uncancelled work or deferred GET sync from a prior BAR0 error
    /// 1. Fast path 1: `cached_get != cached_put`
    /// 2. Fast path 2: `VALID` bit set on `ring[cached_get]`
    /// 3. Slow path: read hardware `PUT(1)` over BAR0 and update `cached_put`.
    pub fn has_pending_faults(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &[[u32; 8]],
    ) -> Result<bool, NvStatus> {
        if !self.enabled || self.max_entries == 0 || (self.max_entries as usize) > ring.len() {
            return Ok(false);
        }
        if self.pending_get_sync
            || self.pending_replay_start
            || self.pending_cancel_global
            || self.cancelled_ready_len > 0
        {
            return Ok(true);
        }
        if self.cached_get != self.cached_put {
            return Ok(true);
        }
        let idx = self.cached_get as usize;
        if idx < ring.len() && FaultPacket::is_valid_raw(&ring[idx]) {
            return Ok(true);
        }
        let put = self.read_put(io)?;
        if put.overflow {
            self.overflow_count = self.overflow_count.saturating_add(1);
        }
        self.cached_put = put.index % self.max_entries;
        Ok(self.cached_get != self.cached_put)
    }

    /// Fetches up to `out_batch.len()` coalesced faults (or at most `max_raw` raw entries)
    /// from the hardware ring, clears each entry's `VALID` bit, coalesces duplicates on
    /// `(inst_ptr, page_va)` keeping the most intrusive access type, and updates hardware `GET(1)`.
    pub fn fetch_and_coalesce(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        out_batch: &mut [CoalescedFault],
        max_raw: u32,
    ) -> Result<FetchSummary, NvStatus> {
        self.fetch_and_coalesce_inner(io, ring, out_batch, max_raw, false)
    }

    fn fetch_and_coalesce_inner(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        out_batch: &mut [CoalescedFault],
        max_raw: u32,
        defer_get_write_err: bool,
    ) -> Result<FetchSummary, NvStatus> {
        if !self.enabled
            || self.max_entries == 0
            || (self.max_entries as usize) > ring.len()
            || out_batch.is_empty()
        {
            return Ok(FetchSummary {
                raw_fetched: 0,
                coalesced_count: 0,
                overflow_seen: false,
                getptr_corrupted_seen: false,
            });
        }

        let mut overflow_seen = false;
        let mut getptr_corrupted_seen = false;

        if self.cached_get == self.cached_put {
            let put = self.read_put(io)?;
            overflow_seen = put.overflow;
            getptr_corrupted_seen = put.getptr_corrupted;
            if overflow_seen {
                self.overflow_count = self.overflow_count.saturating_add(1);
            }
            self.cached_put = put.index % self.max_entries;
        }

        let mut get = self.cached_get;
        let put = self.cached_put;
        let mut raw_fetched = 0u32;
        let mut coalesced_count = 0usize;

        while get != put && raw_fetched < max_raw {
            let slot = &mut ring[get as usize];
            if !FaultPacket::is_valid_raw(slot) {
                // Hardware may still be completing the PCIe write for this slot.
                // Match `FAULT_FETCH_MODE_BATCH_READY`: stop and service what we have.
                break;
            }
            let pkt = match self.model {
                RingModel::Gv100 => FaultPacket::decode(slot),
                RingModel::Gp100 => FaultPacket::decode_b069(slot),
            };
            FaultPacket::clear_valid_raw(slot);

            let candidate = CoalescedFault::from_packet(&pkt);
            let mut merged = false;
            if !candidate.is_fatal {
                for existing in out_batch[..coalesced_count].iter_mut() {
                    if (existing.page_va == candidate.page_va)
                        & (existing.inst_ptr == candidate.inst_ptr)
                        & !existing.is_fatal
                    {
                        existing.access_type_mask |= candidate.access_type_mask;
                        existing.num_instances = existing.num_instances.saturating_add(1);
                        if access_intrusiveness(candidate.access_type)
                            > access_intrusiveness(existing.access_type)
                        {
                            existing.access_type = candidate.access_type;
                        }
                        merged = true;
                        break;
                    }
                }
            }

            if !merged {
                if coalesced_count >= out_batch.len() {
                    // Restore VALID bit is not possible cleanly; instead we check capacity
                    // before consuming if out_batch is full — wait: check before decoding below.
                    break;
                }
                out_batch[coalesced_count] = candidate;
                coalesced_count += 1;
            }

            raw_fetched += 1;
            get += 1;
            if get >= self.max_entries {
                get = 0;
            }

            // If `out_batch` is now completely full, stop fetching so the next entry
            // stays unread with its VALID bit intact for the next pass.
            if coalesced_count == out_batch.len() {
                break;
            }
        }

        if raw_fetched > 0 || overflow_seen || getptr_corrupted_seen {
            self.cached_get = get;
            if let Err(err) = self.write_get(io, get) {
                self.pending_get_sync = true;
                if !defer_get_write_err || raw_fetched == 0 {
                    return Err(err);
                }
            } else {
                self.pending_get_sync = false;
                self.hw_get = get;
            }
        }

        self.total_fetched = self.total_fetched.saturating_add(u64::from(raw_fetched));
        self.total_coalesced = self.total_coalesced.saturating_add(coalesced_count as u64);

        Ok(FetchSummary {
            raw_fetched,
            coalesced_count,
            overflow_seen,
            getptr_corrupted_seen,
        })
    }

    /// Drops every unread packet up to the GPU's current PUT. `false` when it stopped at a packet the GPU has not
    /// finished writing: GET must not pass it, or its late `VALID` would be read as a new fault after a wrap.
    fn discard_unread(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
    ) -> Result<bool, NvStatus> {
        let put = self.read_put(io)?;
        if put.overflow {
            self.overflow_count = self.overflow_count.saturating_add(1);
        }
        self.cached_put = put.index % self.max_entries;
        while self.cached_get != self.cached_put {
            let slot = &mut ring[self.cached_get as usize];
            if !FaultPacket::is_valid_raw(slot) {
                break;
            }
            FaultPacket::clear_valid_raw(slot);
            self.cached_get = (self.cached_get + 1) % self.max_entries;
        }
        // Owed until it is written: `finish_service_flush` retries it.
        self.pending_get_sync = true;
        self.write_get(io, self.cached_get)?;
        self.pending_get_sync = false;
        self.hw_get = self.cached_get;
        Ok(self.cached_get == self.cached_put)
    }

    /// Tells a stale packet from an access that still faults, as `service_fault_batch_for_cancel` does
    /// (`uvm_gpu_replayable_faults.c`, open-gpu-kernel-modules 580.178.04): with the ranges locked against changes,
    /// drop the unread packets, replay, and fetch what faults again. A packet of an access that an earlier replay
    /// resolved does not come back. `None` when the ring could not be emptied: nothing is confirmed then, and the owed
    /// replay brings the live faults back to a later pass.
    /// The wait after the replay is bounded: stock divergence SD-4964.
    ///
    /// The previous replay and the TLB invalidate of every freed range were acknowledged globally before their caller
    /// dropped the lock, so no packet from before them arrives after the PUT read here.
    fn flush_and_refetch(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        out_batch: &mut [CoalescedFault],
        max_raw: u32,
        mapper: &mut impl FaultPageMapper,
    ) -> Result<Option<FetchSummary>, NvStatus> {
        if !self.discard_unread(io, ring)? {
            return Ok(None);
        }
        if self.pending_replay_start && self.carried_len > 0 {
            self.release_mapped_carried(mapper);
        }
        self.issue_pending_replay(io)?;
        for _ in 0..REFAULT_PUT_READS {
            // Without the flags of lost faults: on Pascal a read of them clears them, and the fetch counts them.
            if self.unread_put(io)?.is_some() {
                break;
            }
        }
        self.fetch_and_coalesce_inner(io, ring, out_batch, max_raw, true)
            .map(Some)
    }

    /// End-to-end fault service pass:
    /// 1. Fetches & coalesces a batch of replayable faults from the hardware ring.
    /// 2. Maps each serviceable faulting page via `mapper`. A fault without a live range is cancelled only if it
    ///    comes back after a flush of the ring and a replay.
    /// 3. Flushes the GPU TLB and issues `REPLAY_START` (`0x100cbc`) — or
    ///    `REPLAY_CANCEL_GLOBAL` if any unserviceable/fatal fault must be cancelled.
    pub fn service_batch(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        scratch: &mut [CoalescedFault],
        mapper: &mut impl FaultPageMapper,
    ) -> Result<ServiceSummary, NvStatus> {
        self.service_batch_with_cancel_delivery(io, ring, scratch, mapper, true)
    }

    /// Like [`Self::service_batch`], but only pops one ready cancelled fault into
    /// `ServiceSummary::first_cancelled` when `deliver_cancelled` is `true`. Engines called
    /// with `deliver_cancelled == false` still fetch, map, and replay new faults whenever
    /// their cancelled-fault queue has spare capacity, keeping multi-GPU progress independent
    /// of another GPU's cancellation backlog.
    pub fn service_batch_with_cancel_delivery(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        scratch: &mut [CoalescedFault],
        mapper: &mut impl FaultPageMapper,
        deliver_cancelled: bool,
    ) -> Result<ServiceSummary, NvStatus> {
        // Never consume more distinct hardware faults than remaining cancelled-queue slots so
        // every cancelled fault identity is guaranteed to reach RC recovery even if every entry
        // in the batch cancels or the hardware cancel flush times out.
        let free_slots = self.free_cancel_slots();
        let fetch_cap = scratch.len().min(free_slots);
        let max_raw = (fetch_cap as u32).saturating_mul(8).max(16);
        let mut fetched = if free_slots == 0 {
            FetchSummary {
                raw_fetched: 0,
                coalesced_count: 0,
                overflow_seen: false,
                getptr_corrupted_seen: false,
            }
        } else {
            match self.fetch_and_coalesce_inner(io, ring, &mut scratch[..fetch_cap], max_raw, true)
            {
                Ok(summary) => summary,
                Err(err) => {
                    // Deliver any already-flushed ready cancelled fault even when the next
                    // hardware PUT/GET BAR0 access fails, keeping all unfinished MMU work intact.
                    if deliver_cancelled && self.has_ready_cancelled() {
                        return Ok(ServiceSummary {
                            raw_fetched: 0,
                            coalesced_count: 0,
                            pages_mapped: 0,
                            already_mapped: 0,
                            cancelled: 0,
                            replay_issued: ReplayType::None,
                            first_cancelled: self.pop_ready_cancelled(),
                        });
                    }
                    return Err(err);
                }
            }
        };
        if fetched.raw_fetched == 0 {
            let (replay_issued, cancelled, first_cancelled) =
                self.finish_service_flush(io, mapper, deliver_cancelled)?;
            return Ok(ServiceSummary {
                raw_fetched: 0,
                coalesced_count: 0,
                pages_mapped: 0,
                already_mapped: 0,
                cancelled,
                replay_issued,
                first_cancelled,
            });
        }

        let mut pages_mapped = 0u32;
        let mut already_mapped = 0u32;
        let mut cancelled = 0u32;
        let mut first_cancelled: Option<CoalescedFault> = None;
        let mut single_pdb: Option<u64> = None;
        let mut multi_pdb = false;

        // Set once the batch holds only faults that came back after a flush and a replay.
        let mut confirmed = false;
        // Whether the drain ended because every fault is accounted for, as opposed to the ring
        // refusing to empty (`flush_and_refetch` could not discard the unread packets). Only the
        // former lets the held-back drain cancel go out.
        let mut confirm_complete = false;
        // Whether this pass carried a `NoRange` identity the hold-back did not hold yet. A drain
        // pass that carries nothing new has sent the refetch past every reachable waiting access.
        let mut carry_grew = false;
        // Whether the current batch had a serviceable fault, so that it needs a replay.
        let mut serviced = false;
        let mut raw_fetched = fetched.raw_fetched;
        let mut coalesced_count = fetched.coalesced_count;

        loop {
            let mut unconfirmed = false;
            // Packets the GPU wrote past `cached_get` that no fetch has read yet (an error counts as unread).
            // A global cancel would end their accesses too, and their identities would not be queued.
            let unread = confirmed && self.unread_put(io).map_or(true, |put| put.is_some());
            for fault in &scratch[..fetched.coalesced_count] {
                // An entry scrubbed by `invalidate_unread_ring_inst`: its channel is gone, so the GPU
                // has no fault left to cancel for it. `REPLAY_CANCEL_GLOBAL` has no target and would
                // cancel the serviceable faults of every other context instead. A fatal packet with
                // instance 0 and another fault type did not come from the scrub: it is cancelled.
                if fault.inst_ptr == 0 && fault.fault_type == SCRUBBED_FAULT_TYPE {
                    continue;
                }
                let counted = confirmed
                    && cancelled > 0
                    && self.contains_cancelled(fault, usize::from(self.cancelled_len));
                if fault.is_fatal {
                    self.queue_fatal(fault, confirmed, &mut cancelled, &mut first_cancelled);
                    continue;
                }
                match mapper.map_fault_page(fault) {
                    FaultMapResult::Mapped { pdb_phys } => {
                        pages_mapped += 1;
                        serviced = true;
                        self.uncarry(fault);
                        if pdb_phys == 0 {
                            multi_pdb = true;
                        } else {
                            match single_pdb {
                                None => single_pdb = Some(pdb_phys),
                                Some(prev) if prev != pdb_phys => multi_pdb = true,
                                _ => {}
                            }
                        }
                    }
                    FaultMapResult::AlreadyMapped { pdb_phys } => {
                        already_mapped += 1;
                        serviced = true;
                        self.uncarry(fault);
                        if pdb_phys == 0 {
                            multi_pdb = true;
                        } else {
                            match single_pdb {
                                None => single_pdb = Some(pdb_phys),
                                Some(prev) if prev != pdb_phys => multi_pdb = true,
                                _ => {}
                            }
                        }
                    }
                    FaultMapResult::NoRange if !confirmed => unconfirmed = true,
                    // Not cancelled yet: the replay this pass issues makes a still-waiting access
                    // fault again, and the global cancel would end the unread accesses too. The
                    // identity is confirmed (it came back after a flush and a replay), so it is
                    // carried instead of dropped: it does not take a recovery-queue slot, and the
                    // held set cancels once the drain can make no more progress, rather than
                    // deferring for ever.
                    FaultMapResult::NoRange if unread => {
                        if self.carry_cancelled(fault) {
                            carry_grew = true;
                        }
                        self.drain_stalled = true;
                    }
                    FaultMapResult::NoRange | FaultMapResult::Cancel => {
                        if !counted {
                            cancelled += 1;
                        }
                        if first_cancelled.is_none() {
                            first_cancelled = Some(*fault);
                        }
                        let _ = self.enqueue_cancelled(fault);
                    }
                }
            }
            if !unconfirmed {
                confirm_complete = true;
                break;
            }
            // The faults to confirm may belong to any PDB.
            self.pending_replay_start = true;
            self.record_pending_replay_pdb(None, true);
            // A cancel owed for a fatal fault of this batch waits for the confirming fetch: `REPLAY_CANCEL_GLOBAL` names
            // no fault, so it would also cancel the faults that are not confirmed yet, without queueing their identity.
            // The fatal faults keep their queue slots, and at least the slot of one unconfirmed fault is free.
            let refetch_cap = fetch_cap.min(self.free_cancel_slots());
            // On an error the replay, and the GET if it was not written, stay owed to `finish_service_flush`.
            let Ok(Some(again)) =
                self.flush_and_refetch(io, ring, &mut scratch[..refetch_cap], max_raw, mapper)
            else {
                break;
            };
            confirmed = true;
            serviced = false;
            single_pdb = None;
            multi_pdb = false;
            raw_fetched = raw_fetched.saturating_add(again.raw_fetched);
            coalesced_count += again.coalesced_count;
            fetched = again;
        }

        self.total_pages_mapped = self
            .total_pages_mapped
            .saturating_add(u64::from(pages_mapped));

        // Record required MMU replay/cancel work BEFORE issuing hardware writes so a
        // FIFO, ACK, or FB-flush timeout retains all unfinished replay/cancel steps and
        // every cancelled fault identity for retry on the next pass.
        // Bounded drain: a pass that confirmed no new identity has sent the refetch past every
        // reachable waiting access, so holding the confirmed range-less identities back any
        // longer only defers them for ever while the ring keeps refaulting. Move them to the
        // recovery queue and cancel; a full carry cancels too, it can hold no more.
        let mut drain_cancel = confirmed
            && confirm_complete
            && self.drain_stalled
            && (!carry_grew || self.carried_len as usize >= MAX_QUEUED_CANCELLED_FAULTS);
        // The bounded confirming refetch may have left a waiting access's refault unread while it
        // confirmed an identity the carry already holds. Read those refaults into the carry before
        // the drain's cancel goes out: `REPLAY_CANCEL_GLOBAL` names no fault and would end their
        // accesses without their identities queued, even though the recovery queue has room.
        if drain_cancel {
            let drained = self.carry_unread_refaults(
                io,
                ring,
                scratch,
                mapper,
                &mut cancelled,
                &mut first_cancelled,
            );
            let (extra_raw, extra_coalesced, complete) = match drained {
                Ok(read) => read,
                // A refetch that fails part way through the drain leaves its partial progress in
                // the ring state — the fatal packets it consumed are queued and counted by
                // `queue_fatal`, the refaults it read are held by the carry — while this pass's
                // `cancelled` count and `first_cancelled` identity go with the error. Record the
                // cancel's obligation, its count and its first identity before propagating, as
                // the success path below does: the retry's `flush_pending_replays` re-checks the
                // carry, hands the held identities to the recovery queue and issues
                // `REPLAY_CANCEL_GLOBAL` exactly once. Without this the drain's cancels are
                // never delivered and the carried identities wait for a pass that owes no cancel.
                Err(err) => {
                    self.pending_cancel_global = true;
                    self.pending_cancel_count = self.pending_cancel_count.max(u32::from(
                        self.cancelled_len.saturating_sub(self.cancelled_ready_len),
                    ));
                    if self.pending_first_cancelled.is_none() {
                        self.pending_first_cancelled = first_cancelled;
                    }
                    // A page the confirming batch mapped owes its replay like on the success path
                    // below; `flush_pending_replays` issues it before the retained cancel.
                    if serviced {
                        self.pending_replay_start = true;
                        let target_pdb = if multi_pdb { None } else { single_pdb };
                        self.record_pending_replay_pdb(target_pdb, multi_pdb);
                    }
                    return Err(err);
                }
            };
            raw_fetched = raw_fetched.saturating_add(extra_raw);
            coalesced_count = coalesced_count.saturating_add(extra_coalesced);
            // The read stopped at a packet the GPU has not finished writing. Its access waits, and the drain's
            // `REPLAY_CANCEL_GLOBAL` would end it with its identity unread (CodeRabbit comment 5122987844). When
            // nothing else owes a cancel, defer the drain's: the carry stays held and `drain_stalled` set, and the
            // replay the carried accesses wait on is owed, so the next pass reads the finished packet and drains
            // again. Bounded by `MAX_DRAIN_DEFERRALS`, after which the cancel goes out as before.
            if !complete
                && cancelled == 0
                && !self.pending_cancel_global
                && self.drain_deferrals < MAX_DRAIN_DEFERRALS
            {
                self.drain_deferrals += 1;
                drain_cancel = false;
                self.pending_replay_start = true;
                self.record_pending_replay_pdb(None, true);
            } else {
                self.drain_deferrals = 0;
            }
        }
        // Every pass that issues a global cancel moves the carried identities to the recovery
        // queue first: `REPLAY_CANCEL_GLOBAL` names no fault, so it ends every waiting access,
        // the carried ones included. A carried identity left behind would have its access ended
        // without its identity queued. A fatal fault of the batch owes a global cancel even when
        // the drain hold-back is not yet satisfied, so the drain runs for any cancel pass, not
        // only for the drain cancel.
        // A global cancel retained from an earlier pass is still owed, so it takes the carry along too.
        let cancel_pass = cancelled > 0 || drain_cancel || self.pending_cancel_global;
        let retained_cancel = self.pending_cancel_global;
        let carried_queued = cancel_pass && (self.carried_len > 0 || self.released_len > 0);
        let drain_queued = if cancel_pass {
            self.drain_carried_to_queue(mapper)
        } else {
            0
        };
        // When the drain queued no identity and nothing else owes a cancel in this pass, the global
        // cancel is skipped: `REPLAY_CANCEL_GLOBAL` names no fault, and it would end the waiting
        // accesses of every other context without their identities queued, while the replay any
        // release owes follows the mappings that resolved it. That holds whether the re-check
        // released every carried identity or the drain found the carry and the released set empty
        // (randomchaos7800-hub, review 6587999850): either way a cancel would have nothing queued to
        // deliver. A fatal or unserviceable fault of the batch (`cancelled`), a drain that queued
        // identities (`drain_queued`), or a cancel retained from an earlier pass still owes it.
        let skip_global_cancel =
            cancel_pass && drain_queued == 0 && cancelled == 0 && !retained_cancel;
        if cancel_pass && !skip_global_cancel {
            self.pending_cancel_global = true;
            // The cancel delivers every identity still waiting for it, the drained ones included, so the
            // count is the waiting part of the queue; the ready prefix was delivered by an earlier cancel
            // and is not counted again. Without a drain the count stays the pass's own cancels.
            self.pending_cancel_count = if carried_queued || drain_cancel {
                self.pending_cancel_count.max(u32::from(
                    self.cancelled_len.saturating_sub(self.cancelled_ready_len),
                ))
            } else {
                self.pending_cancel_count.saturating_add(cancelled)
            };
            if self.pending_first_cancelled.is_none() {
                self.pending_first_cancelled = first_cancelled;
            }
        }
        // The replay of `flush_and_refetch` serves a batch in which nothing came back. A drain
        // cancel ends the waiting accesses like any other cancel, so it suppresses the replay
        // the same way.
        if ((cancelled == 0 && !drain_cancel) || serviced)
            && !(confirmed && fetched.raw_fetched == 0)
        {
            self.pending_replay_start = true;
            let target_pdb = if multi_pdb { None } else { single_pdb };
            self.record_pending_replay_pdb(target_pdb, multi_pdb);
        }
        let (mut replay_issued, cancelled, first_cancelled) =
            self.finish_service_flush(io, mapper, deliver_cancelled)?;
        if confirmed && replay_issued == ReplayType::None {
            replay_issued = ReplayType::Start;
        }

        Ok(ServiceSummary {
            raw_fetched,
            coalesced_count: coalesced_count as u32,
            pages_mapped,
            already_mapped,
            cancelled,
            replay_issued,
            first_cancelled,
        })
    }
}

/// Targeted per-channel RC fault cancel matching 580.178.04 `_nv040663rm`:
/// writes `NV_PFB_PRI_MMU_INVALIDATE_PDB` (`0x100cb8`) + `UPPER_PDB` (`0x100cec`) for the
/// faulting channel's instance block / PDB, then writes `NV_PFB_PRI_MMU_INVALIDATE` (`0x100cbc`)
/// with `REPLAY_CANCEL_TARGETED` (`3 << 3`) and `ALL_VA = 0` (bit 1 cleared) and polls
/// `NV_PFB_PRI_MMU_CTRL` (`0x100c80`) bit 15 (`0x8000`) until complete.
pub fn issue_mmu_cancel_targeted<R: RegisterIo>(
    io: &mut R,
    pdb_phys: u64,
    in_sysmem: bool,
) -> Result<(), NvStatus> {
    let aperture_bit: u32 = if in_sysmem { 1 << 1 } else { 0 };
    let lo = ((pdb_phys >> 12) as u32) << 4 | aperture_bit;
    let hi = (pdb_phys >> 40) as u32;
    io.write32(0x0010_0cb8, lo)?;
    io.write32(0x0010_0cec, hi)?;
    // ALL_PDB=0, ALL_VA=0 (targeted), REPLAY_CANCEL_TARGETED (3 << 3), TRIGGER (1 << 31).
    let trigger: u32 = (1 << 31) | (3 << 3) | (1 << 6) | (1 << 7);
    io.write32(0x0010_0cbc, trigger)?;
    for _ in 0..100_000 {
        if (io.read32(0x0010_0c80)? & 0x8000) != 0 {
            return Ok(());
        }
    }
    Err(NvStatus(0x65)) // NV_ERR_TIMEOUT
}

/// Non-replayable MMU fault queue 0 BAR0 registers (`NV_PFB_PRI_MMU_FAULT_BUFFER_*(0)`,
/// `hwref/volta/gv100/dev_fb.h:29-65`: `0x100e24..0x100e34`).
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_LO: u32 = 0x0010_0e24;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_HI: u32 = 0x0010_0e28;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET: u32 = 0x0010_0e2c;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_PUT: u32 = 0x0010_0e30;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_SIZE: u32 = 0x0010_0e34;

/// `NV_PFAULT_FAULT_TYPE_POISONED` (`0x0e`, `hwref/{volta,turing,ampere,hopper}/dev_fault.h`)
/// — ECC poison consumption fault.
pub const FAULT_TYPE_POISONED: u8 = 0x0e;

/// Summary of draining non-replayable fault queue 0 (`0x100e24..0x100e34`) and classifying
/// ECC poison faults through `EccPoisonController` (Xid 94 contained vs Xid 95 uncontained).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonReplayableDrainSummary {
    pub drained: u32,
    pub poison_contained_xid94: u32,
    pub poison_uncontained_xid95: u32,
}

/// Drains pending entries from non-replayable fault queue 0 (`0x100e2c`/`0x100e30`) and
/// feeds any `FAULT_TYPE_POISONED` (`0x0e`) packets into `poison` for Xid 94/95 containment.
pub fn drain_non_replayable_fault_queue<R: RegisterIo>(
    io: &mut R,
    ring_bytes: &[u8],
    ring_entries: u32,
    poison: &mut crate::gpu::ecc_poison::EccPoisonController,
) -> Result<NonReplayableDrainSummary, NvStatus> {
    use crate::gpu::ecc_poison::{ContainmentVerdict, PoisonSource};
    if ring_entries == 0 || ring_bytes.len() < (ring_entries as usize) * 32 {
        return Err(NvStatus(0x1f));
    }
    let mut get = io.read32(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET)? & 0x000f_ffff;
    let put = io.read32(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_PUT)? & 0x000f_ffff;
    let mut summary = NonReplayableDrainSummary {
        drained: 0,
        poison_contained_xid94: 0,
        poison_uncontained_xid95: 0,
    };
    while get != put && summary.drained < ring_entries {
        let idx = (get % ring_entries) as usize;
        let off = idx * 32;
        let w0 = crate::le::idx::u32(ring_bytes, off);
        let w2 = crate::le::idx::u32(ring_bytes, off + 8);
        let w3 = crate::le::idx::u32(ring_bytes, off + 12);
        let w7 = crate::le::idx::u32(ring_bytes, off + 28);
        let fault_type = (w7 & 0x1f) as u8;
        if fault_type == FAULT_TYPE_POISONED {
            let addr = ((u64::from(w3) << 32) | u64::from(w2)) & !0xfff;
            let chid_hint = (w0 >> 12) & 0xfff;
            match poison.handle_poison_event(PoisonSource::FbDram, Some(chid_hint), addr) {
                ContainmentVerdict::ContainedXid94 { .. } => {
                    summary.poison_contained_xid94 += 1;
                }
                ContainmentVerdict::UncontainedXid95 { .. } => {
                    summary.poison_uncontained_xid95 += 1;
                }
            }
        }
        get = (get + 1) % ring_entries;
        summary.drained += 1;
    }
    if summary.drained > 0 {
        io.write32(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET, get)?;
    }
    Ok(summary)
}

/// Which managed range a replayable fault maps. `candidates` are `(range, owner)`
/// of the ranges that cover the fault's VA and have a page tree on the faulting GPU, in table
/// order. `faulting` is the owner of the page tree of the faulting channel, found from the
/// fault's instance pointer, or `None` when it names no known tree. A known owner takes only a
/// range of its own (or of owner 0, as the tree test does). An unknown owner takes a range only
/// when all candidates have one owner: two processes may use the same VA.
pub fn pick_fault_range<T>(
    candidates: impl IntoIterator<Item = (T, usize)>,
    faulting: Option<usize>,
) -> Option<T> {
    let mut first: Option<(T, usize)> = None;
    for (range, owner) in candidates {
        match (faulting, &first) {
            (Some(own), _) if owner == own || owner == 0 => return Some(range),
            (Some(_), _) => {}
            (None, None) => first = Some((range, owner)),
            (None, Some((_, seen))) if *seen != owner => return None,
            (None, Some(_)) => {}
        }
    }
    first.map(|(range, _)| range)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    struct MockGpu {
        writes: Vec<(u32, u32)>,
        put: u32,
        get: u32,
        size: u32,
        inv_status: u32,
        fb_flush: u32,
        fail_get_read: bool,
        /// What `SIZE` reads as, whatever was written.
        size_reads: Option<u32>,
    }

    impl MockGpu {
        fn new() -> Self {
            Self {
                writes: Vec::new(),
                put: 0,
                get: 0,
                size: 0,
                inv_status: 0x0020_8001, // FIFO space + ACK ready
                fb_flush: 0,
                fail_get_read: false,
                size_reads: None,
            }
        }
    }

    impl RegisterIo for MockGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                FAULT_BUFFER_GET if self.fail_get_read => return Err(INVALID_STATE),
                FAULT_BUFFER_GET => self.get,
                FAULT_BUFFER_PUT => self.put,
                FAULT_BUFFER_SIZE => self.size_reads.unwrap_or(self.size),
                MMU_INVALIDATE_STATUS => self.inv_status,
                FB_FLUSH_REG => self.fb_flush,
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            match offset {
                FAULT_BUFFER_GET => {
                    self.get = value & PTR_MASK;
                    if (value & GET_OVERFLOW_CLEAR) != 0 {
                        self.put &= !PUT_OVERFLOW;
                    }
                    if (value & GET_GETPTR_CORRUPTED_CLEAR) != 0 {
                        self.put &= !PUT_GETPTR_CORRUPTED;
                    }
                }
                FAULT_BUFFER_SIZE => self.size = value,
                _ => {}
            }
            Ok(())
        }
    }

    fn make_pkt(
        inst_ptr: u64,
        fault_addr: u64,
        fault_type: u8,
        raw_access: u8,
        valid: bool,
    ) -> [u32; 8] {
        let mut w = [0u32; 8];
        w[0] = (inst_ptr as u32) & !0xfff;
        w[1] = (inst_ptr >> 32) as u32;
        w[2] = (fault_addr as u32) & !0xfff;
        w[3] = (fault_addr >> 32) as u32;
        w[4] = 0x1111_2222;
        w[5] = 0x0000_0001;
        w[6] = 0; // Volta GR subcontext 0
        w[7] = u32::from(fault_type & 0x1f)
            | (1 << 7) // replayable
            | (u32::from(raw_access & 0xf) << 16)
            | (1 << 30) // replayable_en
            | (if valid { 1 << 31 } else { 0 });
        w
    }

    #[test]
    fn encode_invalidate_matches_gv100_hwref() {
        // Normal TLB flush: TRIGGER | ALL_VA | ALL_PDB | SYS_MEMBAR | ACK_GLOBALLY
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::None, true, true),
            0x8000_00c3
        );
        // REPLAY_START: 1 << 3 = 0x08
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::Start, true, true),
            0x8000_00cb
        );
        // REPLAY_START_ACK_ALL: 2 << 3 = 0x10
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::StartAckAll, true, true),
            0x8000_00d3
        );
        // REPLAY_CANCEL_GLOBAL: 4 << 3 = 0x20
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::CancelGlobal, true, true),
            0x8000_00e3
        );
        // Per-PDB REPLAY_START (ALL_PDB = false)
        assert_eq!(
            encode_mmu_invalidate(true, false, ReplayType::Start, true, true),
            0x8000_00c9
        );
    }

    #[test]
    fn enable_and_disable_program_exact_gv100_registers() {
        let mut gpu = MockGpu::new();
        let mut ring = ReplayableFaultRing::new();

        // Reject unaligned physical address or zero entries.
        assert_eq!(
            ring.enable(&mut gpu, 0x1234_5001, 128, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            ring.enable(&mut gpu, 0x1234_5000, 0, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let rb = ring
            .enable(&mut gpu, 0x0000_0001_2345_6000, 128, true)
            .unwrap();
        assert_eq!(rb, 128 | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE);
        assert!(ring.enabled);
        assert_eq!(ring.max_entries, 128);
        assert_eq!(
            gpu.writes,
            std::vec![
                (FAULT_BUFFER_SIZE, 0),
                (FAULT_BUFFER_LO, 0x2345_600d),
                (FAULT_BUFFER_HI, 0x0000_0001),
                (FAULT_BUFFER_GET, 0),
                (
                    FAULT_BUFFER_GET,
                    GET_GETPTR_CORRUPTED_CLEAR | GET_OVERFLOW_CLEAR
                ),
                (
                    FAULT_BUFFER_SIZE,
                    128 | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE
                ),
                (HUB_INTR_EN_SET, HUB_INTR_REPLAYABLE),
            ]
        );

        gpu.writes.clear();
        ring.disable(&mut gpu).unwrap();
        assert!(!ring.enabled);
        assert_eq!(
            gpu.writes,
            std::vec![
                (HUB_INTR_EN_CLEAR, HUB_INTR_REPLAYABLE),
                (FAULT_BUFFER_SIZE, 0),
            ]
        );
    }

    #[test]
    fn a_start_that_fails_turns_the_gv100_ring_off_again() {
        let mut gpu = MockGpu::new();
        gpu.fail_get_read = true;
        let mut ring = ReplayableFaultRing::new();
        let start = |ring: &mut ReplayableFaultRing, gpu: &mut MockGpu| {
            gpu.writes.clear();
            ring.enable(gpu, 0x1000, 128, true)
        };
        assert_eq!(start(&mut ring, &mut gpu), Err(INVALID_STATE));
        assert_eq!(
            gpu.writes[5..],
            [
                (
                    FAULT_BUFFER_SIZE,
                    128 | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE
                ),
                (HUB_INTR_EN_SET, HUB_INTR_REPLAYABLE),
                (HUB_INTR_EN_CLEAR, HUB_INTR_REPLAYABLE),
                (FAULT_BUFFER_SIZE, 0),
            ]
        );
        assert!(!ring.enabled && !ring.off_unconfirmed());

        // The ring stays on, a PRI error, a lost card: nothing starts it again until it is off.
        for size in [128 | SIZE_ENABLE, 0xbadf_1100, u32::MAX] {
            gpu.size_reads = Some(size);
            assert_eq!(start(&mut ring, &mut gpu), Err(INVALID_STATE));
            assert!(!ring.enabled && ring.off_unconfirmed());
            assert_eq!(start(&mut ring, &mut gpu), Err(INVALID_STATE));
            assert!(gpu.writes.is_empty());
            assert_eq!(ring.disable(&mut gpu), Err(INVALID_STATE));
            gpu.size_reads = None;
            assert_eq!(ring.disable(&mut gpu), Ok(()));
            assert!(!ring.off_unconfirmed());
        }
        gpu.fail_get_read = false;
        assert!(start(&mut ring, &mut gpu).is_ok());
    }

    #[test]
    fn ring_wraparound_valid_clear_and_coalescing() {
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x4000_0000, 4, false).unwrap();
        // Start near end of 4-entry ring so wraparound is exercised: get=3, put=2 (3 entries: 3, 0, 1)
        ring_state.cached_get = 3;
        ring_state.cached_put = 3;
        gpu.put = 2 | PUT_OVERFLOW;

        let mut buf = [[0u32; 8]; 4];
        // Slot 3: read fault on (inst=0x7_fdf0_0000, va=0x7f00_0000_1000)
        buf[3] = make_pkt(0x7_fdf0_0000, 0x7f00_0000_1000, 2, 0x0, true);
        // Slot 0: atomic strong fault on SAME (inst, va) -> should coalesce & upgrade access_type!
        buf[0] = make_pkt(0x7_fdf0_0000, 0x7f00_0000_1000, 2, 0x2, true);
        // Slot 1: write fault on DIFFERENT page va=0x7f00_0000_2000 -> distinct coalesced entry
        buf[1] = make_pkt(0x7_fdf0_0000, 0x7f00_0000_2000, 2, 0x1, true);

        assert!(ring_state.has_pending_faults(&mut gpu, &buf).unwrap());
        gpu.writes.clear();

        let mut batch = [CoalescedFault::empty(); 8];
        let summary = ring_state
            .fetch_and_coalesce(&mut gpu, &mut buf, &mut batch, 16)
            .unwrap();
        assert_eq!(summary.raw_fetched, 3);
        assert_eq!(summary.coalesced_count, 2);
        assert_eq!(ring_state.cached_get, 2);
        // All consumed entries must have VALID cleared.
        assert!(!FaultPacket::is_valid_raw(&buf[3]));
        assert!(!FaultPacket::is_valid_raw(&buf[0]));
        assert!(!FaultPacket::is_valid_raw(&buf[1]));

        // First coalesced entry upgraded from Read -> AtomicStrong with both bits in mask.
        assert_eq!(batch[0].page_va, 0x7f00_0000_1000);
        assert_eq!(batch[0].access_type, AccessType::AtomicStrong);
        assert_eq!(batch[0].num_instances, 2);
        assert_eq!(
            batch[0].access_type_mask,
            access_type_mask_bit(AccessType::Read) | access_type_mask_bit(AccessType::AtomicStrong)
        );
        assert_eq!(batch[1].page_va, 0x7f00_0000_2000);
        assert_eq!(batch[1].access_type, AccessType::Write);
        assert_eq!(batch[1].num_instances, 1);

        // Two-step GET write: index=2 first, then index=2 | CORRUPT_CLEAR | OVERFLOW_CLEAR.
        assert_eq!(
            gpu.writes,
            std::vec![
                (FAULT_BUFFER_GET, 2),
                (
                    FAULT_BUFFER_GET,
                    2 | GET_GETPTR_CORRUPTED_CLEAR | GET_OVERFLOW_CLEAR
                ),
            ]
        );
        assert_eq!(gpu.put & PUT_OVERFLOW, 0);
    }

    #[test]
    fn fault_coalescing_requires_both_keys_and_excludes_fatal_entries() {
        let mut gpu = MockGpu::new();
        let mut state = ReplayableFaultRing::new();
        state.enabled = true;
        state.max_entries = 16;
        state.cached_put = 8;
        let mut ring = [[0; 8]; 16];
        let inst = 0x100000;
        let va = 0x200000;
        ring[0] = make_pkt(inst, va, 1, 0, true);
        ring[1] = make_pkt(inst, va, 2, 0, true);
        ring[2] = make_pkt(inst + 4096, va, 2, 1, true);
        ring[3] = make_pkt(inst, va + 4096, 2, 1, true);
        ring[4] = make_pkt(inst, va, 2, 2, true);
        ring[5] = make_pkt(inst, va, 1, 0, true);
        ring[6] = make_pkt(inst + 4096, va, 2, 0, true);
        ring[7] = make_pkt(inst, va + 4096, 2, 0, true);
        let mut batch = [CoalescedFault::empty(); 8];
        let summary = state
            .fetch_and_coalesce(&mut gpu, &mut ring, &mut batch, 16)
            .unwrap();
        assert_eq!(summary.raw_fetched, 8);
        assert_eq!(summary.coalesced_count, 5);
        assert_eq!(state.cached_get, 8);
        assert_eq!(
            batch[..5]
                .iter()
                .map(|f| (f.inst_ptr, f.page_va, f.is_fatal, f.num_instances))
                .collect::<Vec<_>>(),
            std::vec![
                (inst, va, true, 1),
                (inst, va, false, 2),
                (inst + 4096, va, false, 2),
                (inst, va + 4096, false, 2),
                (inst, va, true, 1)
            ]
        );
        assert_eq!(batch[1].access_type, AccessType::AtomicStrong);
        assert!(ring[..8].iter().all(|p| !FaultPacket::is_valid_raw(p)));
    }

    #[test]
    fn service_batch_maps_page_flushes_tlb_and_issues_replay_start() {
        struct TestMapper {
            mapped_vas: Vec<u64>,
        }
        impl FaultPageMapper for TestMapper {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == 0x7f00_0001_0000 {
                    self.mapped_vas.push(fault.page_va);
                    FaultMapResult::Mapped {
                        pdb_phys: 0x0000_0001_a000_0000,
                    }
                } else {
                    FaultMapResult::Cancel
                }
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x7_fdf0_1000, 0x7f00_0001_0000, 2, 0x1, true);
        buf[1] = make_pkt(0x7_fdf0_1000, 0x7f00_0001_0000, 2, 0x1, true);
        gpu.put = 2;
        gpu.writes.clear();

        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = TestMapper {
            mapped_vas: Vec::new(),
        };
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(out.raw_fetched, 2);
        assert_eq!(out.coalesced_count, 1);
        assert_eq!(out.pages_mapped, 1);
        assert_eq!(out.cancelled, 0);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert_eq!(mapper.mapped_vas, std::vec![0x7f00_0001_0000]);

        // Verify exact PDB + REPLAY_START (0x8000_00c9 for per-PDB) + FB flush sequence.
        assert!(gpu.writes.contains(&(MMU_INVALIDATE, 0x8000_00c9)));
        assert!(gpu.writes.contains(&(FB_FLUSH_REG, 1)));
    }

    const PASCAL_GET: u32 = FaultBufferRegMap::gp100().get;
    const PASCAL_PUT: u32 = FaultBufferRegMap::gp100().put;
    const PASCAL_INFO: u32 = FaultBufferRegMap::gp100().info;

    /// A GPU whose replay (`REPLAY_START`) makes `refaults` more packets, already in the ring, visible.
    struct RefaultGpu {
        inner: MockGpu,
        refaults: u32,
        /// Added at every replay, not only the first: the accesses that wait are brought back by
        /// each replay for as long as the test keeps them waiting.
        refaults_each: u32,
        /// Wraps PUT at the ring size, so a repeated replay behaves like the hardware's ring index.
        put_mod: u32,
        /// Pascal's `INFO`, which the replay sets to `lost_on_replay`.
        info: u32,
        lost_on_replay: u32,
    }

    impl RegisterIo for RefaultGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                PASCAL_GET => Ok(self.inner.get),
                PASCAL_PUT => Ok(self.inner.put),
                PASCAL_INFO => Ok(self.info),
                _ => self.inner.read32(offset),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == MMU_INVALIDATE && value & (7 << 3) == 1 << 3 {
                let delta = core::mem::take(&mut self.refaults) + self.refaults_each;
                self.inner.put += delta;
                if self.put_mod > 0 {
                    self.inner.put %= self.put_mod;
                }
                self.info |= core::mem::take(&mut self.lost_on_replay);
            }
            match offset {
                PASCAL_GET => self.inner.get = value,
                PASCAL_INFO => self.info &= !value,
                _ => {}
            }
            self.inner.write32(offset, value)
        }
    }

    /// Maps the page `0x7000_0000`; no other page has a range.
    struct OneLivePage;

    impl FaultPageMapper for OneLivePage {
        fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
            if fault.page_va == 0x7000_0000 {
                FaultMapResult::Mapped {
                    pdb_phys: 0x1_0000_0000,
                }
            } else {
                FaultMapResult::NoRange
            }
        }
    }

    /// One pass over a ring that holds `before` when it starts and gets `after` with the first replay. A fetch takes
    /// at most `batch` distinct faults.
    fn pass_with_refaults(
        before: &[[u32; 8]],
        after: &[[u32; 8]],
        batch: usize,
    ) -> (ServiceSummary, RefaultGpu, ReplayableFaultRing) {
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: after.len() as u32,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        for (slot, pkt) in buf.iter_mut().zip(before.iter().chain(after)) {
            *slot = *pkt;
        }
        gpu.inner.put = before.len() as u32;
        gpu.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch[..batch], &mut OneLivePage)
            .unwrap();
        (out, gpu, ring_state)
    }

    const REPLAY_START_ALL: (u32, u32) = (MMU_INVALIDATE, 0x8000_00cb);
    const CANCEL_GLOBAL: (u32, u32) = (MMU_INVALIDATE, 0x8000_00e3);

    /// `tools/uvm_replayable_fault_test.c` on a Tesla V100: the kernel ends with repeats of its resolved faults still
    /// in the ring, the program frees the range, and the next pass finds no range for them. Their channel is alive and
    /// has nothing to cancel.
    #[test]
    fn a_stale_fault_of_a_freed_range_is_not_cancelled() {
        let stale = [
            make_pkt(0x3_fbfd_4000, 0x7efe_1800_0000, 2, 0, true),
            make_pkt(0x3_fbfd_4000, 0x7efe_1800_1000, 2, 0, true),
        ];
        let (out, gpu, ring_state) = pass_with_refaults(&stale, &[], 8);
        assert_eq!(out.cancelled, 0);
        assert_eq!(out.first_cancelled, None);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert!(!gpu.inner.writes.contains(&CANCEL_GLOBAL));
        let replays = gpu.inner.writes.iter().filter(|w| **w == REPLAY_START_ALL);
        assert_eq!(replays.count(), 1);
        assert_eq!(gpu.inner.get, gpu.inner.put);
        assert!(!ring_state.has_ready_cancelled());
    }

    #[test]
    fn a_fault_without_a_range_that_comes_back_is_cancelled() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let (out, gpu, _) = pass_with_refaults(&[bad], &[bad], 8);
        assert_eq!(out.raw_fetched, 2);
        assert_eq!(out.cancelled, 1);
        assert_eq!(out.first_cancelled.unwrap().page_va, 0xdead_beef_0000);
        assert_eq!(gpu.inner.get, 2);
        let mmu: Vec<_> = gpu
            .inner
            .writes
            .iter()
            .filter(|w| w.0 == MMU_INVALIDATE)
            .copied()
            .collect();
        assert_eq!(mmu, [REPLAY_START_ALL, CANCEL_GLOBAL]);
    }

    /// One channel has a real bad access, another a fatal packet. The global cancel ends both, so both need their
    /// recovery. The replay that confirms the first brings the second back too, and it is counted once.
    #[test]
    fn a_fault_without_a_range_beside_a_fatal_one_keeps_its_identity() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        for batch in [[bad, fatal], [fatal, bad]] {
            let (out, mut gpu, mut ring_state) = pass_with_refaults(&batch, &batch, 8);
            assert_eq!(out.cancelled, 2);
            let mmu: Vec<_> = gpu
                .inner
                .writes
                .iter()
                .filter(|w| w.0 == MMU_INVALIDATE)
                .copied()
                .collect();
            assert_eq!(mmu, [REPLAY_START_ALL, CANCEL_GLOBAL]);
            let next = ring_state
                .service_batch(
                    &mut gpu,
                    &mut [[0u32; 8]; 8],
                    &mut [CoalescedFault::empty(); 8],
                    &mut OneLivePage,
                )
                .unwrap();
            let mut insts = [out, next].map(|pass| pass.first_cancelled.unwrap().inst_ptr);
            insts.sort_unstable();
            assert_eq!(insts, [0x3_fbfd_4000, 0x3_fbfd_8000]);
            assert!(!ring_state.has_ready_cancelled());
        }
    }

    /// The fatal fault is cancelled whether or not it comes back; the stale one beside it is not.
    #[test]
    fn a_stale_fault_beside_a_fatal_one_is_not_cancelled() {
        let stale = make_pkt(0x3_fbfd_4000, 0x7efe_1800_0000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        for after in [&[][..], &[fatal][..]] {
            let (out, gpu, ring_state) = pass_with_refaults(&[stale, fatal], after, 8);
            assert_eq!(out.cancelled, 1);
            assert_eq!(out.first_cancelled.unwrap().inst_ptr, 0x3_fbfd_8000);
            assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
            assert!(!ring_state.has_ready_cancelled());
        }
    }

    /// The fetch that confirms takes no more faults than the queue has slots left after the fatal one, so none that it
    /// takes loses its place. The fault it confirms while `other` is still unread is carried, but the global cancel
    /// the fatal fault owes ends its access, so the carry is drained into the recovery queue before the cancel goes
    /// out: the carried identity reaches RC recovery with everything else the cancel delivers.
    #[test]
    fn the_confirming_fetch_leaves_the_slot_of_the_fatal_fault_alone() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let other = make_pkt(0x3_fbfd_c000, 0xdead_beef_1000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 2,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for slot in 0..MAX_QUEUED_CANCELLED_FAULTS as u64 - 2 {
            let mut waiting = CoalescedFault::empty();
            waiting.inst_ptr = 0x1000 * (slot + 1);
            assert!(ring_state.enqueue_cancelled(&waiting));
        }
        let mut buf = [[0u32; 8]; 8];
        buf[..4].copy_from_slice(&[fatal, bad, bad, other]);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        // The unread `other` is left for the replay, so the confirming fetch reads only the one slot the
        // fatal fault left free. The carried `bad` is drained into the queue before the global cancel the
        // fatal fault owes ends its access, so the cancel delivers the whole queue and `bad` reaches recovery.
        assert_eq!(out.cancelled, MAX_QUEUED_CANCELLED_FAULTS as u32);
        assert_eq!(gpu.inner.get, 3);
        assert_eq!(ring_state.free_cancel_slots(), 0);
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_8000));
    }

    /// The global cancel a fatal fault owes must not orphan a carried identity (CodeRabbit comment
    /// 5100390453). The confirming refetch confirms two range-less accesses but leaves a packet
    /// unread, so both are carried and the drain hold-back is not yet satisfied. The fatal fault in
    /// the batch still owes `REPLAY_CANCEL_GLOBAL`, which names no fault and ends every waiting
    /// access, the carried ones included: the carry is drained into the recovery queue before the
    /// cancel goes out, so both identities reach RC recovery. (The unread packet's own access is the
    /// bounded loss of a waiting set the refetch could not reach; it stays in the ring for the next
    /// pass.)
    #[test]
    fn a_fatal_fault_does_not_orphan_carried_identities() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let more = make_pkt(0x3_fbfd_c000, 0xdead_beef_1000, 2, 0, true);
        let unread = make_pkt(0x3_fbfd_d000, 0xdead_beef_2000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 3,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        // The first fetch reads `bad` and the fatal fault; the confirming fetch, capped at two by the
        // batch, reads `bad` and `more` again and leaves `unread` in the ring, so both are carried.
        let mut buf = [[0u32; 8]; 8];
        buf[..5].copy_from_slice(&[bad, fatal, bad, more, unread]);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 2];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        // The global cancel the fatal fault owes ends the carried accesses, so both carried
        // identities are in the recovery queue when it goes out, next to the fatal fault's. The
        // count is the whole queue the cancel delivers.
        assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_c000));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_8000));
        assert_eq!(out.cancelled, 3);
    }

    /// The fatal packet a bounded confirming refetch left unread must survive the drain (CodeRabbit
    /// comment 5115041707): the carry holds 15 confirmed `NoRange` identities, and the confirming
    /// batch confirms one of them again — nothing new to carry — while the GPU's replay has made a
    /// fatal packet visible that the drain's bounded refetch leaves unread. `carry_unread_refaults`
    /// consumes that packet — its `VALID` cleared, GET advanced — so a fatal dropped here is lost
    /// on this pass and the next. It must go through the normal fatal queueing and counting path,
    /// and never through the carry: the carry's re-check asks the mapper, and a fatal fault must
    /// not go through the mapper.
    #[test]
    fn a_fatal_packet_the_unread_refault_drain_consumes_reaches_recovery() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let mapped = make_pkt(0x3_fbfd_c000, 0x7000_0000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        // The 15 confirmed `NoRange` identities the carry holds when the drain fires, `bad`'s
        // among them: the confirming batch confirms `bad` again, and the carry grows nothing.
        let mut carried: Vec<(u64, u64)> = std::vec![(0x3_fbfd_4000, 0xdead_beef_0000)];
        carried.extend((0..14_u32).map(|i| {
            (
                0x4000 + u64::from(i) * 0x1000,
                0x7f10_0000_0000 + u64::from(i) * 0x1000,
            )
        }));
        // Records every identity the mapper sees, so a fatal packet sent through the mapper — the
        // carry's re-check or the batch's map — is caught. Maps the one live page.
        struct ProbeMapper {
            probed: Vec<(u64, u64)>,
        }
        impl FaultPageMapper for ProbeMapper {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                self.probed.push((fault.inst_ptr, fault.page_va));
                if fault.page_va == 0x7000_0000 {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x1_0000_0000,
                    }
                } else {
                    FaultMapResult::NoRange
                }
            }
        }
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            // Every replay makes three more slots visible: the confirming replay uncovers the
            // carried identity and the mapped page again, and the fatal packet beside them.
            refaults: 0,
            refaults_each: 3,
            put_mod: 8,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for &(inst, va) in &carried {
            let mut fault = CoalescedFault::empty();
            fault.inst_ptr = inst;
            fault.page_va = va;
            assert!(ring_state.carry_cancelled(&fault));
        }
        assert_eq!(usize::from(ring_state.carried_len), 15);
        // The first fetch reads the carried `NoRange` identity and the mapped page at slots 0-1;
        // the confirming fetch confirms `bad` again — the carry grew nothing — and maps the page
        // beside it, leaving the fatal packet at slot 4 unread for the drain.
        let mut buf = [[0u32; 8]; 8];
        buf[..5].copy_from_slice(&[bad, mapped, bad, mapped, fatal]);
        gpu.inner.put = 2;
        gpu.inner.writes.clear();
        // Capacity two: the confirming fetch reads two packets, and the drain's refetch, bounded
        // by the carry's one free slot, reads one.
        let mut scratch = [CoalescedFault::empty(); 2];
        let mut mapper = ProbeMapper { probed: Vec::new() };
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        // (a) The global cancel still completes: the drain's cancel goes out with the carry's
        // identities queued.
        assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
        // (b) The fatal identity reaches recovery through the fatal path: it is in the recovery
        // queue when the cancel goes out, and RC recovery takes it.
        assert!(
            ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_8000),
            "the fatal identity never reached the recovery queue"
        );
        let mut recovered: Vec<(u64, u64)> = Vec::new();
        while let Some(summary) = ring_state.take_ready_cancelled(true) {
            let fault = summary.first_cancelled.unwrap();
            recovered.push((fault.inst_ptr, fault.page_va));
        }
        assert!(
            recovered.contains(&(0x3_fbfd_8000, 0x7f00_0000_0000)),
            "the fatal identity never reached RC recovery: {recovered:?}"
        );
        // (c) The fatal identity is not carried through the carry/recheck path: the mapper
        // re-checked the 15 carried identities and never saw the fatal one.
        assert!(
            !mapper.probed.contains(&(0x3_fbfd_8000, 0x7f00_0000_0000)),
            "the fatal packet went through the mapper re-check"
        );
        for &(inst, va) in &carried {
            assert!(
                mapper.probed.contains(&(inst, va)),
                "the carry's re-check never saw the carried identity ({inst:#x}, {va:#x})"
            );
        }
        // The count is the whole queue the cancel delivers: the fatal one plus the 15 carried.
        assert_eq!(out.cancelled, 16);
    }

    /// A refault of a mapped page that the drain's unread read meets must not take the carry's last
    /// slot (CodeRabbit comment 5118333709). The carry holds 15 confirmed `NoRange` identities and
    /// the recovery queue is empty. The confirming fetch confirms `bad` again, so the drain fires;
    /// the ring still holds a repeat of the mapped page and then a 16th range-less access. The
    /// mapped repeat owes the replay and is not carried, so the read goes on to the 16th, and all 16
    /// identities are queued when the first cancel goes out.
    #[test]
    fn a_mapped_refault_does_not_take_the_last_carry_slot() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let mapped = make_pkt(0x3_fbfd_c000, 0x7000_0000, 2, 0, true);
        let sixteenth = make_pkt(0x3_fbfe_0000, 0x7f20_0000_0000, 2, 0, true);
        let mut carried: Vec<(u64, u64)> = std::vec![(0x3_fbfd_4000, 0xdead_beef_0000)];
        carried.extend((0..14_u32).map(|i| {
            (
                0x4000 + u64::from(i) * 0x1000,
                0x7f10_0000_0000 + u64::from(i) * 0x1000,
            )
        }));
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            // The confirming replay uncovers `bad`, the mapped page, its repeat and the 16th access.
            refaults: 0,
            refaults_each: 4,
            put_mod: 8,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for &(inst, va) in &carried {
            let mut fault = CoalescedFault::empty();
            fault.inst_ptr = inst;
            fault.page_va = va;
            assert!(ring_state.carry_cancelled(&fault));
        }
        let mut buf = [[0u32; 8]; 8];
        buf[..6].copy_from_slice(&[bad, mapped, bad, mapped, mapped, sixteenth]);
        gpu.inner.put = 2;
        gpu.inner.writes.clear();
        // Capacity two: the confirming fetch reads slots 2-3; the drain's read, bounded by the
        // carry's one free slot, reads one packet at a time.
        let mut scratch = [CoalescedFault::empty(); 2];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert_eq!(
            gpu.inner
                .writes
                .iter()
                .filter(|&&w| w == CANCEL_GLOBAL)
                .count(),
            1
        );
        // The mapped page's replay precedes the cancel.
        let cancel_at = gpu
            .inner
            .writes
            .iter()
            .position(|&w| w == CANCEL_GLOBAL)
            .unwrap();
        let last_replay = gpu
            .inner
            .writes
            .iter()
            .rposition(|&w| w == REPLAY_START_ALL)
            .unwrap();
        assert!(last_replay < cancel_at);
        let mut recovered: Vec<(u64, u64)> = Vec::new();
        while let Some(summary) = ring_state.take_ready_cancelled(true) {
            let fault = summary.first_cancelled.unwrap();
            recovered.push((fault.inst_ptr, fault.page_va));
        }
        assert_eq!(recovered.len(), 16, "{recovered:?}");
        assert!(
            recovered.contains(&(0x3_fbfe_0000, 0x7f20_0000_0000)),
            "the 16th range-less access was ended without its identity: {recovered:?}"
        );
        for &(inst, va) in &carried {
            assert!(recovered.contains(&(inst, va)));
        }
        assert!(!recovered.contains(&(0x3_fbfd_c000, 0x7000_0000)));
        assert_eq!(out.cancelled, 16);
    }

    /// A carried identity the drain releases stays carried until its replay goes out (CodeRabbit
    /// comment 5118333705). A retained cancel drains the carry; A's page maps, so A is released,
    /// but the replay times out. The range then closes while A still waits. The retry re-checks A,
    /// finds no range and queues it before the retained cancel ends its access.
    #[test]
    fn a_released_identity_survives_a_replay_timeout() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        struct Pages {
            mapped: bool,
        }
        impl FaultPageMapper for Pages {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if self.mapped && fault.page_va == A_VA {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x1_0000_0000,
                    }
                } else {
                    FaultMapResult::NoRange
                }
            }
        }
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = A_INST;
        a.page_va = A_VA;
        assert!(ring_state.carry_cancelled(&a));
        ring_state.pending_cancel_global = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = Pages { mapped: true };
        gpu.inv_status = 0x0000_8000; // FIFO stalled: the replay times out
        assert!(ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false
            )
            .is_err());
        assert_eq!(
            ring_state.released_len, 1,
            "the released identity was dropped before its replay was acknowledged"
        );
        assert!(ring_state.pending_replay_start);
        assert!(ring_state.pending_cancel_global);
        assert!(!gpu.writes.contains(&CANCEL_GLOBAL));

        // The range closes; the retry re-checks A and queues it before the cancel.
        mapper.mapped = false;
        gpu.inv_status = 0x0020_8001;
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert!(gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(
            ring_state.has_cancelled(&|inst| inst == A_INST),
            "the retained cancel ended A without its identity"
        );
        assert_eq!(ring_state.carried_len, 0);
    }

    /// A replay the hand-over issues drops the carry (CodeRabbit comment 5117680477): there is no
    /// mapper to re-check it, and the replay can resolve a carried access whose page mapped outside
    /// the ring. If the take is refused, a later pass's cancel must not queue that access after its
    /// range was freed.
    #[test]
    fn a_hand_over_replay_drops_the_carry() {
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = 0x3_fbfd_4000;
        a.page_va = 0xa000_0000;
        assert!(ring_state.carry_cancelled(&a));
        ring_state.drain_stalled = true;
        ring_state.pending_replay_start = true;
        ring_state.record_pending_replay_pdb(None, true);
        ring_state.hand_over(&mut gpu).unwrap();
        assert!(gpu.writes.contains(&REPLAY_START_ALL));
        assert_eq!(ring_state.carried_len, 0);
        assert!(!ring_state.drain_stalled);

        // The take was refused; A's range is freed and a fatal fault owes a global cancel.
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x7_fdf0_1000, 0xdead_beef_0000, 3, 0, true);
        gpu.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert_eq!(out.cancelled, 1);
        assert!(gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(!ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
    }

    /// Maps [`TogglePage::va`] while `mapped` is set; no other page has a range.
    struct TogglePage {
        va: u64,
        mapped: bool,
    }

    impl FaultPageMapper for TogglePage {
        fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
            if self.mapped && fault.page_va == self.va {
                FaultMapResult::Mapped {
                    pdb_phys: 0x1_0000_0000,
                }
            } else {
                FaultMapResult::NoRange
            }
        }
    }

    /// A carried identity that the batch maps again is kept until its replay is acknowledged
    /// (CodeRabbit comment 5118814526). The batch maps carried A and holds a fatal fault, so it owes
    /// a replay and a global cancel; the replay times out. A's range closes while A still waits. The
    /// retry re-checks A, finds no range and queues it before the retained cancel ends its access.
    #[test]
    fn a_carried_identity_the_batch_maps_survives_a_replay_timeout() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = A_INST;
        a.page_va = A_VA;
        assert!(ring_state.carry_cancelled(&a));
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(A_INST, A_VA, 2, 0, true);
        buf[1] = make_pkt(0x7_fdf0_1000, 0xdead_beef_0000, 3, 0, true);
        gpu.put = 2;
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = TogglePage {
            va: A_VA,
            mapped: true,
        };
        gpu.inv_status = 0x0000_8000; // FIFO stalled: the replay times out
        assert!(ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false
            )
            .is_err());
        assert_eq!(ring_state.carried_len, 0);
        assert_eq!(ring_state.released_len, 1);
        assert!(ring_state.pending_replay_start);
        assert!(ring_state.pending_cancel_global);

        mapper.mapped = false;
        gpu.inv_status = 0x0020_8001;
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert!(gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(
            ring_state.has_cancelled(&|inst| inst == A_INST),
            "the retained cancel ended A without its identity"
        );
        assert_eq!(ring_state.released_len, 0);
    }

    /// A replay the MMU acknowledged has taken effect even when the FB flush after it fails
    /// (CodeRabbit comment 5118814533). The identity it resolved is dropped at the acknowledgement;
    /// the replay stays owed. A's range is then freed and a fatal fault owes a global cancel: A must
    /// not reach the recovery queue.
    #[test]
    fn an_acknowledged_replay_whose_flush_fails_releases_the_identity() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = A_INST;
        a.page_va = A_VA;
        assert!(ring_state.carry_cancelled(&a));
        ring_state.pending_replay_start = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = TogglePage {
            va: A_VA,
            mapped: true,
        };
        gpu.fb_flush = 1; // acknowledged, then the flush never drains
        assert!(ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false
            )
            .is_err());
        assert!(gpu.writes.contains(&REPLAY_START_ALL));
        assert!(
            ring_state.pending_replay_start,
            "the flush failed: the replay stays owed"
        );
        assert_eq!(ring_state.carried_len, 0);
        assert_eq!(ring_state.released_len, 0);

        mapper.mapped = false;
        gpu.fb_flush = 0;
        buf[0] = make_pkt(0x7_fdf0_1000, 0xdead_beef_0000, 3, 0, true);
        gpu.put = 1;
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert!(gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x7_fdf0_1000));
        assert!(!ring_state.has_cancelled(&|inst| inst == A_INST));
    }

    /// The hand-over drops the carry once the MMU acknowledged its replay, even when the FB flush
    /// after it fails and the take is refused (CodeRabbit comment 5117680477).
    #[test]
    fn a_hand_over_replay_whose_flush_fails_drops_the_carry() {
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = 0x3_fbfd_4000;
        a.page_va = 0xa000_0000;
        assert!(ring_state.carry_cancelled(&a));
        ring_state.pending_replay_start = true;
        ring_state.record_pending_replay_pdb(None, true);
        gpu.fb_flush = 1;
        assert!(ring_state.hand_over(&mut gpu).is_err());
        assert!(gpu.writes.contains(&REPLAY_START_ALL));
        assert!(ring_state.pending_replay_start);
        assert_eq!(ring_state.carried_len, 0);

        // The take was refused; A's range is freed and a fatal fault owes a global cancel.
        gpu.fb_flush = 0;
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x7_fdf0_1000, 0xdead_beef_0000, 3, 0, true);
        gpu.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert!(gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(!ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
    }

    /// The released set is bounded (CodeRabbit comments 5118333709, 5119399074). With its 16 slots
    /// full, the unread drain issues the replay those identities owe, which empties the set, and
    /// reads on: it neither drops the 17th mapped access nor leaves it unread for the cancel. Its
    /// packet from before the replay carries no identity to keep; the access faults again after the
    /// replay and that refault is kept (CodeRabbit comment 5120031477).
    #[test]
    fn a_full_released_set_replays_and_reads_the_seventeenth_refault() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 1,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for i in 0..MAX_QUEUED_CANCELLED_FAULTS as u64 {
            let mut held = CoalescedFault::empty();
            held.inst_ptr = 0x1_0000 + i * 0x1000;
            held.page_va = 0x7f30_0000_0000 + i * 0x1000;
            assert!(ring_state.hold_released(&held));
        }
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(A_INST, A_VA, 2, 0, true);
        // A's refault after the replay.
        buf[1] = make_pkt(A_INST, A_VA, 2, 0, true);
        gpu.inner.put = 1;
        gpu.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = TogglePage {
            va: A_VA,
            mapped: true,
        };
        let mut cancelled = 0;
        let mut first = None;
        let (raw, _, _) = ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                &mut cancelled,
                &mut first,
            )
            .unwrap();
        assert!(
            gpu.inner.writes.contains(&REPLAY_START_ALL),
            "the full set's replay did not go out"
        );
        assert_eq!(raw, 2, "the 17th access's refault was left unread");
        assert_eq!(gpu.inner.get, 2);
        assert_eq!(ring_state.released_len, 1);
        assert_eq!(
            (
                ring_state.released[0].inst_ptr,
                ring_state.released[0].page_va
            ),
            (A_INST, A_VA)
        );
    }

    /// [`RefaultGpu`] whose GET write of slot `stuck_at` fails over BAR0 `failures` times, so the GET stays owed
    /// (`pending_get_sync`) and the hardware GET stays behind `cached_get`.
    struct StuckGetGpu {
        inner: RefaultGpu,
        stuck_at: u32,
        failures: u32,
    }
    impl StuckGetGpu {
        fn new(refaults: u32, stuck_at: u32, failures: u32) -> Self {
            Self {
                inner: RefaultGpu {
                    inner: MockGpu::new(),
                    refaults,
                    refaults_each: 0,
                    put_mod: 0,
                    info: 0,
                    lost_on_replay: 0,
                },
                stuck_at,
                failures,
            }
        }
    }
    impl RegisterIo for StuckGetGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == FAULT_BUFFER_GET
                && (value & PTR_MASK) == self.stuck_at
                && self.failures > 0
            {
                self.failures -= 1;
                return Err(NvStatus(0x65));
            }
            self.inner.write32(offset, value)
        }
    }

    /// Fills the released set but one slot, so the next mapped refault the drain reads fills it.
    fn released_all_but_one(ring_state: &mut ReplayableFaultRing) {
        for i in 0..MAX_QUEUED_CANCELLED_FAULTS as u64 - 1 {
            let mut held = CoalescedFault::empty();
            held.inst_ptr = 0x1_0000 + i * 0x1000;
            held.page_va = 0x7f30_0000_0000 + i * 0x1000;
            assert!(ring_state.hold_released(&held));
        }
    }

    /// The packets from before the drain's replay are counted from where the fetch reads, not from
    /// the hardware GET (CodeRabbit comment 5120223403). The GET write after A's refault fails and
    /// stays owed, so the hardware GET is one slot behind `cached_get` when the full released set's
    /// replay goes out. C, written before that replay, is still unread, so the replay is owed
    /// (randomchaos7800-hub, review 6587999850: the test must not rely on the hardware GET differing from
    /// PUT). B faults after that replay; counted from the hardware GET, B would pass for a packet from
    /// before it and its identity would not be kept. Its replay then times out and its range closes,
    /// and the retry's drain must queue it.
    #[test]
    fn a_deferred_get_write_does_not_count_a_later_refault_as_before_the_replay() {
        const INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        const B_VA: u64 = 0x7000_1000;
        const C_VA: u64 = 0x7000_2000;
        struct Ranges {
            open: bool,
        }
        impl FaultPageMapper for Ranges {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if self.open && [A_VA, B_VA, C_VA].contains(&fault.page_va) {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x1_0000_0000,
                    }
                } else {
                    FaultMapResult::NoRange
                }
            }
        }
        let mut gpu = StuckGetGpu::new(1, 1, u32::MAX);
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        released_all_but_one(&mut ring_state);
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(INST, A_VA, 2, 0, true);
        // C's refault, written before the full set's replay and unread when it goes out.
        buf[1] = make_pkt(INST, C_VA, 2, 0, true);
        // B's refault, written after the full set's replay.
        buf[2] = make_pkt(INST, B_VA, 2, 0, true);
        gpu.inner.inner.put = 2;
        gpu.inner.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = Ranges { open: true };
        let (mut cancelled, mut first) = (0, None);
        let (raw, _, _) = ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                &mut cancelled,
                &mut first,
            )
            .unwrap();
        assert_eq!(raw, 3, "A, C and B are all read");
        assert!(gpu.inner.inner.writes.contains(&REPLAY_START_ALL));
        let kept: Vec<u64> = ring_state.released[..usize::from(ring_state.released_len)]
            .iter()
            .map(|slot| slot.page_va)
            .collect();
        assert_eq!(
            kept,
            [B_VA],
            "B's refault was counted as from before the replay, or C's as after it"
        );

        // B's replay times out and its range closes; the retry's drain queues B.
        mapper.open = false;
        ring_state.drain_carried_to_queue(&mut mapper);
        let mut b = CoalescedFault::empty();
        b.inst_ptr = INST;
        b.page_va = B_VA;
        assert!(ring_state.contains_cancelled(&b, usize::from(ring_state.cancelled_len)));
    }

    /// An owed GET write does not make an empty ring look unread (randomchaos7800-hub, review 6587999850). A's refault
    /// fills the released set and its GET write fails, so the hardware GET is behind PUT while `cached_get` equals it:
    /// every packet is read. Comparing PUT with the hardware GET would issue the full set's replay for a ring that holds
    /// nothing; the released identities keep their owed replay for the caller instead.
    #[test]
    fn a_deferred_get_write_issues_no_drain_replay_for_an_empty_ring() {
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = StuckGetGpu::new(0, 1, u32::MAX);
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        released_all_but_one(&mut ring_state);
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x3_fbfd_4000, A_VA, 2, 0, true);
        gpu.inner.inner.put = 1;
        gpu.inner.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let (mut cancelled, mut first) = (0, None);
        let (raw, _, _) = ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                &mut cancelled,
                &mut first,
            )
            .unwrap();
        assert_eq!(raw, 1);
        assert!(ring_state.pending_get_sync);
        assert_eq!((gpu.inner.inner.get, ring_state.cached_get), (0, 1));
        assert!(
            !gpu.inner.inner.writes.contains(&REPLAY_START_ALL),
            "a replay went out for a ring with nothing unread"
        );
        assert_eq!(
            usize::from(ring_state.released_len),
            MAX_QUEUED_CANCELLED_FAULTS
        );
        assert!(ring_state.pending_replay_start);
    }

    /// An owed GET write does not hide packets when PUT wraps to the hardware GET (randomchaos7800-hub, review
    /// 6587999850). A's refault is read and its GET write fails, so the hardware GET stays at 0; then PUT wraps to 0 with
    /// seven range-less refaults unread from `cached_get` on. Comparing PUT with the hardware GET would see an empty ring
    /// and let the drain's cancel end those accesses without their identities; read from `cached_get`, they are carried.
    /// A defensive guard rather than a traced case: the GPU treats `PUT + 1 == GET` as full, so it stops one packet short
    /// of this wrap; the mock writes it to pin the comparison.
    #[test]
    fn a_deferred_get_write_reads_the_refaults_a_wrapped_put_left_unread() {
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = StuckGetGpu::new(0, 1, u32::MAX);
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        released_all_but_one(&mut ring_state);
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x3_fbfd_4000, A_VA, 2, 0, true);
        gpu.inner.inner.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        let (mut cancelled, mut first) = (0, None);
        ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                &mut cancelled,
                &mut first,
            )
            .unwrap();
        assert_eq!((gpu.inner.inner.get, ring_state.cached_get), (0, 1));
        // The GPU writes slots 1..7 and PUT wraps to the hardware GET.
        for slot in 1..8u64 {
            buf[slot as usize] =
                make_pkt(0x3_fbfd_4000, 0xdead_0000_0000 + slot * 0x1000, 2, 0, true);
        }
        gpu.inner.inner.put = 0;
        let (raw, _, _) = ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                &mut cancelled,
                &mut first,
            )
            .unwrap();
        assert_eq!(raw, 7, "the refaults past the wrapped PUT were left unread");
        assert_eq!(ring_state.carried_len, 7);
        assert_eq!(ring_state.cached_get, 0);
    }

    /// A confirming pass reads "unread" from `cached_get`, not the hardware GET (randomchaos7800-hub, review
    /// 6587999850). The confirming refetch reads the range-less refault and its GET write fails once, so the hardware
    /// GET is behind PUT with nothing left to read. Compared with the hardware GET the ring would look unread and the
    /// confirmed identity would be carried and its cancel deferred; read from `cached_get` it is cancelled and queued.
    #[test]
    fn a_deferred_get_write_does_not_defer_a_confirmed_cancel() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        // The replay of `flush_and_refetch` brings the fault back in slot 1; the GET write of slot 2 fails once.
        let mut gpu = StuckGetGpu::new(1, 2, 1);
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        buf[0] = bad;
        buf[1] = bad;
        gpu.inner.inner.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert_eq!(
            out.cancelled, 1,
            "the confirmed fault was carried as if the ring held unread packets"
        );
        assert_eq!(ring_state.carried_len, 0);
        assert_eq!(ring_state.cancelled_len, 1);
        assert!(gpu.inner.inner.writes.contains(&CANCEL_GLOBAL));
    }

    /// The sequence of CodeRabbit comment 5118333709's last reply: the released set is full and
    /// the 17th mapped refault is unread when the drain's replay times out. The drain returns the
    /// error with the 16 identities kept and the refault left in the ring, and the caller keeps
    /// the cancel owed. The refault's range closes. The retry fetches it, confirms it (the replay
    /// brings the waiting access back) and queues its identity before the retained global cancel.
    #[test]
    fn a_replay_timeout_in_the_unread_drain_keeps_the_seventeenth_refault_for_recovery() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for i in 0..MAX_QUEUED_CANCELLED_FAULTS as u64 {
            let mut held = CoalescedFault::empty();
            held.inst_ptr = 0x1_0000 + i * 0x1000;
            held.page_va = 0x7f30_0000_0000 + i * 0x1000;
            assert!(ring_state.hold_released(&held));
        }
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(A_INST, A_VA, 2, 0, true);
        // The packet the access writes when the retry's replay brings it back.
        buf[1] = make_pkt(A_INST, A_VA, 2, 0, true);
        gpu.inner.put = 1;
        gpu.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = TogglePage {
            va: A_VA,
            mapped: true,
        };
        gpu.inner.inv_status = 0x0000_8000; // FIFO stalled: the replay times out
        let (mut cancelled, mut first) = (0, None);
        assert!(ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                &mut cancelled,
                &mut first,
            )
            .is_err());
        assert_eq!(gpu.inner.get, 0, "the drain consumed the 17th refault");
        assert_eq!(
            usize::from(ring_state.released_len),
            MAX_QUEUED_CANCELLED_FAULTS
        );
        assert!(ring_state.pending_replay_start);
        // What the drain's caller records on the error (pinned by
        // `a_drain_a_fetch_interrupts_still_owes_its_cancel_on_the_next_pass`).
        ring_state.pending_cancel_global = true;

        // The range closes; the retry's replay brings the access back once.
        mapper.mapped = false;
        gpu.inner.inv_status = 0x0020_8001;
        gpu.refaults = 1;
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        let replay = gpu
            .inner
            .writes
            .iter()
            .position(|w| *w == REPLAY_START_ALL)
            .expect("the owed replay did not go out");
        let cancel = gpu
            .inner
            .writes
            .iter()
            .position(|w| *w == CANCEL_GLOBAL)
            .expect("the retained cancel did not go out");
        assert!(replay < cancel);
        assert!(
            ring_state.has_cancelled(&|inst| inst == A_INST),
            "the retained cancel ended the 17th access without its identity"
        );
        assert!(!ring_state.pending_cancel_global);
    }

    /// A cursor read that fails in the unread drain returns its error (randomchaos7800-hub, PR
    /// comment 8291979215). Read as "nothing unread", it let the drain's global cancel go out while
    /// the ring could still hold a range-less refault, whose access the cancel would end without
    /// its identity queued.
    #[test]
    fn a_cursor_read_error_in_the_unread_drain_is_returned() {
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x3_fbfd_4000, 0xa000_0000, 2, 0, true);
        gpu.put = 1;
        gpu.fail_get_read = true;
        let mut scratch = [CoalescedFault::empty(); 8];
        let (mut cancelled, mut first) = (0, None);
        assert_eq!(
            ring_state.carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                &mut cancelled,
                &mut first,
            ),
            Err(INVALID_STATE)
        );
        assert_eq!(ring_state.carried_len, 0);
    }

    /// Packets written before the drain's own replay carry no identity to keep once the MMU
    /// acknowledged it (CodeRabbit comments 5119903558, 5120031477). The mapper answers `Mapped`
    /// for every page with a range, as the production `ManagedFaultMapper` does. M's packet is a
    /// stale duplicate of an access the replay resolved. N's page is mapped only now, after another
    /// page was mapped in the same drain; its access waited at the replay and faults again after
    /// it (N'). Only N is kept, through its later packet, and after the ranges close the drain
    /// queues N and not M.
    #[test]
    fn a_packet_from_before_the_drains_replay_is_not_kept_for_recovery() {
        const INST: u64 = 0x3_fbfd_4000;
        const M_VA: u64 = 0x7000_0000;
        const N_VA: u64 = 0x7000_1000;
        struct Ranges {
            open: bool,
        }
        impl FaultPageMapper for Ranges {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if self.open && (fault.page_va == M_VA || fault.page_va == N_VA) {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x1_0000_0000,
                    }
                } else {
                    FaultMapResult::NoRange
                }
            }
        }
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 1,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for i in 0..MAX_QUEUED_CANCELLED_FAULTS as u64 {
            let mut held = CoalescedFault::empty();
            held.inst_ptr = 0x1_0000 + i * 0x1000;
            held.page_va = 0x7f30_0000_0000 + i * 0x1000;
            assert!(ring_state.hold_released(&held));
        }
        let mut buf = [[0u32; 8]; 8];
        // Written before the drain's replay: M's stale duplicate and N's first packet.
        buf[0] = make_pkt(INST, M_VA, 2, 0, true);
        buf[1] = make_pkt(INST, N_VA, 2, 0, true);
        // N', written after it.
        buf[2] = make_pkt(INST, N_VA, 2, 0, true);
        gpu.inner.put = 2;
        gpu.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = Ranges { open: true };
        let (mut cancelled, mut first) = (0, None);
        let (raw, _, _) = ring_state
            .carry_unread_refaults(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                &mut cancelled,
                &mut first,
            )
            .unwrap();
        assert_eq!(raw, 3);
        assert!(gpu.inner.writes.contains(&REPLAY_START_ALL));
        let kept: Vec<u64> = ring_state.released[..usize::from(ring_state.released_len)]
            .iter()
            .map(|slot| slot.page_va)
            .collect();
        assert_eq!(kept, [N_VA], "only the live refault is kept");
        assert_eq!(ring_state.carried_len, 0);
        assert!(
            ring_state.pending_replay_start,
            "N's new mapping owes a replay"
        );

        // The replay N owes times out, and the ranges close; the retry's drain queues N only.
        mapper.open = false;
        ring_state.drain_carried_to_queue(&mut mapper);
        let mut m = CoalescedFault::empty();
        m.inst_ptr = INST;
        m.page_va = M_VA;
        assert!(
            !ring_state.contains_cancelled(&m, usize::from(ring_state.cancelled_len)),
            "an access the acknowledged replay resolved reached recovery"
        );
        m.page_va = N_VA;
        assert!(ring_state.contains_cancelled(&m, usize::from(ring_state.cancelled_len)));
        assert_eq!(ring_state.cancelled_len, 1);
    }

    /// A carried identity found mapped while the released set is full stays carried, marked; the
    /// MMU's acknowledgement of the next replay drops it (CodeRabbit comment 5119399070), so a
    /// later drain does not queue its completed access after its range closes. An identity that
    /// refaults without a range loses the mark.
    #[test]
    fn an_acknowledged_replay_drops_a_carried_identity_found_mapped() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0x7000_0000;
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for i in 0..MAX_QUEUED_CANCELLED_FAULTS as u64 {
            let mut held = CoalescedFault::empty();
            held.inst_ptr = 0x1_0000 + i * 0x1000;
            held.page_va = 0x7f30_0000_0000 + i * 0x1000;
            assert!(ring_state.hold_released(&held));
        }
        let mut a = CoalescedFault::empty();
        a.inst_ptr = A_INST;
        a.page_va = A_VA;
        assert!(ring_state.carry_cancelled(&a));
        let mut mapper = TogglePage {
            va: A_VA,
            mapped: true,
        };
        ring_state.release_mapped_carried(&mut mapper);
        assert_eq!(ring_state.carried_len, 1);
        assert!(ring_state.carried_mapped[0]);
        // A refault without a range clears the mark; a re-check that maps sets it again.
        assert!(!ring_state.carry_cancelled(&a));
        assert!(!ring_state.carried_mapped[0]);
        ring_state.release_mapped_carried(&mut mapper);
        assert!(ring_state.carried_mapped[0]);

        assert_eq!(
            ring_state.issue_pending_replay(&mut gpu),
            Ok(ReplayType::Start)
        );
        assert_eq!(ring_state.carried_len, 0);
        assert_eq!(ring_state.released_len, 0);

        // The range closes; a retained cancel's drain finds nothing of A to queue.
        mapper.mapped = false;
        ring_state.drain_carried_to_queue(&mut mapper);
        assert!(!ring_state.contains_cancelled(&a, usize::from(ring_state.cancelled_len)));
    }

    /// A drain whose only failure is the GET sync after its refetch finishes on the success path (the companion of
    /// [`a_drain_a_fetch_interrupts_still_owes_its_cancel_on_the_next_pass`], whose cursor read fails too). The fetch
    /// defers the failed GET write (`pending_get_sync`); the cancel goes out with the carried identities and the fatal
    /// one queued, and the owed GET write is retried before the pass returns. It pins that path, not the `cached_get`
    /// comparison: the hardware GET comparison would also pass here, its extra fetch reading and writing nothing.
    #[test]
    fn a_drain_whose_get_sync_fails_once_still_cancels_and_syncs_get() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let mapped = make_pkt(0x3_fbfd_c000, 0x7000_0000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        let mut gpu = StuckGetGpu::new(0, 5, 1);
        // The replay uncovers the carried identity, the mapped page and the fatal packet.
        gpu.inner.refaults_each = 3;
        gpu.inner.put_mod = 8;
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut fault = CoalescedFault::empty();
        fault.inst_ptr = 0x3_fbfd_4000;
        fault.page_va = 0xdead_beef_0000;
        assert!(ring_state.carry_cancelled(&fault));
        for i in 0..14_u64 {
            fault.inst_ptr = 0x4000 + i * 0x1000;
            fault.page_va = 0x7f10_0000_0000 + i * 0x1000;
            assert!(ring_state.carry_cancelled(&fault));
        }
        let mut buf = [[0u32; 8]; 8];
        buf[..5].copy_from_slice(&[bad, mapped, bad, mapped, fatal]);
        gpu.inner.inner.put = 2;
        gpu.inner.inner.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 2];
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut OneLivePage)
            .unwrap();
        assert_eq!(gpu.failures, 0, "the drain's GET sync did not fail");
        assert_eq!(
            gpu.inner
                .inner
                .writes
                .iter()
                .filter(|&&write| write == CANCEL_GLOBAL)
                .count(),
            1
        );
        assert_eq!(ring_state.carried_len, 0);
        // The fatal identity and the 15 carried ones reach RC recovery with that one cancel.
        assert_eq!(out.cancelled, 16);
        assert!(!ring_state.pending_cancel_global);
        assert!(
            !ring_state.pending_get_sync,
            "the owed GET write was not retried"
        );
        assert_eq!(gpu.inner.inner.get, ring_state.cached_get);
    }

    /// A drain whose bounded refetch is interrupted still owes its cancel (CodeRabbit comment
    /// 5115911041). The carry holds 15 confirmed `NoRange` identities and the confirming batch
    /// confirms one of them again, so the drain cancels; its first refetch consumes the fatal
    /// packet and the GET sync that follows it fails over BAR0, and so does the drain's next
    /// cursor read (the drain compares PUT with `cached_get`, so an owed GET write alone does not
    /// make it read on, randomchaos7800-hub, review 6587999850). The fatal identity is already
    /// queued and counted, but the pass's `cancelled` count and `first_cancelled` are locals, and
    /// a bare `?` would drop them with the error — leaving a drain whose cancels are never
    /// delivered and a carry no later pass owes a cancel for. The obligation, the count and the
    /// first identity must be recorded before the error leaves, so the retry completes the
    /// cancellation once and hands every held identity to recovery.
    #[test]
    fn a_drain_a_fetch_interrupts_still_owes_its_cancel_on_the_next_pass() {
        interrupted_drain_owes_its_cancel(false);
    }

    /// [`a_drain_a_fetch_interrupts_still_owes_its_cancel_on_the_next_pass`] with the drain interrupted by its own fetch
    /// instead of a failed cursor read: the failed GET sync leaves PUT one slot past `cached_get`, on a packet the GPU
    /// has not finished writing, with the overflow flag set. The drain reads on, its fetch reads nothing, and the GET
    /// write that clears the overflow fails.
    #[test]
    fn a_drain_whose_own_fetch_fails_its_get_write_still_owes_its_cancel() {
        interrupted_drain_owes_its_cancel(true);
    }

    /// The body of the two interrupted-drain tests. `put_moves`: the failed GET sync moves PUT one slot on (the drain's
    /// fetch then fails its own GET write) rather than failing the GET reads that follow.
    fn interrupted_drain_owes_its_cancel(put_moves: bool) {
        /// [`RefaultGpu`] whose GET sync to slot `fail_get_at` fails over BAR0, after which GET reads fail too, or, with
        /// `put_moves`, PUT moves one slot on.
        struct InterruptedDrainGpu {
            inner: RefaultGpu,
            fail_get_at: u32,
            put_moves: bool,
            put_at_failure: Option<u32>,
        }

        impl RegisterIo for InterruptedDrainGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FAULT_BUFFER_GET && (value & PTR_MASK) == self.fail_get_at {
                    // The MMU reports the ring overflowed while the driver could not sync GET.
                    let put = self.inner.inner.put & PTR_MASK;
                    if self.put_moves {
                        if self.put_at_failure.is_none() {
                            self.inner.inner.put = ((put + 1) % 8) | PUT_OVERFLOW;
                        }
                    } else {
                        self.inner.inner.put |= PUT_OVERFLOW;
                        self.inner.inner.fail_get_read = true;
                    }
                    self.put_at_failure.get_or_insert(put);
                    return Err(NvStatus(0x65));
                }
                self.inner.write32(offset, value)
            }
        }

        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let mapped = make_pkt(0x3_fbfd_c000, 0x7000_0000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        // The 15 confirmed `NoRange` identities the carry holds when the drain fires, `bad`'s among
        // them: the confirming batch confirms `bad` again and the carry grows nothing.
        let mut carried: Vec<(u64, u64)> = std::vec![(0x3_fbfd_4000, 0xdead_beef_0000)];
        carried.extend((0..14_u32).map(|i| {
            (
                0x4000 + u64::from(i) * 0x1000,
                0x7f10_0000_0000 + u64::from(i) * 0x1000,
            )
        }));
        let mut gpu = InterruptedDrainGpu {
            inner: RefaultGpu {
                inner: MockGpu::new(),
                // The replay uncovers the carried identity, the mapped page and the fatal packet.
                refaults: 0,
                refaults_each: 3,
                put_mod: 8,
                info: 0,
                lost_on_replay: 0,
            },
            // The GET sync after the drain's refetch fails.
            fail_get_at: 5,
            put_moves,
            put_at_failure: None,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        for &(inst, va) in &carried {
            let mut fault = CoalescedFault::empty();
            fault.inst_ptr = inst;
            fault.page_va = va;
            assert!(ring_state.carry_cancelled(&fault));
        }
        assert_eq!(usize::from(ring_state.carried_len), 15);
        let mut buf = [[0u32; 8]; 8];
        buf[..5].copy_from_slice(&[bad, mapped, bad, mapped, fatal]);
        gpu.inner.inner.put = 2;
        gpu.inner.inner.writes.clear();
        // Capacity two: the confirming fetch reads two packets, and the drain's refetch, bounded by
        // the carry's one free slot, reads one.
        let mut scratch = [CoalescedFault::empty(); 2];
        let mut mapper = OneLivePage;

        // The drain's refetch consumes the fatal packet, then the interrupted GET sync and the failed
        // cursor read (or the failed GET write of the fetch that follows) leave the drain with the
        // fatal identity queued and nothing to cancel it with.
        assert_eq!(
            ring_state.service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper),
            Err(if put_moves {
                NvStatus(0x65)
            } else {
                INVALID_STATE
            })
        );
        assert!(
            ring_state.pending_cancel_global,
            "the interrupted drain lost its cancel obligation"
        );
        assert!(
            ring_state.pending_replay_start,
            "the interrupted drain lost the replay the mapped page owes"
        );
        assert_eq!(
            ring_state.pending_cancel_count, 1,
            "the interrupted drain lost the count of the cancels it queued"
        );
        assert_eq!(
            ring_state
                .pending_first_cancelled
                .map(|f| (f.inst_ptr, f.page_va)),
            Some((0x3_fbfd_8000, 0x7f00_0000_0000))
        );
        // The fatal identity the drain's refetch consumed is already in the recovery queue, waiting
        // on the cancel that has not gone out.
        let queued = CoalescedFault::from_packet(&FaultPacket::decode(&fatal));
        assert!(
            ring_state.contains_cancelled(&queued, usize::from(ring_state.cancelled_len)),
            "the fatal identity the interrupted drain consumed was not queued"
        );

        // The retry's replay times out (CodeRabbit comment 5118110337): the drain has already
        // moved the carry into the recovery queue, so the count it delivers must be kept with the
        // obligation, not recomputed by a later retry that finds the carry empty.
        gpu.fail_get_at = u32::MAX;
        gpu.inner.inner.fail_get_read = false;
        // Both variants retry from the same ring: PUT back on the slot after the fatal packet.
        gpu.inner.inner.put = gpu.put_at_failure.expect("the GET sync never failed") | PUT_OVERFLOW;
        gpu.inner.inner.inv_status = 0x0000_8000; // FIFO stalled: the replay times out
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .is_err());
        assert!(ring_state.pending_cancel_global);
        assert!(ring_state.pending_replay_start);
        assert_eq!(ring_state.carried_len, 0, "the drain ran before the replay");
        assert_eq!(
            ring_state.pending_cancel_count, 16,
            "the count of the drained identities was lost with the replay timeout"
        );
        gpu.inner.inner.inv_status = 0x0020_8001;

        // The retry completes the cancellation: one `REPLAY_CANCEL_GLOBAL`, no second one, and the
        // fatal identity plus the 15 carried identities reach RC recovery.
        let first_pass_writes = gpu.inner.inner.writes.len();
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            gpu.inner
                .inner
                .writes
                .iter()
                .filter(|&&write| write == CANCEL_GLOBAL)
                .count(),
            1,
            "the retained cancel was not issued exactly once"
        );
        // The page the interrupted pass mapped is replayed before the retained cancel ends the rest.
        let writes = &gpu.inner.inner.writes[first_pass_writes..];
        let cancel_at = writes.iter().position(|&w| w == CANCEL_GLOBAL).unwrap();
        assert!(
            writes[..cancel_at]
                .iter()
                .any(|&(reg, _)| reg == MMU_INVALIDATE),
            "the mapped page's replay did not precede the retained cancel: {writes:x?}"
        );
        assert_eq!(ring_state.total_cancels, 1);
        assert!(!ring_state.pending_cancel_global);
        assert_eq!(out.cancelled, 16);
        let mut recovered: Vec<(u64, u64)> = out
            .first_cancelled
            .map(|f| std::vec![(f.inst_ptr, f.page_va)])
            .unwrap_or_default();
        while let Some(summary) = ring_state.take_ready_cancelled(true) {
            let fault = summary.first_cancelled.unwrap();
            recovered.push((fault.inst_ptr, fault.page_va));
        }
        assert_eq!(
            recovered.len(),
            16,
            "the drain's cancel did not make every identity ready: {recovered:?}"
        );
        assert!(
            recovered.contains(&(0x3_fbfd_8000, 0x7f00_0000_0000)),
            "the fatal identity the interrupted drain consumed never reached recovery"
        );
        for &(inst, va) in &carried {
            assert!(
                recovered.contains(&(inst, va)),
                "the carried identity ({inst:#x}, {va:#x}) was stranded in the carry"
            );
        }
    }

    /// Capacity one: the confirming fetch reads the first of two range-less accesses. The second is still unread, so
    /// the first is not cancelled: the global cancel would end the second too, with its identity not queued.
    #[test]
    fn a_fault_without_a_range_beside_an_unread_one_is_not_cancelled() {
        let first = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let second = make_pkt(0x3_fbfd_8000, 0xdead_beef_1000, 2, 0, true);
        let (out, gpu, ring_state) = pass_with_refaults(&[first], &[first, second], 1);
        assert_eq!(out.cancelled, 0);
        assert_eq!(out.first_cancelled, None);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert!(!gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert_eq!(gpu.inner.get, 2);
        assert!(!ring_state.has_ready_cancelled());
    }

    /// Capacity one over repeated passes (CodeRabbit's ask on the Major livelock): two range-less accesses, the
    /// confirming fetch reads only one packet, and the other stays unread. Every replay brings both back, and every
    /// slot the refetch can reach holds a valid packet, so across passes each access is confirmed by a refetch, and
    /// then both reach RC recovery. At this head the guard defers every confirmed fault for as long as any packet is
    /// unread, which a repeated replay never clears: nothing is ever cancelled.
    #[test]
    fn a_fault_without_a_range_beside_an_unread_one_is_cancelled_across_passes() {
        let first = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let second = make_pkt(0x3_fbfd_8000, 0xdead_beef_1000, 2, 0, true);
        let ring_size = 8u32;
        // Every slot the refetch can reach holds a valid packet, so a fetch never stalls on a slot the GPU has not
        // written: the two accesses alternate as the one confirmed packet. `second` sits at the slot the replay's
        // refaults reach on the second pass, so both are confirmed before the drain can stall.
        let template = [first, first, first, first, first, second, first, first];
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 2,
            put_mod: ring_size,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state
            .enable(&mut gpu, 0x5000_0000, ring_size, false)
            .unwrap();
        let mut buf = [[0u32; 8]; 8];
        gpu.inner.put = 1;
        // Capacity one: the confirming fetch reads a single packet, the other stays unread.
        let mut scratch = [CoalescedFault::empty(); 1];
        let mut seen_first = false;
        let mut seen_second = false;
        for _pass in 0..16 {
            // Restore every packet the previous pass read or discarded, so the replay's refaults are found again.
            buf.copy_from_slice(&template);
            gpu.inner.writes.clear();
            let out = ring_state
                .service_batch_with_cancel_delivery(
                    &mut gpu,
                    &mut buf,
                    &mut scratch,
                    &mut OneLivePage,
                    false,
                )
                .unwrap();
            if out.first_cancelled.is_some() {
                seen_first = true;
            }
            if ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000) {
                seen_first = true;
            }
            if ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_8000) {
                seen_second = true;
            }
            if seen_first && seen_second {
                break;
            }
        }
        assert!(seen_first, "the first access never reached RC recovery");
        assert!(seen_second, "the second access never reached RC recovery");
    }

    /// A repeated A-before-B regression (CodeRabbit's ask on the Major livelock thread): every confirming replay
    /// returns A's refault before B's, and the confirming fetch, capped at one packet, reaches only A's. B's own
    /// packet is read on the second pass, but B never comes back within the bounded refetch, so the drain's
    /// "nothing new was confirmed" pass would issue `REPLAY_CANCEL_GLOBAL` — which names no fault and ends every
    /// waiting access — while B still waits. B's identity must be queued before that cancel goes out: the
    /// recovery queue has room (two of its sixteen slots are used at most), so this is not the bounded overflow
    /// loss of the 17-access case. After the first completed global cancel the test stops generating refaults
    /// (the cancel ended every waiting access), so an identity the cancel ended without queueing cannot be
    /// re-found and mask the loss.
    #[test]
    fn a_replay_returning_a_before_b_keeps_bs_identity_before_the_cancel() {
        let a = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let b = make_pkt(0x3_fbfd_8000, 0xdead_beef_1000, 2, 0, true);
        // Each replay exposes two refault packets, A's slot before B's: the capped refetch confirms A (already
        // carried from the first pass) and leaves B's refault unread. The template also holds B's original
        // packet at the slot the second pass's first fetch reads.
        let template = [a, a, b, a, a, a, b, a];
        let ring_size = 8u32;
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 2,
            put_mod: ring_size,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state
            .enable(&mut gpu, 0x5000_0000, ring_size, false)
            .unwrap();
        let mut buf = [[0u32; 8]; 8];
        gpu.inner.put = 1;
        // Capacity one: the confirming fetch reads a single packet.
        let mut scratch = [CoalescedFault::empty(); 1];
        let mut cancelled_seen = false;
        // Distinct `(inst_ptr, page_va)` identities RC recovery has taken.
        let mut recovered: Vec<(u64, u64)> = Vec::new();
        for _pass in 0..16 {
            if !cancelled_seen {
                // Restore every packet the previous pass read or discarded, for as long as the accesses wait.
                buf.copy_from_slice(&template);
            }
            gpu.inner.writes.clear();
            ring_state
                .service_batch_with_cancel_delivery(
                    &mut gpu,
                    &mut buf,
                    &mut scratch,
                    &mut OneLivePage,
                    false,
                )
                .unwrap();
            if gpu.inner.writes.contains(&CANCEL_GLOBAL) {
                cancelled_seen = true;
                // The global cancel ended every waiting access: no refaults are generated any more, so an
                // identity the cancel ended without queueing cannot be re-found on a later pass.
                gpu.refaults_each = 0;
            }
            // Hand every identity whose cancel the hardware completed to RC recovery, as the engine does.
            while let Some(summary) = ring_state.take_ready_cancelled(true) {
                let fault = summary.first_cancelled.unwrap();
                let id = (fault.inst_ptr, fault.page_va);
                if !recovered.contains(&id) {
                    recovered.push(id);
                }
            }
            if cancelled_seen {
                break;
            }
        }
        assert!(
            cancelled_seen,
            "the drain never cancelled within the passes"
        );
        // Both waiting accesses are recovered: A's identity was carried and queued, and B's — read but
        // never confirmed within the bounded refetch — was queued before the cancel ended its access.
        assert!(
            recovered.contains(&(0x3_fbfd_4000, 0xdead_beef_0000)),
            "A never reached RC recovery: {recovered:?}"
        );
        assert!(
            recovered.contains(&(0x3_fbfd_8000, 0xdead_beef_1000)),
            "the global cancel ended B's access without queueing its identity: {recovered:?}"
        );
    }

    /// A carried and B waiting, both without a range (CodeRabbit comment 5122987844). A is carried from an earlier pass
    /// and the drain hold-back is satisfied. The confirming replay brings back A's refault and then B's; the capped
    /// refetch confirms A again, so the drain fires and reads B's refault before its cancel. With `b_unfinished`, B's
    /// refault is a packet the GPU has not finished writing when the drain reaches it, and the GPU finishes it before
    /// the next pass. Each later replay brings A's and B's refaults back while their accesses wait, and none after the
    /// first `REPLAY_CANCEL_GLOBAL`, which ends every waiting access. Returns the identities the first global cancel
    /// delivered to RC recovery and the number of the pass that issued it.
    fn drain_beside_b(b_unfinished: bool, deferrals_used: u8) -> (Vec<(u64, u64)>, usize) {
        let a = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let b = make_pkt(0x3_fbfd_8000, 0xdead_beef_1000, 2, 0, true);
        // Slot 0 holds A's packet for the first fetch; every replay exposes two more slots, A's refault then B's.
        let template = [a, a, b, a, b, a, b, a];
        let ring_size = 8u32;
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 2,
            put_mod: ring_size,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state
            .enable(&mut gpu, 0x5000_0000, ring_size, false)
            .unwrap();
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0xdead_beef_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.drain_stalled = true;
        ring_state.drain_deferrals = deferrals_used;
        let mut buf = template;
        if b_unfinished {
            // B's refault, the slot the drain reads, is still being written.
            buf[2] = [0; 8];
        }
        gpu.inner.put = 1;
        // Capacity one: the confirming refetch reads A's refault and leaves B's unread.
        let mut scratch = [CoalescedFault::empty(); 1];
        let mut recovered: Vec<(u64, u64)> = Vec::new();
        for pass in 0..8 {
            if pass > 0 {
                // The GPU has finished every packet, and the waiting accesses fault again at each replay.
                buf.copy_from_slice(&template);
            }
            gpu.inner.writes.clear();
            ring_state
                .service_batch_with_cancel_delivery(
                    &mut gpu,
                    &mut buf,
                    &mut scratch,
                    &mut OneLivePage,
                    false,
                )
                .unwrap();
            while let Some(summary) = ring_state.take_ready_cancelled(true) {
                let fault = summary.first_cancelled.unwrap();
                recovered.push((fault.inst_ptr, fault.page_va));
            }
            if gpu.inner.writes.contains(&CANCEL_GLOBAL) {
                return (recovered, pass);
            }
        }
        panic!("the drain never cancelled: {recovered:?}");
    }

    /// B's refault is written when the drain reaches it: the drain carries it, and the one cancel delivers A and B.
    #[test]
    fn a_drain_beside_a_finished_refault_cancels_both_identities() {
        let (recovered, pass) = drain_beside_b(false, 0);
        assert_eq!(pass, 0);
        assert!(
            recovered.contains(&(0x3_fbfd_4000, 0xdead_beef_0000)),
            "{recovered:?}"
        );
        assert!(
            recovered.contains(&(0x3_fbfd_8000, 0xdead_beef_1000)),
            "{recovered:?}"
        );
    }

    /// B's refault is still being written when the drain reaches it (CodeRabbit comment 5122987844). The drain must not
    /// cancel then: `REPLAY_CANCEL_GLOBAL` would end B's access with its identity unread, and a cancelled access does
    /// not fault again, so no later pass could confirm it. The cancel waits for the next pass, which reads the finished
    /// packet, and its first cancel delivers A and B.
    #[test]
    fn a_drain_beside_an_unfinished_refault_defers_its_cancel_until_both_identities_are_held() {
        let (recovered, pass) = drain_beside_b(true, 0);
        assert!(pass > 0, "the drain cancelled with B's refault unfinished");
        assert!(
            recovered.contains(&(0x3_fbfd_4000, 0xdead_beef_0000)),
            "{recovered:?}"
        );
        assert!(
            recovered.contains(&(0x3_fbfd_8000, 0xdead_beef_1000)),
            "the global cancel ended B's access without its identity: {recovered:?}"
        );
    }

    /// The deferral is bounded: a drain that has already waited `MAX_DRAIN_DEFERRALS` passes for an unfinished packet
    /// cancels what it holds, as before, rather than holding the carry back for ever.
    #[test]
    fn a_drain_cancel_waits_a_bounded_number_of_passes_for_an_unfinished_refault() {
        let (recovered, pass) = drain_beside_b(true, MAX_DRAIN_DEFERRALS);
        assert_eq!(pass, 0);
        assert_eq!(recovered, std::vec![(0x3_fbfd_4000, 0xdead_beef_0000)]);
    }

    /// The Major livelock (CodeRabbit comment 5098211254) at the queue's capacity: more range-less accesses wait than
    /// the cancelled-fault queue can hold, so every fetch is capped below the number of distinct accesses and a packet
    /// is always left unread. The guard defers every confirmed access while any is unread, so at this head nothing is
    /// ever cancelled and the passes replay forever. With the accesses brought back by every replay, the bounded drain
    /// must still bring every identity the queue can hold to RC recovery. The queue holds 16, so of the 17 distinct
    /// accesses at most 16 can be recovered: the 17th is the bounded overflow loss `REPLAY_CANCEL_GLOBAL` cannot avoid
    /// (its access is ended without its identity queued, and the NACK path reports it missing), not a shown hang.
    ///
    /// The bound is asserted at the first completed global cancel, and the mock generates no further refaults once
    /// that cancel has gone out — the cancel ends every waiting access — so the count is what the first cancel
    /// delivered and not identities re-found and accumulated across later cancels, which could mask a loss at the
    /// first one (CodeRabbit's follow-up on this thread).
    #[test]
    fn more_range_less_faults_than_the_queue_holds_still_reach_recovery() {
        const N: u32 = 17;
        let expected = MAX_QUEUED_CANCELLED_FAULTS.min(N as usize);
        let ring_size = 2 * N;
        let pkts: Vec<[u32; 8]> = (0..N)
            .map(|i| {
                make_pkt(
                    0x3_fbfd_4000 + u64::from(i) * 0x1000,
                    0xdead_beef_0000 + u64::from(i) * 0x1000,
                    2,
                    0,
                    true,
                )
            })
            .collect();
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: N,
            put_mod: ring_size,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state
            .enable(&mut gpu, 0x5000_0000, ring_size, false)
            .unwrap();
        let mut buf = [[0u32; 8]; 64];
        for (slot, pkt) in buf[..ring_size as usize]
            .iter_mut()
            .zip(pkts.iter().chain(pkts.iter()))
        {
            *slot = *pkt;
        }
        gpu.inner.put = N;
        let mut scratch = [CoalescedFault::empty(); 32];
        // Distinct `(inst_ptr, page_va)` identities RC recovery has taken, so a fix that recovers
        // one access and loses the rest cannot pass (CodeRabbit's Minor).
        let mut recovered: Vec<(u64, u64)> = Vec::new();
        let mut first_cancel_done = false;
        for _pass in 0..64 {
            if !first_cancel_done {
                // Restore every packet the previous pass read or discarded, for as long as the
                // accesses wait.
                for (slot, pkt) in buf[..ring_size as usize]
                    .iter_mut()
                    .zip(pkts.iter().chain(pkts.iter()))
                {
                    *slot = *pkt;
                }
            }
            ring_state
                .service_batch_with_cancel_delivery(
                    &mut gpu,
                    &mut buf,
                    &mut scratch,
                    &mut OneLivePage,
                    false,
                )
                .unwrap();
            if gpu.inner.writes.contains(&CANCEL_GLOBAL) {
                // The first completed global cancel: it ended every waiting access. No further
                // refaults are generated for them, so the bound below is what this cancel
                // delivered, not identities a later pass re-found.
                first_cancel_done = true;
                gpu.refaults_each = 0;
            }
            // Hand every identity whose cancel the hardware completed to RC recovery, as the
            // engine does, and keep the distinct ones.
            while let Some(summary) = ring_state.take_ready_cancelled(true) {
                let fault = summary.first_cancelled.unwrap();
                let id = (fault.inst_ptr, fault.page_va);
                if !recovered.contains(&id) {
                    recovered.push(id);
                }
            }
            if first_cancel_done {
                break;
            }
        }
        assert!(
            first_cancel_done,
            "the bounded drain never issued its global cancel"
        );
        // Every recovered identity is one of the waiting accesses, and none is recovered twice.
        assert!(
            recovered.iter().all(|(inst, va)| {
                (0..N).any(|i| {
                    *inst == 0x3_fbfd_4000 + u64::from(i) * 0x1000
                        && *va == 0xdead_beef_0000 + u64::from(i) * 0x1000
                })
            }),
            "a recovered identity is not one of the waiting accesses"
        );
        // The 16-identity bound at the first completed global cancel, with no further refaults:
        // exactly the identities the queue can hold reached recovery; the 17th is the documented
        // overflow loss `REPLAY_CANCEL_GLOBAL` cannot avoid.
        assert_eq!(
            recovered.len(),
            expected,
            "the bounded drain recovered {} of the {} identities the queue can hold",
            recovered.len(),
            expected
        );
    }

    /// A live fault that the first fetch left in the ring is dropped by the flush, and served once, when the replay
    /// brings it back.
    #[test]
    fn a_live_fault_dropped_by_the_flush_is_served_when_it_comes_back() {
        let stale = make_pkt(0x3_fbfd_4000, 0x7efe_1800_0000, 2, 0, true);
        let live = make_pkt(0x3_fbfd_4000, 0x7000_0000, 2, 0, true);
        let (out, gpu, _) = pass_with_refaults(&[stale, live], &[live], 1);
        assert_eq!(out.cancelled, 0);
        assert_eq!(out.raw_fetched, 2);
        assert_eq!(out.pages_mapped, 1);
        assert_eq!(gpu.inner.get, 3);
        assert!(!gpu.inner.writes.contains(&CANCEL_GLOBAL));
        // The page mapped after the flush gets its own replay, for its PDB.
        assert_eq!(gpu.inner.writes.last().map(|w| w.0), Some(FB_FLUSH_REG));
        assert!(gpu.inner.writes.contains(&(MMU_INVALIDATE, 0x8000_00c9)));
    }

    /// GET stops at a packet the GPU is still writing, and nothing is cancelled on that evidence.
    #[test]
    fn the_flush_does_not_pass_an_unfinished_packet() {
        let stale = make_pkt(0x3_fbfd_4000, 0x7efe_1800_0000, 2, 0, true);
        let unfinished = make_pkt(0x3_fbfd_4000, 0x7efe_1800_1000, 2, 0, false);
        let (out, gpu, _) = pass_with_refaults(&[stale, unfinished], &[], 8);
        assert_eq!(out.cancelled, 0);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert_eq!(gpu.inner.get, 1);
        assert!(!gpu.inner.writes.contains(&CANCEL_GLOBAL));
    }

    /// Pascal clears the flags of lost faults when they are read, so the wait for a refault must leave them to the
    /// fetch, which counts them.
    #[test]
    fn a_fault_lost_during_the_confirming_replay_is_counted_on_pascal() {
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: gp100_fault_ring::INFO_OVERFLOW,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.model = RingModel::Gp100;
        ring_state.start(8, 0, 0);
        ring_state.pending_replay_start = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        let fetched = ring_state
            .flush_and_refetch(&mut gpu, &mut buf, &mut scratch, 16, &mut OneLivePage)
            .unwrap()
            .unwrap();
        assert!(fetched.overflow_seen);
        assert_eq!(ring_state.overflow_count, 1);
        assert_eq!(gpu.info, 0);
    }

    /// A channel retired while its confirmed identity is held back must not leave that identity pointing at the
    /// successor that reuses the instance block: its page stays, its instance is scrubbed.
    #[test]
    fn invalidating_a_channel_scrubs_its_carried_identity() {
        let mut ring_state = ReplayableFaultRing::new();
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0xdead_beef_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.invalidate_cancelled_inst(0x3_fbfd_4000);
        assert_eq!(ring_state.carried_len, 1);
        assert_eq!(ring_state.carried[0].inst_ptr, 0);
        assert_eq!(ring_state.carried[0].page_va, 0xdead_beef_0000);
    }

    /// A carried identity whose page now maps leaves the carry, so no later drain cancels its access.
    #[test]
    fn a_carried_identity_that_maps_is_released() {
        let live = make_pkt(0x3_fbfd_4000, 0x7000_0000, 2, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0x7000_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.drain_stalled = true;
        let mut buf = [[0u32; 8]; 8];
        buf[0] = live;
        gpu.inner.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert_eq!(out.pages_mapped, 1);
        assert_eq!(ring_state.carried_len, 0);
        assert!(!ring_state.drain_stalled);
        assert!(!gpu.inner.writes.contains(&CANCEL_GLOBAL));
    }

    /// A carried identity whose access completes through a map and a replay outside the ring must
    /// not reach RC recovery after its range is freed (CodeRabbit comment 5117680477). Access A is
    /// carried; a managed-range map outside the ring maps A's page, and a pass that maps another
    /// fault issues a `REPLAY_START`, which resolves A, so A never refaults. The application then
    /// frees A's range. A later pass that owes a global cancel for a fatal fault drains the carry,
    /// and the drain's re-check would see `NoRange` for A and queue it. The re-check before the
    /// replay released A while its page still mapped.
    #[test]
    fn a_carried_identity_resolved_by_a_replay_does_not_reach_recovery_after_its_range_is_freed() {
        const A_INST: u64 = 0x3_fbfd_4000;
        const A_VA: u64 = 0xa000_0000;
        const FATAL_INST: u64 = 0x7_fdf0_1000;
        /// Maps the pages in `mapped`; no other page has a range.
        struct Pages {
            mapped: Vec<u64>,
            calls: Vec<u64>,
        }
        impl FaultPageMapper for Pages {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                self.calls.push(fault.page_va);
                if self.mapped.contains(&fault.page_va) {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x1_0000_0000,
                    }
                } else {
                    FaultMapResult::NoRange
                }
            }
        }
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = A_INST;
        a.page_va = A_VA;
        assert!(ring_state.carry_cancelled(&a));
        ring_state.drain_stalled = true;

        // A's page maps outside the ring; a pass with a mappable fault replays.
        let mut mapper = Pages {
            mapped: std::vec![0x7000_0000, A_VA],
            calls: Vec::new(),
        };
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x3_fbfd_8000, 0x7000_0000, 2, 0, true);
        gpu.put = 1;
        gpu.writes.clear();
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(out.pages_mapped, 1);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert!(gpu.writes.contains(&REPLAY_START_ALL));
        assert!(!gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(
            mapper.calls.contains(&A_VA),
            "the replay re-checked the carry"
        );
        assert_eq!(ring_state.carried_len, 0);
        assert!(!ring_state.drain_stalled);

        // The application frees A's range; a fatal fault owes a global cancel.
        mapper.mapped.clear();
        mapper.calls.clear();
        buf[1] = make_pkt(FATAL_INST, 0xdead_beef_0000, 3, 0, true);
        gpu.put = 2;
        gpu.writes.clear();
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(out.cancelled, 1);
        assert!(gpu.writes.contains(&CANCEL_GLOBAL));
        assert!(ring_state.has_cancelled(&|inst| inst == FATAL_INST));
        assert!(
            !ring_state.has_cancelled(&|inst| inst == A_INST),
            "A's access completed: it must not reach the recovery queue"
        );
        assert!(!mapper.calls.contains(&A_VA));
    }

    /// A give-back drops the carry: the identities belong to the ownership before the hand-over.
    #[test]
    fn a_resync_drops_the_carry() {
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = 0x3_fbfd_4000;
        a.page_va = 0xa000_0000;
        assert!(ring_state.carry_cancelled(&a));
        ring_state.drain_stalled = true;
        ring_state.resync(&mut gpu).unwrap();
        assert_eq!(ring_state.carried_len, 0);
        assert!(!ring_state.drain_stalled);
    }

    /// A carried identity is re-checked against the mapping state when a retained global cancel
    /// drains it: the page may have mapped through a path outside the fault ring since the carry
    /// (the access then never refaults, so no fetch released it). The identity is released, not
    /// queued — RC recovery is not asked for a channel whose access is already resolved — while the
    /// cancel still goes out. `Mapped` does not prove the waiting access was resolved, so the
    /// release owes a replay: it goes out after the drain and before the cancel.
    #[test]
    fn a_retained_cancel_rechecks_the_carry_before_queueing() {
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        // Carried while no range covered the page; a map outside the ring resolved it since, so
        // the access never came back and the carry still holds it.
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0x7000_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.pending_cancel_global = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert!(!ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
        assert_eq!(ring_state.carried_len, 0);
        // The release owes a replay for all PDBs: it follows the drain (which installed or found
        // the mapping) and precedes the retained cancel that ends the rest.
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert_eq!(ring_state.total_replays, 1);
        let replay_at = gpu
            .inner
            .writes
            .iter()
            .position(|w| *w == REPLAY_START_ALL)
            .expect("the owed replay went out");
        let cancel_at = gpu
            .inner
            .writes
            .iter()
            .position(|w| *w == CANCEL_GLOBAL)
            .expect("the retained cancel went out");
        assert!(
            replay_at < cancel_at,
            "the replay owed by the release must precede the cancel: {:?}",
            gpu.inner.writes
        );
    }

    /// The re-check covers the drain of a cancel pass over a fetched batch too: a fatal fault owes
    /// the global cancel and its identity is queued, but a carried identity whose page now maps is
    /// released instead, so RC recovery is not requested for its resolved access. The release owes
    /// a replay for all PDBs: it follows the mapping and precedes the cancel the fatal fault owes.
    #[test]
    fn a_cancel_pass_rechecks_the_carry_before_queueing() {
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0x7000_0000;
        assert!(ring_state.carry_cancelled(&carried));
        let mut buf = [[0u32; 8]; 8];
        buf[0] = fatal;
        gpu.inner.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        // The fatal fault still owes its cancel, and the released carry still owes its replay.
        assert_eq!(out.cancelled, 1);
        assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_8000));
        assert!(!ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
        assert_eq!(ring_state.carried_len, 0);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert_eq!(ring_state.total_replays, 1);
        let replay_at = gpu
            .inner
            .writes
            .iter()
            .position(|w| *w == REPLAY_START_ALL)
            .expect("the owed replay went out");
        let cancel_at = gpu
            .inner
            .writes
            .iter()
            .position(|w| *w == CANCEL_GLOBAL)
            .expect("the fatal fault's cancel went out");
        assert!(
            replay_at < cancel_at,
            "the replay owed by the release must precede the cancel: {:?}",
            gpu.inner.writes
        );
    }

    /// A carried identity scrubbed by `invalidate_cancelled_inst` (instance zeroed, page kept) is
    /// never probed against the mapper, even when its page maps: the production mapper's
    /// unknown-owner fallback can select another owner's range for a VA the scrubbed channel no
    /// longer names and release the identity as mapped, dropping its unattributable report. The
    /// drain enqueues it with its page address intact instead, and no replay is owed for it.
    #[test]
    fn a_scrubbed_carried_identity_is_queued_not_released() {
        /// Maps every page it is asked about, but a scrubbed identity must never reach it.
        struct MapAllButNeverScrubbed;
        impl FaultPageMapper for MapAllButNeverScrubbed {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                assert_ne!(
                    fault.inst_ptr, 0,
                    "a scrubbed identity must never reach FaultPageMapper"
                );
                FaultMapResult::Mapped {
                    pdb_phys: 0x1_0000_0000,
                }
            }
        }

        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        // A carried identity on a page OneLivePage maps, scrubbed by the channel's retirement.
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0x7000_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.invalidate_cancelled_inst(0x3_fbfd_4000);
        assert_eq!(ring_state.carried[0].inst_ptr, 0);
        ring_state.pending_cancel_global = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut MapAllButNeverScrubbed,
                false,
            )
            .unwrap();
        assert_eq!(ring_state.carried_len, 0);
        // Enqueued with the page address intact: reportable as unattributable, not released.
        assert_eq!(ring_state.cancelled_len, 1);
        let queued = ring_state.cancelled_queue[usize::from(ring_state.cancelled_head)];
        assert_eq!(queued.inst_ptr, 0);
        assert_eq!(queued.page_va, 0x7000_0000);
        // No replay is owed for a queued identity: the cancel delivers it to RC recovery.
        assert_eq!(out.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(ring_state.total_replays, 0);
        assert!(!ring_state.pending_replay_start);
        assert_eq!(out.cancelled, 1);
    }

    /// When the carried identities all map again and nothing else owes a cancel in the pass, the
    /// global cancel is skipped: `REPLAY_CANCEL_GLOBAL` names no fault and would end the waiting
    /// accesses of every other context without their identities queued, while the replay follows
    /// the mappings that resolved them. The re-check before the confirming replay releases the
    /// mapped identity, so the drain has nothing left to cancel.
    #[test]
    fn a_drain_that_releases_every_identity_owes_no_global_cancel() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        // A carried identity whose page now maps through a path outside the ring, and a drain
        // hold-back that is satisfied: the pass confirms nothing new, so the drain can cancel.
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_c000;
        carried.page_va = 0x7000_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.drain_stalled = true;
        // The one fetched fault is range-less; its confirming refetch finds nothing, so the pass
        // is confirmed and complete and the bounded drain fires with the mapped carry alone.
        let mut buf = [[0u32; 8]; 8];
        buf[0] = bad;
        gpu.inner.put = 1;
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert_eq!(out.cancelled, 0);
        assert!(out.first_cancelled.is_none());
        assert!(!gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert_eq!(ring_state.cancelled_len, 0);
        assert_eq!(ring_state.carried_len, 0);
        assert!(!ring_state.pending_cancel_global);
        // The confirming replay re-checked the carry first and released the mapped identity, so that
        // one replay follows the mapping; no cancel after it and no second replay owed.
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert_eq!(ring_state.total_replays, 1);
        assert!(!ring_state.pending_replay_start);
    }

    /// A drain that finds the carry and the released set empty owes no global cancel either (randomchaos7800-hub,
    /// review 6587999850): the cancel would have no identity to deliver, and it would end the waiting accesses of every
    /// other context. X is carried and confirmed again, so the drain fires. Before its cancel, the unread-refault read
    /// finds X's page mapped (X moves to the released set) and 15 more mapped refaults fill that set; the replay the
    /// full set owes is acknowledged and empties it, and the last packet, from before that replay, maps too. The drain
    /// then has neither a carried nor a released identity: nothing was released by its re-check and nothing queued.
    #[test]
    fn a_drain_with_nothing_carried_owes_no_global_cancel() {
        const X_INST: u64 = 0x3_fbfd_4000;
        const X_VA: u64 = 0xdead_beef_0000;
        /// X has no range for its first three lookups (the batch, the re-check before the confirming replay, the
        /// confirmed batch) and maps after that; every other page maps.
        struct LateX {
            x_lookups: u32,
        }
        impl FaultPageMapper for LateX {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == X_VA {
                    self.x_lookups += 1;
                    if self.x_lookups <= 3 {
                        return FaultMapResult::NoRange;
                    }
                }
                FaultMapResult::Mapped {
                    pdb_phys: 0x1_0000_0000,
                }
            }
        }
        let x = make_pkt(X_INST, X_VA, 2, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            // The confirming replay makes slots 1..=18 visible: X twice, 15 mapped refaults, one more.
            refaults: 18,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 32, false).unwrap();
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = X_INST;
        carried.page_va = X_VA;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.drain_stalled = true;
        let mut buf = [[0u32; 8]; 32];
        buf[0] = x;
        buf[1] = x;
        buf[2] = x;
        for slot in 3..19u64 {
            buf[slot as usize] = make_pkt(0x3_fbfd_8000, 0x7100_0000 + slot * 0x1000, 2, 0, true);
        }
        gpu.inner.put = 1;
        // One distinct fault per fetch, so the confirming refetch leaves X's second refault unread.
        let mut scratch = [CoalescedFault::empty(); 1];
        let mut mapper = LateX { x_lookups: 0 };
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(mapper.x_lookups, 4, "the drain did not read X's refault");
        assert_eq!(out.raw_fetched, 19);
        assert_eq!((ring_state.carried_len, ring_state.released_len), (0, 0));
        assert_eq!(out.cancelled, 0);
        assert!(
            !gpu.inner.writes.contains(&CANCEL_GLOBAL),
            "a global cancel went out with no identity to deliver"
        );
        assert!(!ring_state.pending_cancel_global);
        assert_eq!(ring_state.cancelled_len, 0);
        // The replay the last mapped packet owes still goes out, without the cancel.
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert!(!ring_state.pending_replay_start);
    }

    /// `reset` leaves the carry's mapped marks as [`ReplayableFaultRing::new`] does (randomchaos7800-hub, review
    /// 6587999850).
    #[test]
    fn reset_clears_the_carried_mapped_marks() {
        let mut ring_state = ReplayableFaultRing::new();
        let mut a = CoalescedFault::empty();
        a.inst_ptr = 0x3_fbfd_4000;
        a.page_va = 0x7000_0000;
        assert!(ring_state.carry_cancelled(&a));
        released_all_but_one(&mut ring_state);
        let mut filler = CoalescedFault::empty();
        filler.inst_ptr = 0x9_0000;
        filler.page_va = 0x7f40_0000_0000;
        assert!(ring_state.hold_released(&filler));
        // The released set is full, so the mapped identity stays in the carry, marked mapped.
        ring_state.release_mapped_carried(&mut OneLivePage);
        assert!(ring_state.carried_mapped[0]);
        ring_state.reset();
        assert_eq!(
            ring_state.carried_mapped,
            ReplayableFaultRing::new().carried_mapped
        );
    }

    /// A global cancel retained from an earlier pass takes the carried identities to the recovery queue before it goes
    /// out, so the access it ends has its identity queued.
    #[test]
    fn a_retained_global_cancel_drains_the_carry_first() {
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0xdead_beef_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.pending_cancel_global = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
        assert_eq!(ring_state.carried_len, 0);
    }

    /// The count of a cancel covers the identities still waiting for it. One already delivered by an earlier cancel is
    /// not counted again when a retained cancel takes a carried identity along.
    #[test]
    fn a_carry_cancel_does_not_recount_a_delivered_identity() {
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 0,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut done = CoalescedFault::empty();
        done.inst_ptr = 0x3_fbfd_8000;
        done.page_va = 0xdead_beef_1000;
        assert!(ring_state.enqueue_cancelled(&done));
        ring_state.cancelled_ready_len = ring_state.cancelled_len;
        let mut carried = CoalescedFault::empty();
        carried.inst_ptr = 0x3_fbfd_4000;
        carried.page_va = 0xdead_beef_0000;
        assert!(ring_state.carry_cancelled(&carried));
        ring_state.pending_cancel_global = true;
        let mut buf = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        assert_eq!(out.cancelled, 1);
    }

    /// A global cancel an earlier timeout retained still owes its `REPLAY_CANCEL_GLOBAL`, which ends
    /// every waiting access, the carried ones included. A pass with no new cancel of its own must
    /// still drain the carry into the recovery queue before the retained cancel goes out, or the
    /// carried identities end without their identities queued.
    #[test]
    fn a_retained_global_cancel_drains_the_carry() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let more = make_pkt(0x3_fbfd_c000, 0xdead_beef_1000, 2, 0, true);
        let unread = make_pkt(0x3_fbfd_d000, 0xdead_beef_2000, 2, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 3,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        // An earlier global cancel timed out before its flush: the retained flag still owes it.
        ring_state.pending_cancel_global = true;
        // The first fetch reads `bad`; the confirming fetch, capped at two, reads `bad` and `more`
        // again and leaves `unread` in the ring, so both are carried and the carry grew without
        // filling. No fatal fault is in the batch: the pass owes no new cancel of its own.
        let mut buf = [[0u32; 8]; 8];
        buf[..4].copy_from_slice(&[bad, bad, more, unread]);
        gpu.inner.put = 1;
        let mut scratch = [CoalescedFault::empty(); 2];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        // The retained cancel goes out and ends the carried accesses, so both identities are in
        // the recovery queue when it does, and the count is the queue it delivers.
        assert!(gpu.inner.writes.contains(&CANCEL_GLOBAL));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_4000));
        assert!(ring_state.has_cancelled(&|inst| inst == 0x3_fbfd_c000));
        assert_eq!(out.cancelled, 2);
    }

    /// The carry-aware count is the newly covered work, not the whole queue: identities an earlier
    /// cancel already completed (ready in the queue, not yet delivered) are not counted again in
    /// this pass's summary, which the engine aggregates into its total.
    #[test]
    fn the_carry_aware_count_excludes_already_ready_identities() {
        let bad = make_pkt(0x3_fbfd_4000, 0xdead_beef_0000, 2, 0, true);
        let more = make_pkt(0x3_fbfd_c000, 0xdead_beef_1000, 2, 0, true);
        let unread = make_pkt(0x3_fbfd_d000, 0xdead_beef_2000, 2, 0, true);
        let fatal = make_pkt(0x3_fbfd_8000, 0x7f00_0000_0000, 3, 0, true);
        let mut gpu = RefaultGpu {
            inner: MockGpu::new(),
            refaults: 3,
            refaults_each: 0,
            put_mod: 0,
            info: 0,
            lost_on_replay: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        // One identity an earlier global cancel already completed: ready in the queue, not yet
        // delivered. The pass below adds the fatal fault and drains the two carried identities.
        let mut earlier = CoalescedFault::empty();
        earlier.inst_ptr = 0x1000;
        assert!(ring_state.enqueue_cancelled(&earlier));
        ring_state.cancelled_ready_len = 1;
        let mut buf = [[0u32; 8]; 8];
        buf[..5].copy_from_slice(&[bad, fatal, bad, more, unread]);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 2];
        let out = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut OneLivePage,
                false,
            )
            .unwrap();
        // The count is the three newly covered identities, not the four the queue now holds: the
        // ready one was counted by the earlier cancel that completed it.
        assert_eq!(out.cancelled, 3);
    }

    #[test]
    fn service_batch_cancels_fatal_fault_globally() {
        struct RejectMapper;
        impl FaultPageMapper for RejectMapper {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        // fault_type = 3 (VA_LIMIT_VIOLATION -> fatal)
        buf[0] = make_pkt(0x7_fdf0_1000, 0xdead_beef_0000, 3, 0x0, true);
        gpu.put = 1;
        gpu.writes.clear();

        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = RejectMapper;
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(out.raw_fetched, 1);
        assert_eq!(out.cancelled, 1);
        assert_eq!(out.replay_issued, ReplayType::CancelGlobal);
        assert!(gpu.writes.contains(&(MMU_INVALIDATE, 0x8000_00e3)));
    }

    #[test]
    fn fault_type_classification_matches_gv100_dev_fault() {
        for ft in [0u8, 2, 6, 7, 15] {
            assert!(!is_fatal_fault_type(ft), "ft={ft} should be serviceable");
        }
        for ft in [1u8, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14] {
            assert!(is_fatal_fault_type(ft), "ft={ft} should be fatal");
        }
    }

    #[test]
    fn fault_buffer_reg_map_matches_nv040800_nv040801_nv040802() {
        let p = FaultBufferRegMap::gp100();
        assert_eq!(p.get, 0x2a7c);
        assert_eq!(p.put, 0x2a80);
        assert_eq!(p.info, 0x2a84);
        assert_eq!(p.replayable_mask, 0x200);
        assert_eq!(p.fault_status, 0x10_0cf8);

        let v0 = FaultBufferRegMap::gv100(0, 0).unwrap();
        assert_eq!(v0.get, 0x10_0e2c);
        assert_eq!(v0.put, 0x10_0e30);
        assert_eq!(v0.replayable_mask, 0);
        let v1 = FaultBufferRegMap::gv100(1, 0).unwrap();
        assert_eq!(v1.get, 0x10_0e40);
        assert_eq!(v1.put, 0x10_0e44);
        assert_eq!(v1.intr_status, 0x10_0a20);
        assert_eq!(v1.intr_en_set, 0x10_0a2c);
        assert_eq!(v1.intr_en_clear, 0x10_0a34);
        assert_eq!(v1.replayable_mask, 0x0800_0000);
        assert_eq!(v1.fault_status, 0x10_0cf8);
        assert_eq!(
            FaultBufferRegMap::gv100(2, 0),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let h1 = FaultBufferRegMap::gh100(1, 0x00b8_0000, 0x45).unwrap();
        assert_eq!(h1.get, 0x00b8_3028);
        assert_eq!(h1.put, 0x00b8_302c);
        assert_eq!(h1.intr_status, 0x00b8_1008);
        assert_eq!(h1.intr_en_set, 0x00b8_1208);
        assert_eq!(h1.intr_en_clear, 0x00b8_1408);
        assert_eq!(h1.replayable_mask, 1u32 << 5);
        assert_eq!(h1.fault_status, 0x00b8_3070);
        assert_eq!(
            FaultBufferRegMap::gh100(2, 0, 0),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn ats_thp_in_place_fault_policy_and_2m_coalescing() {
        // Integrated ZERO_FB GPU (e.g. GB10 / DGX Spark) with CPU residency populates in place.
        assert_eq!(
            select_ats_service_mode(true, true, true),
            AtsServiceMode::PopulateInPlaceThp
        );
        // Access-counter servicing, discrete GPUs, or GPU residency keep migrate_vma path.
        assert_eq!(
            select_ats_service_mode(false, true, true),
            AtsServiceMode::MigratePageable
        );
        assert_eq!(
            select_ats_service_mode(true, false, true),
            AtsServiceMode::MigratePageable
        );
        assert_eq!(
            select_ats_service_mode(true, true, false),
            AtsServiceMode::MigratePageable
        );

        // 2 MiB PMD coalescing checks.
        let base = 0x7f00_0020_0000u64;
        assert_eq!(coalesce_2m_pmd_base(base + 0x123000, base, 512), Some(base));
        assert_eq!(coalesce_2m_pmd_base(base + 0x1000, base, 511), None);
        assert_eq!(coalesce_2m_pmd_base(base + 0x20_0000, base, 512), None);
        assert_eq!(
            coalesce_2m_pmd_base(base + 0x1000, base + 0x1000, 512),
            None
        );
    }

    #[test]
    fn targeted_rc_cancel_and_non_replayable_poison_drain_match_580_rea() {
        struct MapIo(std::collections::BTreeMap<u32, u32>);
        impl RegisterIo for MapIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(*self.0.get(&offset).unwrap_or(&0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.insert(offset, value);
                Ok(())
            }
        }
        let mut io = MapIo(std::collections::BTreeMap::new());
        io.0.insert(0x0010_0c80, 0x8000);
        issue_mmu_cancel_targeted(&mut io, 0x0000_0012_3456_7000, false).unwrap();
        assert_eq!(
            *io.0.get(&0x0010_0cb8).unwrap(),
            ((0x0000_0012_3456_7000u64 >> 12) as u32) << 4
        );
        // Bit 1 (ALL_VA) must be 0 for targeted cancel, REPLAY_CANCEL_TARGETED = 3 << 3.
        let inv = *io.0.get(&0x0010_0cbc).unwrap();
        assert_eq!(inv & (1 << 1), 0);
        assert_eq!((inv >> 3) & 0x7, 3);

        // Drain 1 non-replayable ECC poison packet (NV_PFAULT_FAULT_TYPE_POISONED = 0x0e) -> Xid 94.
        assert_eq!(
            NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_LO + FAULT_BUFFER_STRIDE,
            FAULT_BUFFER_LO
        );
        assert_eq!(
            NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_HI + FAULT_BUFFER_STRIDE,
            FAULT_BUFFER_HI
        );
        assert_eq!(FAULT_TYPE_POISONED, 0x0e);
        let mut ring = [0u8; 64];
        ring[0..4].copy_from_slice(&(5u32 << 12).to_le_bytes()); // chid hint 5
        ring[8..12].copy_from_slice(&0x0002_3000u32.to_le_bytes());
        ring[28..32].copy_from_slice(&(FAULT_TYPE_POISONED as u32).to_le_bytes());
        io.0.insert(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET, 0);
        io.0.insert(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_PUT, 1);
        let mut poison = crate::gpu::ecc_poison::EccPoisonController::new(true);
        let sum = drain_non_replayable_fault_queue(&mut io, &ring, 2, &mut poison).unwrap();
        assert_eq!(sum.drained, 1);
        assert_eq!(sum.poison_contained_xid94, 1);
        assert_eq!(sum.poison_uncontained_xid95, 0);
        assert_eq!(
            *io.0.get(&NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET).unwrap(),
            1
        );
    }

    #[test]
    fn issue_mmu_replay_returns_timeout_on_stalled_fifo_ack_or_fb_flush() {
        // 1. FIFO space never becomes available.
        let mut gpu = MockGpu::new();
        gpu.inv_status = 0x0000_8000;
        assert_eq!(
            issue_mmu_replay(&mut gpu, None, ReplayType::Start),
            Err(NvStatus(0x65))
        );

        // 2. Global ACK bit never asserts.
        gpu.inv_status = 0x0020_0000;
        assert_eq!(
            issue_mmu_replay(&mut gpu, None, ReplayType::Start),
            Err(NvStatus(0x65))
        );

        // 3. FB flush never drains.
        gpu.inv_status = 0x0020_8000;
        gpu.fb_flush = 1;
        assert_eq!(
            issue_mmu_replay(&mut gpu, None, ReplayType::Start),
            Err(NvStatus(0x65))
        );
    }

    #[test]
    fn replay_timeout_retains_pending_work_and_preserves_partial_progress() {
        struct MixedMapper;
        impl FaultPageMapper for MixedMapper {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == 0x7000_0000 {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x0000_0001_0000_0000,
                    }
                } else {
                    FaultMapResult::Cancel
                }
            }
        }

        // Case 1: FIFO timeout before REPLAY_START retains pending_replay_start and retries cleanly.
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state
            .enable(&mut gpu, 0x0000_0001_2000_0000, 8, true)
            .unwrap();
        let mut ring = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        ring[0] = make_pkt(0x10_0000, 0x7000_0000, 2, 0x0, true);
        gpu.put = 1;
        // Stall FIFO space so REPLAY_START times out after GET advanced.
        gpu.inv_status = 0x0000_8000;
        let mut mapper = MixedMapper;
        assert_eq!(
            ring_state.service_batch(&mut gpu, &mut ring, &mut scratch, &mut mapper),
            Err(NvStatus(0x65))
        );
        assert!(ring_state.pending_replay_start);
        assert_eq!(ring_state.total_replays, 0);
        // Even with empty ring (GET == PUT), has_pending_faults must stay true.
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &ring), Ok(true));
        // Once FIFO recovers, next service_batch retries REPLAY_START and clears pending state.
        gpu.inv_status = 0x0020_8000;
        let sum = ring_state
            .service_batch(&mut gpu, &mut ring, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(sum.replay_issued, ReplayType::Start);
        assert!(!ring_state.pending_replay_start);
        assert_eq!(ring_state.total_replays, 1);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &ring), Ok(false));

        // Case 2: Mixed batch where Start succeeds and follow-up CancelGlobal times out:
        // partial progress (Start) is preserved and only CancelGlobal is retried.
        struct FailSecondReplayIo {
            inner: MockGpu,
            triggers_seen: u32,
            fail_second: bool,
        }
        impl RegisterIo for FailSecondReplayIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == MMU_INVALIDATE_STATUS && self.fail_second && self.triggers_seen >= 1 {
                    return Ok(0x0000_8000); // FIFO stalled for second replay
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == MMU_INVALIDATE {
                    self.triggers_seen += 1;
                }
                self.inner.write32(offset, value)
            }
        }
        let mut io2 = FailSecondReplayIo {
            inner: MockGpu::new(),
            triggers_seen: 0,
            fail_second: true,
        };
        let mut ring_state2 = ReplayableFaultRing::new();
        ring_state2
            .enable(&mut io2, 0x0000_0001_2000_0000, 8, true)
            .unwrap();
        let mut ring2 = [[0u32; 8]; 8];
        ring2[0] = make_pkt(0x10_0000, 0x7000_0000, 2, 0x0, true); // mapped
        ring2[1] = make_pkt(0x10_0000, 0x8000_0000, 2, 0x0, true); // cancelled
        io2.inner.put = 2;
        assert_eq!(
            ring_state2.service_batch(&mut io2, &mut ring2, &mut scratch, &mut mapper),
            Err(NvStatus(0x65))
        );
        // Start succeeded (total_replays == 1, pending_replay_start == false), only CancelGlobal pending.
        assert_eq!(ring_state2.total_replays, 1);
        assert_eq!(ring_state2.total_cancels, 0);
        assert!(!ring_state2.pending_replay_start);
        assert!(ring_state2.pending_cancel_global);
        assert_eq!(ring_state2.pending_cancel_count, 1);
        assert_eq!(
            ring_state2
                .pending_first_cancelled
                .map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x8000_0000))
        );
        assert_eq!(ring_state2.has_pending_faults(&mut io2, &ring2), Ok(true));
        // Unblock FIFO -> empty-ring retry issues ONLY CancelGlobal and delivers the retained
        // fatal-fault identity + cancel count so RC recovery can notify the faulting channel.
        io2.fail_second = false;
        let sum2 = ring_state2
            .service_batch(&mut io2, &mut ring2, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(sum2.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(sum2.cancelled, 1);
        assert_eq!(
            sum2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x8000_0000))
        );
        assert_eq!(ring_state2.total_replays, 1);
        assert_eq!(ring_state2.total_cancels, 1);
        assert_eq!(io2.triggers_seen, 2);
        assert!(!ring_state2.pending_cancel_global);
        assert_eq!(ring_state2.pending_cancel_count, 0);
        assert!(ring_state2.pending_first_cancelled.is_none());
        assert_eq!(ring_state2.has_pending_faults(&mut io2, &ring2), Ok(false));
    }

    /// Two processes map managed memory at the same VA on one GPU. A fault of A's
    /// channel must take A's range, not the first one in the table.
    #[test]
    fn a_fault_takes_the_range_of_its_own_channel() {
        const A: usize = 0xa000;
        const B: usize = 0xb000;
        let both = [(1u32, B), (2, A)];
        assert_eq!(pick_fault_range(both, Some(A)), Some(2));
        assert_eq!(pick_fault_range(both, Some(B)), Some(1));
        // A has no range at this VA: the fault is not B's to service.
        assert_eq!(pick_fault_range([(1u32, B)], Some(A)), None);
        // owner 0 matches any owner
        assert_eq!(pick_fault_range([(1u32, B), (3, 0)], Some(A)), Some(3));
        // unknown channel: one owner is safe, two is not
        assert_eq!(pick_fault_range([(1u32, B)], None), Some(1));
        assert_eq!(pick_fault_range([(1u32, B), (4, B)], None), Some(1));
        assert_eq!(pick_fault_range(both, None), None);
        assert_eq!(
            pick_fault_range(core::iter::empty::<(u32, usize)>(), None),
            None
        );
    }

    #[test]
    fn service_batch_retains_all_cancelled_channels_across_retry_and_backpressure() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        // Case 1: Two distinct channels cancel in one batch, and CancelGlobal times out once.
        // Both identities must survive the timeout and drain one by one with only ONE hardware
        // REPLAY_CANCEL_GLOBAL after recovery.
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 32, false).unwrap();
        let mut buf = [[0u32; 8]; 32];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0x0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0x0, true);
        gpu.put = 2;
        gpu.inv_status = 0x0000_8000; // FIFO stalled -> CancelGlobal times out

        let mut scratch = [CoalescedFault::empty(); 32];
        let mut mapper = RejectAll;
        assert_eq!(
            ring_state.service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper),
            Err(NvStatus(0x65))
        );
        assert!(ring_state.pending_cancel_global);
        assert_eq!(ring_state.pending_cancel_count, 2);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));

        gpu.inv_status = 0x0020_8000;
        gpu.writes.clear();
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(s1.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(s1.cancelled, 2);
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));

        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(s2.replay_issued, ReplayType::None);
        assert_eq!(s2.cancelled, 0);
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
        assert_eq!(
            gpu.writes
                .iter()
                .filter(|&&(reg, val)| reg == MMU_INVALIDATE && val == 0x8000_00e3)
                .count(),
            1
        );

        // Case 2: More distinct faulting channels than queue capacity (20 > 16).
        // Backpressure stops fetching at 16 so the remaining 4 stay untouched in the hardware
        // ring until recovery drains slots — all 20 distinct identities reach recovery.
        let mut gpu2 = MockGpu::new();
        let mut ring2 = ReplayableFaultRing::new();
        ring2.enable(&mut gpu2, 0x6000_0000, 32, false).unwrap();
        let mut buf2 = [[0u32; 8]; 32];
        for (i, slot) in buf2.iter_mut().enumerate().take(20) {
            *slot = make_pkt(
                ((i + 1) as u64) << 16,
                0x9000_0000 + ((i as u64) << 12),
                1,
                0,
                true,
            );
        }
        gpu2.put = 20;

        let mut recovered = std::vec::Vec::new();
        while ring2.has_pending_faults(&mut gpu2, &buf2).unwrap() {
            let s = ring2
                .service_batch(&mut gpu2, &mut buf2, &mut scratch, &mut mapper)
                .unwrap();
            if let Some(f) = s.first_cancelled {
                recovered.push(f.inst_ptr);
            }
        }
        let expected: std::vec::Vec<u64> = (1..=20u64).map(|i| i << 16).collect();
        assert_eq!(recovered, expected);
    }

    #[test]
    fn cancelled_queue_dedup_includes_page_va_and_invalidation_preserves_va() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        // Same channel, two distinct fault addresses + one exact duplicate + a second channel.
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x10_0000, 0x7000_1000, 1, 0, true);
        buf[2] = make_pkt(0x10_0000, 0x7000_1000, 1, 0, true);
        buf[3] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.put = 4;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );

        // Freeing channel 0x10_0000 invalidates its remaining queued entry's inst_ptr -> 0
        // while preserving page_va and leaving channel 0x20_0000 untouched.
        ring_state.invalidate_cancelled_inst(0x10_0000);
        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0, 0x7000_1000))
        );
        let s3 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s3.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
    }

    #[test]
    fn non_delivering_pass_still_maps_new_faults_while_keeping_ready_cancelled() {
        struct MapAddr {
            ok_va: u64,
        }
        impl FaultPageMapper for MapAddr {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == self.ok_va {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x3000_0000,
                    }
                } else {
                    FaultMapResult::Cancel
                }
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        gpu.put = 1;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = MapAddr { ok_va: 0x9000_0000 };
        // Non-delivering pass cancels and flushes buf[0], keeping it ready in the queue.
        let s1 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s1.cancelled, 1);
        assert!(s1.first_cancelled.is_none());
        assert!(ring_state.has_ready_cancelled());

        // New serviceable fault arrives while buf[0] is still queued as ready.
        // A second non-delivering pass MUST still fetch, map, and replay the serviceable fault.
        buf[1] = make_pkt(0x30_0000, 0x9000_0000, 2, 0, true);
        gpu.put = 2;
        let s2 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s2.raw_fetched, 1);
        assert_eq!(s2.pages_mapped, 1);
        assert_eq!(s2.replay_issued, ReplayType::Start);
        assert!(s2.first_cancelled.is_none());
        assert!(ring_state.has_ready_cancelled());

        // Next delivering pass drains the queued cancelled identity cleanly.
        let s3 = ring_state
            .service_batch_with_cancel_delivery(&mut gpu, &mut buf, &mut scratch, &mut mapper, true)
            .unwrap();
        assert_eq!(
            s3.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(!ring_state.has_ready_cancelled());
    }

    #[test]
    fn ready_cancelled_delivery_is_not_blocked_by_later_flush_error() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        gpu.put = 1;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        // Pass 1 (non-delivering): A completes CancelGlobal and sits ready in the queue.
        let s1 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s1.cancelled, 1);
        assert!(s1.first_cancelled.is_none());
        assert!(ring_state.has_ready_cancelled());

        // Pass 2 (delivering): new fault B arrives while hardware FIFO is stalled so B's
        // CancelGlobal times out. Already-ready A must STILL be delivered while B remains
        // retained for retry on the next pass.
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.put = 2;
        gpu.inv_status = 0x0000_8000; // FIFO stalled -> CancelGlobal times out
        let s2 = ring_state
            .service_batch_with_cancel_delivery(&mut gpu, &mut buf, &mut scratch, &mut mapper, true)
            .unwrap();
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());

        // Once no already-ready identity remains, a still-stalled flush surfaces the error.
        assert_eq!(
            ring_state.service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                true
            ),
            Err(NvStatus(0x65))
        );

        // When hardware recovers, B flushes and delivers cleanly.
        gpu.inv_status = 0x0020_8000;
        let s3 = ring_state
            .service_batch_with_cancel_delivery(&mut gpu, &mut buf, &mut scratch, &mut mapper, true)
            .unwrap();
        assert_eq!(s3.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(
            s3.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
    }

    #[test]
    fn invalidate_unread_ring_inst_scrubs_backpressured_packet_attribution() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 32, false).unwrap();
        let mut buf = [[0u32; 8]; 32];
        let total = MAX_QUEUED_CANCELLED_FAULTS + 2;
        for (i, slot) in buf.iter_mut().enumerate().take(total) {
            *slot = make_pkt(
                0x10_0000 + ((i as u64) << 12),
                0x7000_0000 + ((i as u64) << 12),
                1,
                0,
                true,
            );
        }
        gpu.put = total as u32;

        let mut scratch = [CoalescedFault::empty(); 32];
        let mut mapper = RejectAll;
        // First pass consumes MAX_QUEUED_CANCELLED_FAULTS entries and leaves entries 16 & 17
        // unread in the hardware ring under backpressure.
        let s1 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s1.raw_fetched, MAX_QUEUED_CANCELLED_FAULTS as u32);
        assert_eq!(ring_state.free_cancel_slots(), 0);

        // Channel 16 retires while its packet is still unread in the hardware ring.
        let retired_inst = 0x10_0000 + ((MAX_QUEUED_CANCELLED_FAULTS as u64) << 12);
        let retired_va = 0x7000_0000 + ((MAX_QUEUED_CANCELLED_FAULTS as u64) << 12);
        let live_inst = 0x10_0000 + (((MAX_QUEUED_CANCELLED_FAULTS + 1) as u64) << 12);
        let live_va = 0x7000_0000 + (((MAX_QUEUED_CANCELLED_FAULTS + 1) as u64) << 12);
        ring_state.invalidate_cancelled_inst(retired_inst);
        ring_state.invalidate_unread_ring_inst(&mut buf, retired_inst);

        // Drain the other 17 cancelled identities; the scrubbed packet of retired channel 16 is
        // consumed without a report, while unread live channel 17 keeps its full inst_ptr.
        let mut drained = std::vec::Vec::new();
        while ring_state.has_pending_faults(&mut gpu, &buf).unwrap() {
            let s = ring_state
                .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
                .unwrap();
            if let Some(f) = s.first_cancelled {
                drained.push((f.inst_ptr, f.page_va));
            }
        }
        assert_eq!(drained.len(), total - 1);
        assert!(!drained.iter().any(|&(_, va)| va == retired_va));
        assert!(!drained.iter().any(|&(inst, _)| inst == retired_inst));
        assert!(drained.contains(&(live_inst, live_va)));
    }

    #[test]
    fn invalidate_unread_ring_inst_marks_nonfatal_packet_fatal_so_mapper_is_never_called() {
        struct PanicOnRetiredVa {
            forbidden_va: u64,
            mapped_calls: u32,
        }
        impl FaultPageMapper for PanicOnRetiredVa {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                assert_ne!(
                    fault.page_va, self.forbidden_va,
                    "scrubbed packet from a retired channel must never reach FaultPageMapper"
                );
                self.mapped_calls += 1;
                FaultMapResult::Mapped {
                    pdb_phys: 0x3000_0000,
                }
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        let retired_inst = 0x10_0000;
        let retired_va = 0x7000_0000;
        let other_inst = 0x20_0000;
        let other_va = 0x8000_0000;
        // Both entries are nonfatal (fault_type = 2, PTE fault).
        buf[0] = make_pkt(retired_inst, retired_va, 2, 0, true);
        buf[1] = make_pkt(other_inst, other_va, 2, 0, true);
        gpu.put = 2;

        // Retire `retired_inst` before the batch is fetched.
        ring_state.invalidate_unread_ring_inst(&mut buf, retired_inst);

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = PanicOnRetiredVa {
            forbidden_va: retired_va,
            mapped_calls: 0,
        };
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(mapper.mapped_calls, 1);
        assert_eq!(s.pages_mapped, 1);
        assert_eq!(s.cancelled, 0);
        assert!(s.first_cancelled.is_none());
    }

    /// #2719: a crashed channel leaves many unread packets. Once its instance block is freed they
    /// must drain without `REPLAY_CANCEL_GLOBAL`, which would cancel the faults of other contexts.
    #[test]
    fn scrubbed_packets_drain_without_a_global_cancel() {
        struct MapAll;
        impl FaultPageMapper for MapAll {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                assert_ne!(fault.inst_ptr, 0);
                FaultMapResult::Mapped {
                    pdb_phys: 0x3000_0000,
                }
            }
        }

        const CRASHED: usize = 3 * MAX_QUEUED_CANCELLED_FAULTS;
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 64, false).unwrap();
        let mut buf = [[0u32; 8]; 64];
        let crashed_inst = 0x10_0000;
        for (i, slot) in buf.iter_mut().enumerate().take(CRASHED) {
            *slot = make_pkt(crashed_inst, 0x7000_0000 + ((i as u64) << 12), 2, 0, true);
        }
        // Another context's serviceable fault is behind them.
        buf[CRASHED] = make_pkt(0x20_0000, 0x8000_0000, 2, 0, true);
        gpu.put = CRASHED as u32 + 1;
        ring_state.invalidate_unread_ring_inst(&mut buf, crashed_inst);

        let mut scratch = [CoalescedFault::empty(); 32];
        let (mut raw, mut mapped) = (0, 0);
        while ring_state.has_pending_faults(&mut gpu, &buf).unwrap() {
            let s = ring_state
                .service_batch(&mut gpu, &mut buf, &mut scratch, &mut MapAll)
                .unwrap();
            assert_ne!(s.raw_fetched, 0);
            assert_eq!(s.cancelled, 0);
            assert!(s.first_cancelled.is_none());
            assert_eq!(s.replay_issued, ReplayType::Start);
            raw += s.raw_fetched;
            mapped += s.pages_mapped;
        }
        assert_eq!(raw, CRASHED as u32 + 1);
        assert_eq!(mapped, 1);
        assert_eq!(ring_state.total_cancels, 0);
    }

    #[test]
    fn unscrubbed_fatal_packet_with_instance_zero_is_still_cancelled() {
        struct NoMap;
        impl FaultPageMapper for NoMap {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                panic!("a fatal packet must not reach the mapper");
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        // fault_type = 3 (VA_LIMIT_VIOLATION), which the scrub never writes.
        buf[0] = make_pkt(0, 0x7000_0000, 3, 0, true);
        gpu.put = 1;

        let mut scratch = [CoalescedFault::empty(); 8];
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut NoMap)
            .unwrap();
        assert_eq!(s.cancelled, 1);
        assert_eq!(s.first_cancelled.map(|f| f.page_va), Some(0x7000_0000));
        assert_eq!(s.replay_issued, ReplayType::CancelGlobal);
    }

    #[test]
    fn write_get_failure_retains_fetched_cancelled_identities_and_retries_get_sync() {
        struct FailGetWriteGpu {
            inner: MockGpu,
            fail_get_writes: u32,
        }
        impl RegisterIo for FailGetWriteGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FAULT_BUFFER_GET && self.fail_get_writes > 0 {
                    self.fail_get_writes -= 1;
                    return Err(NvStatus(0x65));
                }
                self.inner.write32(offset, value)
            }
        }
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = FailGetWriteGpu {
            inner: MockGpu::new(),
            fail_get_writes: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        // Fail both the fetch write_get and the immediate retry inside finish_service_flush.
        gpu.fail_get_writes = 2;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(s1.raw_fetched, 2);
        assert_eq!(s1.cancelled, 2);
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(ring_state.pending_get_sync);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));

        // Next pass retries hardware GET sync and delivers the second retained identity.
        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert!(!ring_state.pending_get_sync);
        assert_eq!(gpu.inner.get, 2);
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
    }

    /// [`MockGpu`] whose PUT reads fail while `fail_put_reads`.
    /// A GPU whose PUT reads or GET writes can be made to fail.
    struct FlakyCursorGpu {
        inner: MockGpu,
        fail_put_reads: bool,
        fail_get_writes: bool,
    }

    impl FlakyCursorGpu {
        fn new() -> Self {
            Self {
                inner: MockGpu::new(),
                fail_put_reads: false,
                fail_get_writes: false,
            }
        }
    }

    impl RegisterIo for FlakyCursorGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == FAULT_BUFFER_PUT && self.fail_put_reads {
                return Err(NvStatus(0x65));
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == FAULT_BUFFER_GET && self.fail_get_writes {
                return Err(NvStatus(0x65));
            }
            self.inner.write32(offset, value)
        }
    }

    /// Every fault cancelled.
    struct RejectAll;

    impl FaultPageMapper for RejectAll {
        fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
            FaultMapResult::Cancel
        }
    }

    #[test]
    fn read_put_failure_still_delivers_ready_cancelled_and_preserves_unfinished_work() {
        let mut gpu = FlakyCursorGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert_eq!(ring_state.cached_get, ring_state.cached_put);
        assert!(ring_state.has_ready_cancelled());

        // Even if hardware PUT reads now fail AND pending_get_sync is set, the already-flushed
        // second cancelled identity is still delivered while unfinished MMU work stays retained.
        ring_state.pending_get_sync = true;
        gpu.fail_put_reads = true;
        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert!(ring_state.pending_get_sync);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));
    }

    /// A give-back whose PUT read fails keeps the resync owed; the one that succeeds takes the other servicer's
    /// cursors, and the cancelled identity this servicer queued before the handover is still owed to RC recovery.
    #[test]
    fn a_failed_resync_stays_owed_and_keeps_the_queued_cancels() {
        let mut gpu = FlakyCursorGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 16];
        ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert!(
            ring_state.has_ready_cancelled(),
            "the second identity waits for RC recovery"
        );
        // the other servicer consumed 2..5; the GPU wrote two more
        gpu.inner.get = 5;
        gpu.inner.put = 7;
        gpu.fail_put_reads = true;
        assert!(ring_state.resync(&mut gpu).is_err());
        assert!(ring_state.needs_resync);
        gpu.fail_put_reads = false;
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.needs_resync);
        assert_eq!((ring_state.cached_get, ring_state.cached_put), (5, 7));
        assert!(ring_state.has_ready_cancelled());
    }

    /// Two packets consumed and cancelled here, the second identity still queued for RC recovery.
    fn ring_with_a_queued_cancel(
        gpu: &mut FlakyCursorGpu,
        buf: &mut [[u32; 8]; 16],
    ) -> ReplayableFaultRing {
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 16];
        ring_state
            .service_batch(gpu, buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert!(ring_state.has_ready_cancelled());
        ring_state
    }

    /// A give-back reading an all-ones word or a cursor outside the ring keeps the resync owed; GET 5 and PUT 7 then
    /// complete it.
    #[test]
    fn a_resync_refuses_cursors_that_are_not_in_the_ring() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_a_queued_cancel(&mut gpu, &mut buf);
        for (get, put) in [(u32::MAX, 7), (5, u32::MAX), (16, 7), (5, 16)] {
            gpu.inner.get = get;
            gpu.inner.put = put;
            assert!(ring_state.resync(&mut gpu).is_err());
            assert!(ring_state.needs_resync);
            assert_eq!((ring_state.cached_get, ring_state.cached_put), (2, 2));
        }
        gpu.inner.get = 5;
        gpu.inner.put = 7;
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.needs_resync);
        assert_eq!((ring_state.cached_get, ring_state.cached_put), (5, 7));
    }

    /// While the resync is owed, a cancel the hardware already completed still goes to RC recovery, without a
    /// register access; with delivery off it stays queued.
    #[test]
    fn a_ready_cancel_is_delivered_while_the_resync_is_owed() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_a_queued_cancel(&mut gpu, &mut buf);
        gpu.fail_put_reads = true;
        assert!(ring_state.resync(&mut gpu).is_err());
        assert_eq!(ring_state.take_ready_cancelled(false), None);
        gpu.inner.writes.clear();
        let summary = ring_state.take_ready_cancelled(true).unwrap();
        assert_eq!(
            summary.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(summary.replay_issued, ReplayType::None);
        assert!(gpu.inner.writes.is_empty());
        assert_eq!(ring_state.take_ready_cancelled(true), None);
    }

    /// The hand-over writes the GET still owed. When even that fails, a give-back that finds GET where this servicer
    /// left it keeps the write (the slots behind it were consumed here); one that finds GET moved takes the other
    /// servicer's. Nothing has to be read at the hand-over for that.
    #[test]
    fn an_owed_get_write_is_kept_only_while_get_has_not_moved() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_a_queued_cancel(&mut gpu, &mut buf);
        // the GET write of that pass did not commit: the hardware still points at slot 0
        gpu.inner.get = 0;
        ring_state.hw_get = 0;
        ring_state.pending_get_sync = true;
        let owed = ring_state;
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!((gpu.inner.get, ring_state.hw_get), (2, 2));
        assert!(!ring_state.pending_get_sync);

        for (moved_to, kept) in [(0, true), (4, false)] {
            let mut ring_state = owed;
            gpu.inner.get = 0;
            gpu.inner.put = 4;
            gpu.fail_get_writes = true;
            assert!(
                ring_state.hand_over(&mut gpu).is_err(),
                "the take is refused"
            );
            assert!(ring_state.pending_get_sync);
            gpu.fail_get_writes = false;
            gpu.inner.get = moved_to;
            ring_state.resync(&mut gpu).unwrap();
            assert_eq!(ring_state.pending_get_sync, kept);
            assert_eq!(ring_state.cached_get, if kept { 2 } else { 4 });
            assert_eq!(ring_state.hw_get, moved_to);
        }
    }

    /// Counts the `REPLAY_CANCEL_GLOBAL` commands written.
    fn cancels(gpu: &FlakyCursorGpu) -> usize {
        gpu.inner
            .writes
            .iter()
            .filter(|&&(reg, val)| reg == MMU_INVALIDATE && val == 0x8000_00e3)
            .count()
    }

    /// Two packets consumed and found fatal here, and their cancel timed out: it is still owed, the identities wait
    /// for it.
    fn ring_with_an_owed_cancel(
        gpu: &mut FlakyCursorGpu,
        buf: &mut [[u32; 8]; 16],
    ) -> ReplayableFaultRing {
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        gpu.inner.inv_status = 0x0000_8000; // FIFO stalled: the cancel times out
        let mut scratch = [CoalescedFault::empty(); 16];
        assert!(ring_state
            .service_batch(gpu, buf, &mut scratch, &mut RejectAll)
            .is_err());
        gpu.inner.inv_status = 0x0020_8001;
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());
        ring_state
    }

    /// The hand-over issues no cancel still owed, even with the MMU ready for it: a global cancel at the take could
    /// hit faults the other servicer has to answer. It is not issued after the give-back either: a replay goes in its
    /// place, and its identities are dropped, since RC recovery is told only of a completed cancel. The accesses
    /// that are still fatal fault again, and those are cancelled here and then go to RC recovery.
    #[test]
    fn a_cancel_left_from_before_the_hand_over_becomes_a_replay() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_an_owed_cancel(&mut gpu, &mut buf);

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!(cancels(&gpu), 0);
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());
        gpu.inner.writes.clear();
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.pending_cancel_global);
        assert!(ring_state.pending_replay_start);
        let mut scratch = [CoalescedFault::empty(); 16];
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert_eq!(s.replay_issued, ReplayType::Start);
        assert!(s.first_cancelled.is_none(), "no cancel completed for them");
        assert!(!ring_state.has_ready_cancelled());
        assert!(ring_state.take_ready_cancelled(true).is_none());
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
        assert_eq!(cancels(&gpu), 0);

        // the replay finds the second access still fatal: it faults again, is cancelled here, and only then is it
        // handed to RC recovery
        let at = ring_state.cached_get as usize;
        buf[at] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = ring_state.cached_get + 1;
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert_eq!(cancels(&gpu), 1);
        assert_eq!(
            s.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
    }

    /// A cancel the MMU acknowledged took effect even though the FB flush after it failed: at the give-back its
    /// identities go to RC recovery (the accesses it removed fault no more, nothing else would report them), and it is
    /// not issued again. An identity queued after the acknowledgement was not covered by it and is dropped.
    #[test]
    fn an_acknowledged_cancel_whose_flush_failed_hands_rc_its_identities() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        gpu.inner.fb_flush = 1; // acknowledged, then the flush never drains
        let mut scratch = [CoalescedFault::empty(); 16];
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .is_err());
        assert_eq!(cancels(&gpu), 1);
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());

        // a later fatal fault whose cancel does not reach the MMU
        gpu.inner.fb_flush = 0;
        gpu.inner.inv_status = 0x0000_8000;
        let at = ring_state.cached_get as usize;
        buf[at] = make_pkt(0x30_0000, 0x9000_0000, 1, 0, true);
        gpu.inner.put = ring_state.cached_get + 1;
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .is_err());
        gpu.inner.inv_status = 0x0020_8001;

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        ring_state.resync(&mut gpu).unwrap();
        assert_eq!(
            cancels(&gpu),
            0,
            "not issued again after the ownership changed"
        );
        assert!(!ring_state.pending_cancel_global);
        let mut handed = Vec::new();
        while let Some(s) = ring_state.take_ready_cancelled(true) {
            let f = s.first_cancelled.unwrap();
            handed.push((f.inst_ptr, f.page_va));
        }
        assert_eq!(handed, [(0x10_0000, 0x7000_0000), (0x20_0000, 0x8000_0000)]);
        assert_eq!(ring_state.free_cancel_slots(), MAX_QUEUED_CANCELLED_FAULTS);
    }

    /// An identity the queue held when the cancel was acknowledged, and that RC recovery got while the FB flush after
    /// it was failing, is not handed on a second time, neither at the give-back, however often the flush failed before
    /// it, nor by a flush that completes: only an identity no queue slot held then is restored there.
    #[test]
    fn a_delivered_identity_is_not_restored_after_an_acknowledged_cancel() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 1];
        // the first packet is cancelled and its identity kept ready, not delivered
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut RejectAll,
                false,
            )
            .unwrap();
        assert!(ring_state.has_ready_cancelled());

        // the second has the same identity: the queue holds it already; its cancel is acknowledged, the flush fails,
        // and the ready identity goes to RC recovery
        gpu.inner.fb_flush = 1;
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert_eq!(
            s.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(ring_state.pending_cancel_global);

        // the flush completes: the cancel is done, with no identity left to hand on
        let mut completed = ring_state;
        gpu.inner.fb_flush = 0;
        let s = completed
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert!(!completed.pending_cancel_global && s.first_cancelled.is_none());

        // or it fails again, with the identity in no queue slot any more, and the ring is given back
        gpu.inner.fb_flush = 1;
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .is_err());
        gpu.inner.fb_flush = 0;
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.pending_cancel_global);
        assert!(
            ring_state.take_ready_cancelled(true).is_none(),
            "delivered once already"
        );
        assert_eq!(ring_state.free_cancel_slots(), MAX_QUEUED_CANCELLED_FAULTS);
    }

    /// The hand-over issues a replay still owed, and only that: the cancel owed with it waits for the give-back.
    #[test]
    fn the_hand_over_issues_an_owed_replay_but_not_the_owed_cancel() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_an_owed_cancel(&mut gpu, &mut buf);
        ring_state.record_pending_replay_pdb(None, true);
        ring_state.pending_replay_start = true;
        let replays = ring_state.total_replays;

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!(ring_state.total_replays, replays + 1);
        assert!(!ring_state.pending_replay_start);
        assert_eq!(cancels(&gpu), 0);
        assert!(ring_state.pending_cancel_global);

        // a replay that cannot be issued refuses the take, like an owed GET, and stays owed
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut stalled = ring_with_an_owed_cancel(&mut gpu, &mut buf);
        stalled.record_pending_replay_pdb(None, true);
        stalled.pending_replay_start = true;
        gpu.inner.inv_status = 0x0000_8000;
        assert!(stalled.hand_over(&mut gpu).is_err());
        assert!(stalled.pending_replay_start && stalled.pending_cancel_global);
        // once the MMU takes it again, the next take issues it and goes through
        gpu.inner.inv_status = 0x0020_8001;
        assert_eq!(stalled.hand_over(&mut gpu), Ok(()));
        assert!(!stalled.pending_replay_start && stalled.pending_cancel_global);
    }

    /// A second take while the first give-back is still unsettled writes no GET and issues no cancel: both are from
    /// before the first hand-over. The give-back that then succeeds takes the GET stock moved to, and the owed cancel
    /// becomes a replay. (The kernel refuses a first take whose GET write fails, so a GET is not owed across a
    /// hand-over there; the ring keeps the guard on its own.)
    #[test]
    fn a_take_before_the_give_back_settled_issues_nothing_owed() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_an_owed_cancel(&mut gpu, &mut buf);
        // the GET write did not commit either
        let consumed_to = ring_state.cached_get;
        gpu.inner.get = 0;
        ring_state.hw_get = 0;
        ring_state.pending_get_sync = true;

        gpu.fail_get_writes = true;
        gpu.inner.inv_status = 0x0000_8000;
        assert!(ring_state.hand_over(&mut gpu).is_err());
        assert!(ring_state.pending_get_sync && ring_state.pending_cancel_global);
        // stock serviced the ring up to 3; the give-back cannot read PUT
        gpu.fail_get_writes = false;
        gpu.inner.inv_status = 0x0020_8001;
        gpu.inner.get = 3;
        gpu.inner.put = 4;
        gpu.fail_put_reads = true;
        assert!(ring_state.resync(&mut gpu).is_err());
        assert!(ring_state.needs_resync);

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!(gpu.inner.get, 3, "GET is not moved back");
        assert_eq!(cancels(&gpu), 0);
        assert!(ring_state.pending_get_sync && ring_state.pending_cancel_global);
        assert_eq!(ring_state.cached_get, consumed_to);

        gpu.fail_put_reads = false;
        ring_state.resync(&mut gpu).unwrap();
        assert_eq!((ring_state.cached_get, ring_state.cached_put), (3, 4));
        assert!(!ring_state.pending_get_sync && !ring_state.pending_cancel_global);
        assert!(ring_state.pending_replay_start);
        assert!(
            !ring_state.has_ready_cancelled(),
            "the abandoned cancel's identities are dropped"
        );
        assert_eq!(cancels(&gpu), 0);
    }
}
