//! Raw-mode compression on a GPU run by GSP-RM (MMU format version 2: Ampere and Ada), behind the opt-in module
//! parameter `ga10x_raw_compr` (stock divergence SD-109 while it is off).
//!
//! Stock 620.85.02 (`open-gpu-kernel-modules-620.85.02/src/nvidia`, the same in 580.178.04) when GSP-RM's
//! memory-system static config (`NV2080_CTRL_CMD_INTERNAL_MEMSYS_GET_STATIC_CONFIG`, asked by
//! `kmemsysInitStaticConfig`, `kern_mem_sys.c:535`) has `bUseRawModeComptaglineAllocation` and not
//! `bOneToOneComptagLineAllocation`, as an RTX 3090 reports (`NV2080_CTRL_FB_INFO_INDEX_1TO1_COMPTAG_ENABLED` 0):
//! - scrub: the GA10x HAL `memmgrScrubRegistryOverrides_GA100` (`mem_mgr_ga100.c:120-144`; every chip but Turing and
//!   the Tegra display chips, `g_mem_mgr_nvoc.c:734-746`) sets `bUseVasForCeMemoryOps` only for SR-IOV heavy, so
//!   the PMA scrubber's CeUtils is in physical mode (`mem_scrub.c:152-155`) and memsets through
//!   `SET_DST_PHYS_MODE = LOCAL_FB`, `DST_TYPE_PHYSICAL`, `REMAP_ENABLE | DISABLE_PLC` (`channel_utils.c:1081-1103`,
//!   `:1152-1166`). Only the 1:1 mode asks for a virtual scrub (`mem_mgr_gm107.c:1432-1436`,
//!   `kern_mem_sys.c:505-508`).
//! - grant: `kmemsysAllocComprResources_KERNEL` (`kern_mem_sys.c:463-511`) needs raw or 1:1 mode and scrub on free,
//!   and returns `COMPR_REQUIRED`; the compressible kind is a ZBC kind, so `memmgrAllocHal_GM107` answers
//!   `ZBC_PREFER_ZBC` and tells GSP-RM when the first ZBC surface comes and the last goes
//!   (`memmgrSetZbcReferenced`, `mem_mgr_gm107.c:172-226`, `:448-468`, `:521-532`).
//! - client page tables: `memmgrGetKindComprForGpu_KERNEL` (`mem_mgr.c:2632-2668`) describes a compressible kind
//!   with physical comptags, and `kgmmuFieldSetKindCompTags_IMPL` (`kern_gmmu.c:951-1006`) writes comptagline 1
//!   in raw mode ("HW handles compression tags"), for every page size (`gmmu_fmt.c:256-286`), into
//!   `NV_MMU_VER2_PTE_COMPTAGLINE` 55:36 (`dev_mmu.h:117`, `kgmmuFmtInitPteComptagLine_TU10X`). An uncompressed
//!   kind gets comptagline 0 (`virt_mem_allocator_gm107.c:1843-1852`). UVM's external PTEs get the same
//!   (`nv_gpu_ops.c:4426-4470`).
//! - page size: a 4 KiB mapping of a compressible kind keeps 4 KiB in raw mode (`virt_mem_allocator_gm107.c:733-746`,
//!   bug 4036809); the mapping's start VA has to be aligned to the compression page size
//!   (`virt_mem_allocator_gm107.c:2073`, `:2243-2248`; `DMA_UPDATE_VASPACE_FLAGS_UNALIGNED_COMP` is set nowhere).
//! - copies: CE copies of a compressible surface need a virtual-mode CeUtils (`mem_utils.c:96-108`,
//!   `mem_mgr.c:4122-4127`), and a sleep restore turns raw mode off while it writes video memory back
//!   (`fbsr_ga100.c:56-108`, bug 3172217): a physical write in raw mode changes the compression state of the
//!   lines it writes. That is also why the physical memset above leaves a page that reads zero to the next owner
//!   whatever kind it maps it with.
use crate::le;

/// `NV2080_CTRL_CMD_INTERNAL_MEMSYS_GET_STATIC_CONFIG` (`ctrl2080internal.h:142`, the same layout in 580.178.04).
pub const CMD_MEMSYS_GET_STATIC_CONFIG: u32 = 0x2080_0a1c;
/// Its parameters: seven `NvBool`, `l2CacheSize` at 8, `bFbpaPresent` at 16, then five `NvU32` from 20.
pub const STATIC_CONFIG_BYTES: usize = 40;

/// `NV0080_CTRL_CMD_INTERNAL_MEMSYS_SET_ZBC_REFERENCED` (`ctrl0080internal.h`): 580.178.04 has
/// `{ NvU32 subdevInstance; NvBool bZbcSurfacesExist; }` (8 bytes), 620.85.02 `{ NvBool bZbcSurfacesExist; }`.
pub const CMD_SET_ZBC_REFERENCED: u32 = 0x0080_200a;

