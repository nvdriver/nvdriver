//! Shared NvDisplay `v03_00+` (Volta–Blackwell) 64 KiB Display Instance Memory
//! (`NV_PDISP_FE_INST_MEM0/1`), 10-bit hash table, and 5-dword ContextDMA descriptor
//! encoders.
//!
//! Verified bit-for-bit against `[BIN-580]` R580 `nv-kernel.o_binary`:
//! - `_nv025116rm` (`instmemStateLoad_v03_00`): `0x610010` (`INST_MEM0`), `0x610014` (`INST_MEM1`)
//! - `_nv037483rm` / `_nv037480rm` / `_nv037489rm`: 64 KiB total, 8 KiB (`1024 * 8 B`) hash table,
//!   56 KiB ContextDMA object region (`inst_32b_idx` in `0x100..=0x7FF`, 32-byte stride)
//! - `_nv037486rm`: exact 10-bit `instmemHashFunc_v03_00`
//! - `_nv037477rm`: 2-dword hash table entry (`word0 = h_ctxdma`, `word1 = client | idx<<14 | chn<<25`)
//! - `_nv037469rm`: 5-dword ContextDMA descriptor (`target | rw | block_linear`, 256 B base/end)

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

const NV_ERR_GPU_IS_LOST: NvStatus = NvStatus(0x0f);
const NV_ERR_INVALID_STATE: NvStatus = NvStatus(0x40);

/// Total size of NvDisplay `v03_00+` instance memory (64 KiB, `_nv037483rm`).
pub const INSTMEM_SIZE_BYTES: u64 = 0x1_0000;
/// Required physical alignment of instance memory (64 KiB, `_nv025116rm`).
pub const INSTMEM_ALIGN_BYTES: u64 = 0x1_0000;
/// Hash table byte offset within instance memory.
pub const HASH_TABLE_BASE: u64 = 0x0000;
/// Hash table byte size (8 KiB = 1024 entries x 8 bytes, `_nv037480rm`).
pub const HASH_TABLE_SIZE_BYTES: u64 = 0x2000;
/// Number of 8-byte slots in the `v03_00` hash table.
pub const HASH_TABLE_ENTRIES: usize = 1024;
/// Byte width of one hash table entry (2 dwords).
pub const HASH_ENTRY_BYTES: u64 = 8;
/// 10-bit hash index mask (`0..1024`).
pub const HASH_MASK: u32 = 0x3ff;

/// Start offset of ContextDMA descriptors inside instance memory (`0x2000..0xFFFF`).
pub const CTXDMA_AREA_BASE: u64 = 0x2000;
/// Log2 stride of ContextDMA slots in instance memory (32 bytes = `1 << 5`, `_nv037489rm`).
pub const CTXDMA_STRIDE_SHIFT: u32 = 5;
/// First valid 32-byte ContextDMA slot index (`0x100 << 5 == 0x2000`).
pub const INST_32B_IDX_MIN: u16 = 0x100;
/// Last valid 32-byte ContextDMA slot index (`0x7FF << 5 == 0xFFE0`).
pub const INST_32B_IDX_MAX: u16 = 0x7ff;
/// Exclusive upper bound of 32-byte ContextDMA slot indices (`0x800`).
pub const INST_32B_IDX_END: u16 = 0x800;
/// Total number of 32-byte ContextDMA descriptor slots (`0x700` = 1792).
pub const INST_32B_SLOTS: u16 = INST_32B_IDX_END - INST_32B_IDX_MIN;

/// `NV_PDISP_FE_INST_MEM0` (`0x0061_0010`): `[1:0] TARGET`, `[3] STATUS` (`_nv025116rm`).
pub const NV_PDISP_FE_INST_MEM0: u32 = 0x0061_0010;
/// `NV_PDISP_FE_INST_MEM1` (`0x0061_0014`): `[30:0] ADDR = (pa >> 16) & 0x7FFF_FFFF` (`_nv025116rm`).
pub const NV_PDISP_FE_INST_MEM1: u32 = 0x0061_0014;