/// `NV_MMU_VER2_PTE_COMPTAGLINE` (55:36).
pub const PTE_V2_COMPTAGLINE_SHIFT: u32 = 36;
/// The comptagline field of a raw-mode compressible PTE: 1 (`kern_gmmu.c:980-984`).
pub const RAW_COMPTAGLINE: u64 = 1 << PTE_V2_COMPTAGLINE_SHIFT;
/// The bits of `NV_MMU_VER2_PTE_COMPTAGLINE`.
pub const PTE_V2_COMPTAGLINE_MASK: u64 = 0xf_ffff << PTE_V2_COMPTAGLINE_SHIFT;

/// What the memory-system static config says of compression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemsysCompr {
    /// `bOneToOneComptagLineAllocation`.
    pub one_to_one: bool,
    /// `bUseRawModeComptaglineAllocation`.
    pub raw_mode: bool,
    /// `bDisableCompbitBacking`: stock then grants no compression (`mem_mgr_gm107.c:337-341`).
    pub disable_compbit_backing: bool,
    /// `comprPageSize`.
    pub page_size: u32,
    /// `comprPageShift`.
    pub page_shift: u32,
}

impl MemsysCompr {
    /// Decodes the reply of [`CMD_MEMSYS_GET_STATIC_CONFIG`]. `None`: too short, or an `NvBool` that is neither 0
    /// nor 1 (not this layout).
    pub fn decode(params: &[u8]) -> Option<Self> {
        if params.len() < STATIC_CONFIG_BYTES {
            return None;
        }
        let flag = |at: usize| match params[at] {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        };
        Some(Self {
            one_to_one: flag(0)?,
            raw_mode: flag(2)?,
            disable_compbit_backing: flag(3)?,
            page_size: le::get::u32(params, 20)?,
            page_shift: le::get::u32(params, 24)?,
        })
    }

    /// Whether this is the raw mode the opt-in implements: raw comptags, not 1:1, compbit backing on, and a 64 KiB
    /// compression page (shift 16). Stock aligns a compressible allocation's offset and size to `comprPageSize`
    /// (`memmgrAllocDetermineAlignment_GM107`, `mem_mgr_gm107.c:121-125`); nvdriver's `memory::alignment_for` aligns
    /// it to 64 KiB, so another compression page would place surfaces stock would not.
    pub fn raw_mode_usable(&self) -> bool {
        self.raw_mode
            && !self.one_to_one
            && !self.disable_compbit_backing
            && self.page_shift == 16
            && u64::from(self.page_size) == crate::rmapi::memory::PAGE_64K
    }
}

/// Whether `kind` is a compressible MMU version 2 kind (`NV_MMU_PTE_KIND_*_COMPRESSIBLE*`, 0x08..=0x0e).
pub const fn compressible(kind: u8) -> bool {
    crate::rmapi::memory::is_turing_compressible_kind(kind)
}

/// The comptagline bits of a raw-mode video-memory PTE of `kind`: 1 for a compressible kind, else 0
/// (`kgmmuFieldSetKindCompTags_IMPL` / `virt_mem_allocator_gm107.c:1843-1852`).
pub const fn pte_comptagline(kind: u8) -> u64 {
    if compressible(kind) {
        RAW_COMPTAGLINE
    } else {
        0
    }
}

/// `dmaUpdateVASpace_GF100` (`virt_mem_allocator_gm107.c:2243-2248`): a compressible mapping has to start at a
/// VA aligned to the compression page size, else INVALID_ARGUMENT.
pub const fn map_va_ok(kind: u8, va: u64, compr_page_size: u32) -> bool {
    !compressible(kind) || compr_page_size == 0 || va & (compr_page_size as u64 - 1) == 0
}

/// The parameters of [`CMD_SET_ZBC_REFERENCED`] for a table entry of `bytes` (8: 580, `subdevInstance` 0 of a GPU
/// outside SLI; 1: 620). `None` for any other size.
pub fn zbc_referenced_params(bytes: usize, exist: bool) -> Option<[u8; 8]> {
    let mut out = [0u8; 8];
    match bytes {
        8 => out[4] = u8::from(exist),
        1 => out[0] = u8::from(exist),
        _ => return None,
    }
    Some(out)
}

/// Count of live compressible (ZBC) surfaces of a GPU, as `pMemoryManager->zbcSurfaces[0]`: `Some(exist)` when
/// GSP-RM has to be told, on the first that comes and the last that goes.
pub fn zbc_transition(count: &mut u32, live: bool) -> Option<bool> {
    if live {
        *count = count.saturating_add(1);
        (*count == 1).then_some(true)
    } else if *count == 0 {
        None
    } else {
        *count -= 1;
        (*count == 0).then_some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(flags: [u8; 7], page_size: u32, page_shift: u32) -> [u8; STATIC_CONFIG_BYTES] {
        let mut p = [0u8; STATIC_CONFIG_BYTES];
        p[..7].copy_from_slice(&flags);
        p[20..24].copy_from_slice(&page_size.to_le_bytes());
        p[24..28].copy_from_slice(&page_shift.to_le_bytes());
        p
    }

    #[test]
    fn a_raw_mode_reply_is_usable() {
        let c = MemsysCompr::decode(&reply([0, 0, 1, 0, 0, 0, 0], 0x1_0000, 16)).unwrap();
        assert_eq!(
            c,
            MemsysCompr {
                one_to_one: false,
                raw_mode: true,
                disable_compbit_backing: false,
                page_size: 0x1_0000,
                page_shift: 16,
            }
        );
        assert!(c.raw_mode_usable());
    }

    #[test]
    fn one_to_one_or_no_backing_or_no_raw_mode_is_not() {
        for flags in [
            [1, 0, 1, 0, 0, 0, 0], // 1:1 too: stock scrubs through a virtual alias then
            [0, 0, 0, 0, 0, 0, 0], // neither: stock grants no compression
            [1, 0, 0, 0, 0, 0, 0], // 1:1 only
            [0, 0, 1, 1, 0, 0, 0], // compbit backing disabled
        ] {
            let c = MemsysCompr::decode(&reply(flags, 0x1_0000, 16)).unwrap();
            assert!(!c.raw_mode_usable(), "{flags:?}");
        }
    }

    #[test]
    fn a_compression_page_other_than_the_allocation_alignment_is_not() {
        for (size, shift) in [
            (0x1_0000, 17),
            (0, 0),
            (0x2_0000, 17),
            (0x4_0000, 18),
            (0x1000, 12),
        ] {
            let c = MemsysCompr::decode(&reply([0, 0, 1, 0, 0, 0, 0], size, shift)).unwrap();
            assert!(!c.raw_mode_usable(), "{size:#x} {shift}");
        }
    }

    #[test]
    fn a_short_reply_or_a_flag_byte_above_one_does_not_decode() {
        assert_eq!(MemsysCompr::decode(&[0u8; STATIC_CONFIG_BYTES - 1]), None);
        assert_eq!(
            MemsysCompr::decode(&reply([0, 0, 2, 0, 0, 0, 0], 0x1_0000, 16)),
            None
        );
    }

    #[test]
    fn compressible_kinds_get_comptagline_one_and_others_zero() {
        for kind in 0x08..=0x0e {
            assert_eq!(pte_comptagline(kind), 1 << 36, "{kind:#x}");
        }
        for kind in [0x00, 0x01, 0x05, 0x06, 0x07, 0x0f, 0xfe] {
            assert_eq!(pte_comptagline(kind), 0, "{kind:#x}");
        }
        assert_eq!(RAW_COMPTAGLINE & PTE_V2_COMPTAGLINE_MASK, RAW_COMPTAGLINE);
        // 55:36, below the kind (63:56) and above the video address (32:8) and peer id (35:33)
        assert_eq!(PTE_V2_COMPTAGLINE_MASK, 0x00ff_fff0_0000_0000);
    }

    #[test]
    fn a_compressible_mapping_starts_on_a_compression_page() {
        assert!(map_va_ok(0x08, 0x20_0000, 0x1_0000));
        assert!(map_va_ok(0x08, 0x1_0000, 0x1_0000));
        assert!(!map_va_ok(0x08, 0x1_1000, 0x1_0000));
        assert!(!map_va_ok(0x0e, 0x8000, 0x1_0000));
        // uncompressed kinds are not checked
        assert!(map_va_ok(0x06, 0x1_1000, 0x1_0000));
    }

    #[test]
    fn zbc_referenced_has_the_layout_of_the_firmware() {
        assert_eq!(
            zbc_referenced_params(8, true),
            Some([0, 0, 0, 0, 1, 0, 0, 0])
        );
        assert_eq!(zbc_referenced_params(8, false), Some([0; 8]));
        assert_eq!(
            zbc_referenced_params(1, true),
            Some([1, 0, 0, 0, 0, 0, 0, 0])
        );
        assert_eq!(zbc_referenced_params(4, true), None);
    }

    #[test]
    fn gsp_rm_hears_of_the_first_surface_and_the_last() {
        let mut n = 0;
        assert_eq!(zbc_transition(&mut n, true), Some(true));
        assert_eq!(zbc_transition(&mut n, true), None);
        assert_eq!(zbc_transition(&mut n, false), None);
        assert_eq!(zbc_transition(&mut n, false), Some(false));
        // a free that was never counted
        assert_eq!(zbc_transition(&mut n, false), None);
        assert_eq!(n, 0);
    }
}