/// `NV_PDISP_FE_INST_MEM0` status/target encodings (`[BIN-580]` `_nv025116rm`).
pub const INST_MEM0_STATUS_INVALID: u32 = 0x0;
pub const INST_MEM0_STATUS_VALID: u32 = 1 << 3;
pub const INST_MEM0_VALID_PHYS_NVM: u32 = INST_MEM0_STATUS_VALID | 0x1; // 0x9
pub const INST_MEM0_VALID_PHYS_PCI: u32 = INST_MEM0_STATUS_VALID | 0x2; // 0xA
pub const INST_MEM0_VALID_PHYS_PCI_COHERENT: u32 = INST_MEM0_STATUS_VALID | 0x3; // 0xB
pub const INST_MEM1_ADDR_MASK: u32 = 0x7fff_ffff;

/// `NV_UDISP_DMA_TARGET_NODE` / ContextDMA descriptor `w0` flags (`_nv037469rm`).
pub const CTXDMA_TARGET_PHYS_NVM: u32 = 0x1;
pub const CTXDMA_TARGET_PHYS_PCI: u32 = 0x2;
pub const CTXDMA_TARGET_PHYS_PCI_COHERENT: u32 = 0x3;
pub const CTXDMA_ACCESS_READ_WRITE: u32 = 1 << 2; // 0x4
pub const CTXDMA_KIND_BLOCK_LINEAR: u32 = 1 << 20; // 0x0010_0000

/// Physical memory aperture target for `NV_PDISP_FE_INST_MEM0` and ContextDMA descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum InstMemTarget {
    /// Video memory (`PHYS_NVM = 1`, `INST_MEM0 = 0x9`).
    PhysNvm = CTXDMA_TARGET_PHYS_NVM,
    /// Non-coherent system memory (`PHYS_PCI = 2`, `INST_MEM0 = 0xA`).
    PhysPci = CTXDMA_TARGET_PHYS_PCI,
    /// Coherent system memory (`PHYS_PCI_COHERENT = 3`, `INST_MEM0 = 0xB`).
    PhysPciCoherent = CTXDMA_TARGET_PHYS_PCI_COHERENT,
}

impl InstMemTarget {
    /// Encodes `NV_PDISP_FE_INST_MEM0` with `STATUS_VALID` set (`0x9` / `0xA` / `0xB`).
    #[inline]
    pub const fn inst_mem0_valid(self) -> u32 {
        INST_MEM0_STATUS_VALID | (self as u32)
    }

    /// Returns the 2-bit `TARGET_NODE` encoding used in ContextDMA descriptor `w0[1:0]`.
    #[inline]
    pub const fn raw(self) -> u32 {
        self as u32
    }

    /// Converts a raw 2-bit `TARGET_NODE` encoding (`1..=3`) into [`InstMemTarget`].
    #[inline]
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            CTXDMA_TARGET_PHYS_NVM => Some(Self::PhysNvm),
            CTXDMA_TARGET_PHYS_PCI => Some(Self::PhysPci),
            CTXDMA_TARGET_PHYS_PCI_COHERENT => Some(Self::PhysPciCoherent),
            _ => None,
        }
    }
}

/// Computes the exact 10-bit NvDisplay `v03_00+` instance memory hash table index
/// matching `[BIN-580]` `_nv037486rm` (`instmemHashFunc_v03_00`).
#[inline]
pub const fn hash_v0300(client: u32, h_ctxdma: u32, chn_num: u32) -> u32 {
    let d = ((client << 2) & 0x3fc) | (h_ctxdma >> 30);
    let c = ((chn_num << 6) & 0x3c0) | ((client >> 8) & 0x3f);
    let ch_hi = (chn_num >> 4) & 7;
    let x = ((h_ctxdma >> 20) ^ (h_ctxdma >> 10) ^ h_ctxdma) & HASH_MASK;
    (c ^ d ^ ch_hi ^ x) & HASH_MASK
}

/// Returns `true` if `inst_32b_idx` lies in the valid `v03_00` ContextDMA slot range
/// (`0x100..=0x7FF`, matching `_nv037489rm`: `((idx << 5) - 0x2000) <= 0xDFFE`).
#[inline]
pub const fn is_valid_inst_32b_idx(inst_32b_idx: u16) -> bool {
    inst_32b_idx >= INST_32B_IDX_MIN && inst_32b_idx <= INST_32B_IDX_MAX
}

/// Byte offset inside the 64 KiB instance memory for ContextDMA slot `inst_32b_idx`.
#[inline]
pub const fn descriptor_offset(inst_32b_idx: u16) -> u64 {
    (inst_32b_idx as u64) << CTXDMA_STRIDE_SHIFT
}

/// Byte offset inside the 64 KiB instance memory for hash table `slot` (`0..1024`).
#[inline]
pub const fn hash_slot_offset(slot: u32) -> u64 {
    ((slot & HASH_MASK) as u64) * HASH_ENTRY_BYTES
}

/// Encodes one 8-byte (2-dword) NvDisplay `v03_00` hash table entry (`[BIN-580]` `_nv037477rm`).
///
/// - `word0`: `h_ctxdma` (`HANDLE [31:0]`)
/// - `word1`: `(client & 0x3FFF) | ((inst_32b_idx << 14) & 0x01FF_C000) | (chn_num << 25)`
#[inline]
pub const fn encode_hash_entry(
    client: u32,
    h_ctxdma: u32,
    chn_num: u32,
    inst_32b_idx: u16,
) -> [u32; 2] {
    let word1 = (client & 0x3fff) | (((inst_32b_idx as u32) << 14) & 0x01ff_c000) | (chn_num << 25);
    [h_ctxdma, word1]
}

/// Encodes the 4 address-range dwords (`w1..=w4`) of a ContextDMA descriptor:
/// 256-byte granularity (`>> 8` low, `>> 40` high) for `[base_pa, end_pa]`.
#[inline]
pub const fn encode_ctxdma_addr_range(base_pa: u64, end_pa: u64) -> [u32; 4] {
    [
        (base_pa >> 8) as u32,
        (base_pa >> 40) as u32,
        (end_pa >> 8) as u32,
        (end_pa >> 40) as u32,
    ]
}

/// Decodes the 4 address-range dwords (`w1..=w4`) of a ContextDMA descriptor back to
/// `(base_pa, end_pa)` in bytes.
#[inline]
pub const fn decode_ctxdma_addr_range(words: [u32; 4]) -> (u64, u64) {
    let base = ((words[0] as u64) << 8) | ((words[1] as u64) << 40);
    let end = ((words[2] as u64) << 8) | ((words[3] as u64) << 40);
    (base, end)
}

/// Encodes a complete 5-dword (`0x14`-byte) NvDisplay `v03_00` ContextDMA descriptor
/// (`[BIN-580]` `_nv037469rm` `instmemCommitContextDma_v03_00`).
///
/// - `limit` is the inclusive byte offset (`size - 1`), so `end_pa = phys_addr + limit`.
/// - `target` is the 2-bit `TARGET_NODE` (`1 = PHYS_NVM`, `2 = PHYS_PCI`, `3 = PHYS_PCI_COHERENT`).
#[inline]
pub const fn encode_ctxdma_descriptor(
    phys_addr: u64,
    limit: u64,
    target: u32,
    block_linear: bool,
    read_only: bool,
) -> [u32; 5] {
    let end = phys_addr.saturating_add(limit);
    let w0 = (target & 0x3)
        | if !read_only {
            CTXDMA_ACCESS_READ_WRITE
        } else {
            0
        }
        | if block_linear {
            CTXDMA_KIND_BLOCK_LINEAR
        } else {
            0
        };
    let [w1, w2, w3, w4] = encode_ctxdma_addr_range(phys_addr, end);
    [w0, w1, w2, w3, w4]
}

/// Finds the next free 32-byte ContextDMA slot index in `0x100..0x800` using a 2048-bit
/// occupancy bitmap (`[u64; 32]`), advancing `next_hint` on success.
///
/// Does not mark the slot occupied until the caller commits the descriptor and calls
/// [`mark_inst_used`].
#[inline]
pub fn alloc_inst_32b_slot(inst_used: &[u64; 32], next_hint: &mut u16) -> Option<u16> {
    let mut cand = (*next_hint).max(INST_32B_IDX_MIN);
    for _ in 0..INST_32B_SLOTS {
        if cand >= INST_32B_IDX_END {
            cand = INST_32B_IDX_MIN;
        }
        let c = usize::from(cand);
        if (inst_used[c >> 6] & (1u64 << (c & 63))) == 0 {
            *next_hint = if cand + 1 >= INST_32B_IDX_END {
                INST_32B_IDX_MIN
            } else {
                cand + 1
            };
            return Some(cand);
        }
        cand = cand.wrapping_add(1);
    }
    None
}

/// Linearly probes the 1024-entry hash table occupancy bitmap (`[u64; 16]`) starting at
/// [`hash_v0300`]`(client, h_ctxdma, chn_num)` and returns the first free slot (`0..1024`).
#[inline]
pub fn probe_free_hash_slot(
    hash_used: &[u64; 16],
    client: u32,
    h_ctxdma: u32,
    chn_num: u32,
) -> Option<u32> {
    let base_hash = hash_v0300(client, h_ctxdma, chn_num);
    for probe in 0..(HASH_TABLE_ENTRIES as u32) {
        let s = ((base_hash + probe) & HASH_MASK) as usize;
        if (hash_used[s >> 6] & (1u64 << (s & 63))) == 0 {
            return Some(s as u32);
        }
    }
    None
}

/// Marks a ContextDMA 32-byte slot (`0x100..=0x7FF`) as occupied in `inst_used`.
#[inline]
pub fn mark_inst_used(inst_used: &mut [u64; 32], idx: u16) {
    let c = usize::from(idx);
    if (c >> 6) < inst_used.len() {
        inst_used[c >> 6] |= 1u64 << (c & 63);
    }
}

/// Marks a ContextDMA 32-byte slot (`0x100..=0x7FF`) as free in `inst_used`.
#[inline]
pub fn clear_inst_used(inst_used: &mut [u64; 32], idx: u16) {
    let c = usize::from(idx);
    if (c >> 6) < inst_used.len() {
        inst_used[c >> 6] &= !(1u64 << (c & 63));
    }
}

/// Marks a hash table slot (`0..1024`) as occupied in `hash_used`.
#[inline]
pub fn mark_hash_used(hash_used: &mut [u64; 16], slot: u32) {
    let s = (slot & HASH_MASK) as usize;
    hash_used[s >> 6] |= 1u64 << (s & 63);
}

/// Marks a hash table slot (`0..1024`) as free in `hash_used`.
#[inline]
pub fn clear_hash_used(hash_used: &mut [u64; 16], slot: u32) {
    let s = (slot & HASH_MASK) as usize;
    hash_used[s >> 6] &= !(1u64 << (s & 63));
}

/// Failure outcome for [`load_instmem_v0300_checked`], preserving stock write order while
/// distinguishing a clean installation failure from an unconfirmed `INST_MEM0` invalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstMemLoadError {
    /// Validation failed, `INST_MEM0` write failed, or `INST_MEM1` write failed and the
    /// rollback write clearing `INST_MEM0` to `INVALID` succeeded (no stale address active).
    Clean(NvStatus),
    /// `INST_MEM1` write failed (`addr_err`) AND the rollback write clearing `INST_MEM0`
    /// to `INVALID` also failed (`invalidate_err`); the prior `INST_MEM1` address may still
    /// be marked valid in hardware until recovery or a subsequent [`unload_instmem_v0300`].
    InvalidationFailed {
        addr_err: NvStatus,
        invalidate_err: NvStatus,
    },
}

impl InstMemLoadError {
    /// Converts this structured load error into an [`NvStatus`], reporting unconfirmed
    /// invalidation as `NvStatus::STATE_IN_USE` (or `NV_ERR_GPU_IS_LOST` `0x0f` if either
    /// register write reported GPU loss) so callers can distinguish it from a clean failure.
    #[inline]
    pub const fn into_status(self) -> NvStatus {
        match self {
            Self::Clean(e) => e,
            Self::InvalidationFailed {
                addr_err,
                invalidate_err,
            } => {
                if addr_err.0 == NV_ERR_GPU_IS_LOST.0 || invalidate_err.0 == NV_ERR_GPU_IS_LOST.0 {
                    NV_ERR_GPU_IS_LOST
                } else {
                    NvStatus::STATE_IN_USE
                }
            }
        }
    }
}

/// Validates a Volta `v03_00` display instance-memory physical address (`!= 0`, 64 KiB aligned,
/// fitting in the 47-bit `(pa >> 16) & 0x7FFF_FFFF` hardware field of `INST_MEM1`).
#[inline]
pub const fn validate_instmem_pa(instmem_pa: u64) -> Result<(), NvStatus> {
    if instmem_pa == 0
        || (instmem_pa & (INSTMEM_ALIGN_BYTES - 1)) != 0
        || (instmem_pa >> 16) > (INST_MEM1_ADDR_MASK as u64)
    {
        Err(NvStatus::INVALID_ARGUMENT)
    } else {
        Ok(())
    }
}

#[inline]
pub(crate) fn read32_checked(io: &mut impl RegisterIo, reg: u32) -> Result<u32, NvStatus> {
    let v = io.read32(reg)?;
    if is_pri_fault_word(v) {
        Err(NV_ERR_GPU_IS_LOST)
    } else {
        Ok(v)
    }
}

/// Clears `NV_PDISP_FE_INST_MEM0` (`0x610010 = 0`) and confirms via readback that
/// `INST_MEM0_STATUS_VALID` cleared before reporting completion.
fn invalidate_instmem_v0300(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.write32(NV_PDISP_FE_INST_MEM0, INST_MEM0_STATUS_INVALID)?;
    let v0 = read32_checked(io, NV_PDISP_FE_INST_MEM0)?;
    if (v0 & INST_MEM0_STATUS_VALID) != 0 {
        return Err(NV_ERR_INVALID_STATE);
    }
    Ok(())
}

/// Programs `NV_PDISP_FE_INST_MEM0` (`0x610010`) and `NV_PDISP_FE_INST_MEM1` (`0x610014`)
/// per `[BIN-580]` `_nv025116rm` (`instmemStateLoad_v03_00`), confirming via readback that
/// both fields latched and returning [`InstMemLoadError`] to distinguish a clean rollback
/// (with `INST_MEM0.VALID` confirmed cleared) from an unconfirmed invalidation.
///
/// Requires `instmem_pa != 0`, 64 KiB alignment (`(instmem_pa & 0xFFFF) == 0`), and a
/// physical address fitting in the 47-bit `(pa >> 16) & 0x7FFF_FFFF` hardware field.
pub fn load_instmem_v0300_checked(
    io: &mut impl RegisterIo,
    instmem_pa: u64,
    target: InstMemTarget,
) -> Result<(), InstMemLoadError> {
    validate_instmem_pa(instmem_pa).map_err(InstMemLoadError::Clean)?;
    let expected_mem0 = target.inst_mem0_valid();
    let expected_addr = ((instmem_pa >> 16) as u32) & INST_MEM1_ADDR_MASK;
    // Preserve exact stock write order (`_nv025116rm`): INST_MEM0 first, then INST_MEM1.
    io.write32(NV_PDISP_FE_INST_MEM0, expected_mem0)
        .map_err(InstMemLoadError::Clean)?;
    let install_res = io
        .write32(NV_PDISP_FE_INST_MEM1, expected_addr)
        .and_then(|()| {
            let v0 = read32_checked(io, NV_PDISP_FE_INST_MEM0)?;
            let v1 = read32_checked(io, NV_PDISP_FE_INST_MEM1)?;
            if (v0 & (INST_MEM0_STATUS_VALID | 0x3)) != expected_mem0
                || (v1 & INST_MEM1_ADDR_MASK) != expected_addr
            {
                return Err(NV_ERR_INVALID_STATE);
            }
            Ok(())
        });
    if let Err(addr_err) = install_res {
        if addr_err == NV_ERR_GPU_IS_LOST {
            return Err(InstMemLoadError::InvalidationFailed {
                addr_err: NV_ERR_GPU_IS_LOST,
                invalidate_err: NV_ERR_GPU_IS_LOST,
            });
        }
        // Restore INST_MEM0 to INVALID and confirm VALID cleared before reporting Clean.
        return match invalidate_instmem_v0300(io) {
            Ok(()) => Err(InstMemLoadError::Clean(addr_err)),
            Err(invalidate_err) => Err(InstMemLoadError::InvalidationFailed {
                addr_err,
                invalidate_err,
            }),
        };
    }
    Ok(())
}

/// Programs `NV_PDISP_FE_INST_MEM0` (`0x610010`) and `NV_PDISP_FE_INST_MEM1` (`0x610014`)
/// per `[BIN-580]` `_nv025116rm` (`instmemStateLoad_v03_00`).
///
/// Preserves stock write order (`INST_MEM0 = VALID`, then `INST_MEM1 = pa >> 16`) and
/// confirms both registers latched. If installation fails and rollback to `INST_MEM0 = INVALID`
/// is confirmed cleared, returns the raw error; if invalidation cannot be confirmed, returns
/// `NvStatus::STATE_IN_USE` (or `NV_ERR_GPU_IS_LOST` `0x0f`) so callers know the prior address
/// may remain valid.
pub fn load_instmem_v0300(
    io: &mut impl RegisterIo,
    instmem_pa: u64,
    target: InstMemTarget,
) -> Result<(), NvStatus> {
    load_instmem_v0300_checked(io, instmem_pa, target).map_err(InstMemLoadError::into_status)
}

/// Invalidates display instance memory by clearing `NV_PDISP_FE_INST_MEM0` (`0x610010 = 0`)
/// and confirming `INST_MEM0.VALID` cleared per `[BIN-580]` `_nv025116rm` unload path.
/// All display channels must be deallocated first.
pub fn unload_instmem_v0300(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    invalidate_instmem_v0300(io)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::test_mmio::MockBar0;

    #[test]
    fn hash_v0300_matches_bin580_formula_and_probes_collisions() {
        // Known inputs verify every XOR term: client [13:0], h_ctxdma [31:0], chn_num [6:0]
        let h0 = hash_v0300(0xc1d0_0001, 0xbeef_0001, 0);
        assert!(h0 < 1024);
        // Exact formula check
        let client = 0x1234u32;
        let handle = 0xabcd_ef12u32;
        let chn = 0x23u32; // WindowImm(2) = 33 + 2 = 35
        let expected = ((((chn << 6) & 0x3c0) | ((client >> 8) & 0x3f))
            ^ (((client << 2) & 0x3fc) | (handle >> 30))
            ^ ((chn >> 4) & 7)
            ^ (((handle >> 20) ^ (handle >> 10) ^ handle) & 0x3ff))
            & 0x3ff;
        assert_eq!(hash_v0300(client, handle, chn), expected);

        // Collision linear probing wraps modulo 1024.
        let mut used = [0u64; 16];
        let first = probe_free_hash_slot(&used, client, handle, chn).unwrap();
        assert_eq!(first, expected);
        mark_hash_used(&mut used, first);
        let second = probe_free_hash_slot(&used, client, handle, chn).unwrap();
        assert_eq!(second, (expected + 1) & 0x3ff);
        clear_hash_used(&mut used, first);
        assert_eq!(
            probe_free_hash_slot(&used, client, handle, chn),
            Some(expected)
        );
    }

    #[test]
    fn hash_entry_and_5dword_ctxdma_descriptor_match_bin580() {
        assert!(!is_valid_inst_32b_idx(0x0ff));
        assert!(is_valid_inst_32b_idx(0x100));
        assert!(is_valid_inst_32b_idx(0x7ff));
        assert!(!is_valid_inst_32b_idx(0x800));
        assert_eq!(descriptor_offset(0x100), 0x2000);
        assert_eq!(descriptor_offset(0x7ff), 0xffe0);
        assert_eq!(hash_slot_offset(1023), 1023 * 8);

        let entry = encode_hash_entry(0xc1d0_1234, 0xfeed_face, 33, 0x105);
        assert_eq!(entry[0], 0xfeed_face);
        // [13:0]=0x1234, [24:14]=0x105<<14, [31:25]=33<<25
        assert_eq!(entry[1], 0x1234 | (0x105 << 14) | (33 << 25));

        // 40-bit+ PA with block-linear + RW in PHYS_NVM
        let pa = 0x0000_0123_4567_8000u64;
        let limit = 0x00ff_ffffu64; // 16 MiB - 1
        let desc = encode_ctxdma_descriptor(pa, limit, InstMemTarget::PhysNvm.raw(), true, false);
        assert_eq!(desc[0], 0x0010_0005); // TARGET=1 | RW=4 | BL=0x100000
        assert_eq!(desc[1], (pa >> 8) as u32);
        assert_eq!(desc[2], (pa >> 40) as u32);
        let end = pa + limit;
        assert_eq!(desc[3], (end >> 8) as u32);
        assert_eq!(desc[4], (end >> 40) as u32);

        // Round-trip 256-byte aligned base/end decode
        let (dec_base, dec_end) = decode_ctxdma_addr_range([desc[1], desc[2], desc[3], desc[4]]);
        assert_eq!(dec_base, pa & !0xff);
        assert_eq!(dec_end, end & !0xff);

        // Read-only pitch sysmem coherent
        let desc_ro = encode_ctxdma_descriptor(
            0x1000,
            0xfff,
            InstMemTarget::PhysPciCoherent.raw(),
            false,
            true,
        );
        assert_eq!(desc_ro[0], 0x0000_0003); // TARGET=3, RW=0, BL=0
    }

    #[test]
    fn inst_slot_allocator_wraps_across_0x100_to_0x7ff() {
        let mut used = [0u64; 32];
        let mut hint = 0u16;
        let s0 = alloc_inst_32b_slot(&used, &mut hint).unwrap();
        assert_eq!(s0, 0x100);
        assert_eq!(hint, 0x101);
        mark_inst_used(&mut used, s0);

        hint = 0x7ff;
        let s_last = alloc_inst_32b_slot(&used, &mut hint).unwrap();
        assert_eq!(s_last, 0x7ff);
        assert_eq!(hint, 0x100);
        mark_inst_used(&mut used, s_last);

        // Next skips already-used 0x100 and returns 0x101
        let s_wrap = alloc_inst_32b_slot(&used, &mut hint).unwrap();
        assert_eq!(s_wrap, 0x101);

        clear_inst_used(&mut used, 0x100);
        hint = 0x100;
        assert_eq!(alloc_inst_32b_slot(&used, &mut hint), Some(0x100));
    }

    #[test]
    fn load_and_unload_instmem_program_610010_and_610014() {
        let mut io = MockBar0::new();
        // Unaligned PA or zero PA rejected
        assert_eq!(
            load_instmem_v0300(&mut io, 0, InstMemTarget::PhysNvm),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            load_instmem_v0300(&mut io, 0x1234_8000, InstMemTarget::PhysNvm),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(io.writes.is_empty());

        // Valid 64 KiB-aligned VRAM PA
        load_instmem_v0300(&mut io, 0x0000_0003_fffe_0000, InstMemTarget::PhysNvm).unwrap();
        // Valid coherent sysmem PA
        load_instmem_v0300(
            &mut io,
            0x0000_0001_0000_0000,
            InstMemTarget::PhysPciCoherent,
        )
        .unwrap();
        unload_instmem_v0300(&mut io).unwrap();

        assert_eq!(
            io.writes,
            std::vec![
                (NV_PDISP_FE_INST_MEM0, 0x9),
                (NV_PDISP_FE_INST_MEM1, 0x0003_fffe),
                (NV_PDISP_FE_INST_MEM0, 0xb),
                (NV_PDISP_FE_INST_MEM1, 0x0001_0000),
                (NV_PDISP_FE_INST_MEM0, 0x0),
            ]
        );
    }

    #[test]
    fn load_instmem_rolls_back_inst_mem0_when_inst_mem1_write_fails() {
        // Clean rollback: INST_MEM1 fails, INST_MEM0=INVALID succeeds -> Clean(0x65) / Err(0x65).
        let mut clean = MockBar0::new();
        clean.fail_writes(NV_PDISP_FE_INST_MEM1, NvStatus(0x65));
        assert_eq!(
            load_instmem_v0300_checked(&mut clean, 0x0000_0001_0000_0000, InstMemTarget::PhysNvm),
            Err(InstMemLoadError::Clean(NvStatus(0x65)))
        );
        assert_eq!(
            clean.writes,
            std::vec![
                (NV_PDISP_FE_INST_MEM0, 0x9),
                (NV_PDISP_FE_INST_MEM1, 0x0001_0000),
                (NV_PDISP_FE_INST_MEM0, INST_MEM0_STATUS_INVALID),
            ]
        );

        // Failed invalidation: INST_MEM1 fails AND INST_MEM0=INVALID fails ->
        // InvalidationFailed distinctly reported and mapped to STATE_IN_USE by load_instmem_v0300.
        let mut stuck = MockBar0::new();
        stuck.fail_writes(NV_PDISP_FE_INST_MEM1, NvStatus(0x65));
        stuck
            .write_seqs
            .entry(NV_PDISP_FE_INST_MEM0)
            .or_default()
            .push_back(Ok(()));
        stuck.push_write_err(NV_PDISP_FE_INST_MEM0, NvStatus(0x55));
        assert_eq!(
            load_instmem_v0300_checked(&mut stuck, 0x0000_0001_0000_0000, InstMemTarget::PhysNvm),
            Err(InstMemLoadError::InvalidationFailed {
                addr_err: NvStatus(0x65),
                invalidate_err: NvStatus(0x55),
            })
        );
        stuck
            .write_seqs
            .entry(NV_PDISP_FE_INST_MEM0)
            .or_default()
            .push_back(Ok(()));
        stuck.push_write_err(NV_PDISP_FE_INST_MEM0, NvStatus(0x55));
        assert_eq!(
            load_instmem_v0300(&mut stuck, 0x0000_0001_0000_0000, InstMemTarget::PhysNvm),
            Err(NvStatus::STATE_IN_USE)
        );

        // Read-only INST_MEM1 retains stale address -> detected via readback & rolled back cleanly!
        let mut ro_mem1 = MockBar0::new();
        ro_mem1
            .set(NV_PDISP_FE_INST_MEM1, 0x0000_1234)
            .set_read_only(NV_PDISP_FE_INST_MEM1);
        assert_eq!(
            load_instmem_v0300_checked(&mut ro_mem1, 0x0000_0001_0000_0000, InstMemTarget::PhysNvm),
            Err(InstMemLoadError::Clean(NV_ERR_INVALID_STATE))
        );
        assert_eq!(ro_mem1.get(NV_PDISP_FE_INST_MEM0), INST_MEM0_STATUS_INVALID);

        // Read-only INST_MEM0 stays VALID after write Ok(()) -> fails both rollback & direct unload!
        let mut ro_mem0 = MockBar0::new();
        ro_mem0
            .set(
                NV_PDISP_FE_INST_MEM0,
                InstMemTarget::PhysNvm.inst_mem0_valid(),
            )
            .set_read_only(NV_PDISP_FE_INST_MEM0)
            .fail_writes(NV_PDISP_FE_INST_MEM1, NvStatus(0x65));
        assert_eq!(
            load_instmem_v0300_checked(&mut ro_mem0, 0x0000_0001_0000_0000, InstMemTarget::PhysNvm),
            Err(InstMemLoadError::InvalidationFailed {
                addr_err: NvStatus(0x65),
                invalidate_err: NV_ERR_INVALID_STATE,
            })
        );
        assert_eq!(
            unload_instmem_v0300(&mut ro_mem0),
            Err(NV_ERR_INVALID_STATE)
        );
    }
}
