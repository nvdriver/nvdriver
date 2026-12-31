//! Pascal (`GP102`/`GP104`/`GP106`/`GP107`) GR attribute, golden-context, and instance-block
//! allocation arithmetic shared with context programming.
//!
//! Per-chip graphics context parameters follow Linux v6.8 Nouveau `gf100_grctx_func` /
//! `gf100_gr_func`:
//! - `GP107`: `ctxgp107.c` + `gp107.c`
//! - `GP104` / `GP106`: `ctxgp104.c` + `gp104.c` (Nouveau drives GP106 with `gp104_gr`)
//! - `GP102`: `ctxgp102.c:98-125` + `gp102.c:123-125` (GP104 numbers plus the `r408840` hook in
//!   `ctxgp102.c:32-37`, run by `gf100_grctx_generate_main` right after `r419a3c` in
//!   `ctxgf100.c:1423-1426`).

use super::legacy_hal::chip::ChipId;

/// Returns the NUL-terminated linux-firmware relative path for a Pascal GP10x (`GP102`, `GP104`,
/// `GP106`, `GP107`) firmware file, or `None` for any other chip.
#[macro_export]
macro_rules! gp10x_firmware_file {
    ($chip:expr, $name:literal) => {
        match $chip {
            $crate::gpu::legacy_hal::chip::ChipId::Gp102 => {
                Some(concat!("nvidia/gp102/", $name, ".bin\0").as_bytes())
            }
            $crate::gpu::legacy_hal::chip::ChipId::Gp104 => {
                Some(concat!("nvidia/gp104/", $name, ".bin\0").as_bytes())
            }
            $crate::gpu::legacy_hal::chip::ChipId::Gp106 => {
                Some(concat!("nvidia/gp106/", $name, ".bin\0").as_bytes())
            }
            $crate::gpu::legacy_hal::chip::ChipId::Gp107 => {
                Some(concat!("nvidia/gp107/", $name, ".bin\0").as_bytes())
            }
            _ => None,
        }
    };
}

/// Per-chip Pascal GP10x graphics-context sizing and register-hook parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipGr {
    /// Maximum GPC count (`func->gpc_nr`; layout stride of the `0x405ba0` table).
    pub gpc_nr: u32,
    /// Maximum TPCs per GPC (`func->tpc_nr`; stride of the `0x4041c4` mask).
    pub tpc_nr: u32,
    /// Maximum PPCs per GPC (`func->ppc_nr`).
    pub ppc_nr: usize,
    /// Alpha circular-buffer entry count (`grctx->alpha_nr`).
    pub alpha: u32,
    /// Maximum alpha circular-buffer entry count (`grctx->alpha_nr_max`).
    pub alpha_max: u32,
    /// Beta attribute entry count (`grctx->attrib_nr`).
    pub beta: u32,
    /// Graphics-preemption attribute entry count (`grctx->gfxp_nr`).
    pub gfxp: u32,
    /// Bundle token limit (`grctx->bundle_token_limit`).
    pub token_limit: u32,
    /// Whether the chip requires the `r408840` post-`r419a3c` context hook (`GP102`).
    pub r408840: bool,
}

pub const GP107_GR: ChipGr = ChipGr {
    gpc_nr: 2,
    tpc_nr: 3,
    ppc_nr: 1,
    alpha: 0x800,
    alpha_max: 0xc00,
    beta: 0x540,
    gfxp: 0xe94,
    token_limit: 0x300,
    r408840: false,
};

pub const GP104_GR: ChipGr = ChipGr {
    gpc_nr: 6,
    tpc_nr: 5,
    ppc_nr: 3,
    alpha: 0x800,
    alpha_max: 0xc00,
    beta: 0x320,
    gfxp: 0xba8,
    token_limit: 0x900,
    r408840: false,
};

pub const GP102_GR: ChipGr = ChipGr {
    r408840: true,
    ..GP104_GR
};

/// Returns the GP10x graphics-context parameter table for `GP102`, `GP104`, `GP106`, or `GP107`,
/// or `None` for any other chip.
pub const fn chip_gr(chip: ChipId) -> Option<ChipGr> {
    match chip {
        ChipId::Gp102 => Some(GP102_GR),
        ChipId::Gp104 | ChipId::Gp106 => Some(GP104_GR),
        ChipId::Gp107 => Some(GP107_GR),
        _ => None,
    }
}

pub const BUNDLE_BYTES: u32 = 0x3000;
pub const PAGEPOOL_BYTES: u32 = 0x20000;
pub const PAGE_BYTES: usize = 0x1000;
pub const LEAF_BYTES: usize = 0x200000;

/// Computes the 128-byte-aligned GR attribute buffer size in bytes for the supplied topology,
/// returning `None` on arithmetic overflow.
pub const fn attribute_bytes(
    alpha_max: u32,
    gfxp: u32,
    gpcs: u32,
    ppcs: u32,
    tpcs: u32,
    ppc_tpc_max: u32,
) -> Option<u32> {
    let Some(alpha_records) = alpha_max.checked_mul(tpcs) else {
        return None;
    };
    let Some(g_gfxp) = gpcs.checked_mul(gfxp) else {
        return None;
    };
    let Some(g_gfxp_p) = g_gfxp.checked_mul(ppcs) else {
        return None;
    };
    let Some(gfxp_records) = g_gfxp_p.checked_mul(ppc_tpc_max) else {
        return None;
    };
    let Some(records) = alpha_records.checked_add(gfxp_records) else {
        return None;
    };
    let Some(raw_bytes) = records.checked_mul(32) else {
        return None;
    };
    raw_bytes.checked_next_multiple_of(128)
}

/// Computes the 4 KiB-aligned golden-context buffer size (`BUNDLE_BYTES + PAGEPOOL_BYTES +
/// attributes`), returning `None` on arithmetic overflow.
pub const fn golden_bytes(attributes: u32) -> Option<usize> {
    let Some(total) = (BUNDLE_BYTES + PAGEPOOL_BYTES).checked_add(attributes) else {
        return None;
    };
    (total as usize).checked_next_multiple_of(PAGE_BYTES)
}

/// Computes the instance-block plus MMU page-table allocation size in bytes (1 instance page + 4
/// upper directory pages + leaf 2 MiB-covering page tables) required to map `mapped_bytes`
/// starting at `virtual_base`, returning `None` on arithmetic overflow.
pub const fn instance_bytes(mapped_bytes: usize, virtual_base: u64) -> Option<usize> {
    let offset = (virtual_base % LEAF_BYTES as u64) as usize;
    let Some(span) = offset.checked_add(mapped_bytes) else {
        return None;
    };
    let leaves = span.div_ceil(LEAF_BYTES);
    let Some(pages) = 5usize.checked_add(leaves) else {
        return None;
    };
    pages.checked_mul(PAGE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_adapters_keep_their_firmware_and_gr_parameters() {
        let chips = [ChipId::Gp102, ChipId::Gp104, ChipId::Gp106, ChipId::Gp107];
        let paths = [
            b"nvidia/gp102/gr/fecs_inst.bin\0".as_slice(),
            b"nvidia/gp104/gr/fecs_inst.bin\0".as_slice(),
            b"nvidia/gp106/gr/fecs_inst.bin\0".as_slice(),
            b"nvidia/gp107/gr/fecs_inst.bin\0".as_slice(),
        ];
        for (index, chip) in chips.into_iter().enumerate() {
            let gr = chip_gr(chip).expect("supported GP10x chip");
            for other in chips {
                let _ = gp10x_firmware_file!(other, "gr/fecs_inst");
                let _ = chip_gr(other);
                assert_eq!(
                    gp10x_firmware_file!(chip, "gr/fecs_inst"),
                    Some(paths[index])
                );
                assert_eq!(chip_gr(chip).unwrap().gfxp, gr.gfxp);
                assert_eq!(chip_gr(chip).unwrap().r408840, chip == ChipId::Gp102);
            }
            let (gpcs, tpcs, ppcs, beta, gfxp, tokens) = if chip == ChipId::Gp107 {
                (2, 3, 1, 0x540, 0xe94, 0x300)
            } else {
                (6, 5, 3, 0x320, 0xba8, 0x900)
            };
            assert_eq!((gr.gpc_nr, gr.tpc_nr, gr.ppc_nr), (gpcs, tpcs, ppcs));
            assert_eq!((gr.beta, gr.gfxp, gr.token_limit), (beta, gfxp, tokens));
            assert_eq!((gr.alpha, gr.alpha_max), (0x800, 0xc00));
        }
    }

    #[test]
    fn non_gp10x_chips_are_rejected() {
        for chip in [ChipId::Gp100, ChipId::Gm107, ChipId::Gm200, ChipId::Gp108] {
            assert_eq!(chip_gr(chip), None);
            assert_eq!(gp10x_firmware_file!(chip, "gr/fecs_inst"), None);
        }
    }

    #[test]
    fn selected_gr_parameters_reproduce_measured_allocations() {
        let gp102 = chip_gr(ChipId::Gp102).unwrap();
        assert_eq!(
            attribute_bytes(gp102.alpha_max, gp102.gfxp, 6, gp102.ppc_nr as u32, 28, 2),
            Some(0x5e7400)
        );
        let gp106 = chip_gr(ChipId::Gp106).unwrap();
        assert_eq!(
            attribute_bytes(gp106.alpha_max, gp106.gfxp, 2, gp106.ppc_nr as u32, 10, 2).unwrap()
                + BUNDLE_BYTES
                + PAGEPOOL_BYTES,
            0x22ac00
        );
    }

    #[test]
    fn gp102_full_topology_exceeds_the_old_golden_allocation() {
        let ti = attribute_bytes(0xc00, 0xba8, 6, 3, 28, 2).unwrap();
        assert_eq!(ti, 0x5e7400);
        assert_eq!(golden_bytes(ti), Some(0x60b000));
        let full = attribute_bytes(0xc00, 0xba8, 6, 3, 30, 2).unwrap();
        assert_eq!(full, 0x617400);
        assert_eq!(BUNDLE_BYTES + PAGEPOOL_BYTES + full, 0x63a400);
        assert_eq!(golden_bytes(full), Some(0x63b000));
        assert!(golden_bytes(full).unwrap() > 0x610000);
    }

    #[test]
    fn maximum_accepted_topology_fits_derived_page_tables() {
        let capacity = golden_bytes(attribute_bytes(0xc00, 0xba8, 6, 3, 30, 5).unwrap()).unwrap();
        assert_eq!(capacity, 0xb26000);
        for gpcs in 1..=6 {
            for tpcs in gpcs..=gpcs * 5 {
                for ppc_tpc_max in 1..=5 {
                    let bytes = golden_bytes(
                        attribute_bytes(0xc00, 0xba8, gpcs, 3, tpcs, ppc_tpc_max).unwrap(),
                    )
                    .unwrap();
                    assert!(bytes <= capacity);
                }
            }
        }
        let mapped = 0x80000 + 0x2c0000 + 2 * PAGE_BYTES + capacity;
        assert_eq!(instance_bytes(mapped, 0x2000000), Some(13 * PAGE_BYTES));
        assert!(mapped <= 8 * LEAF_BYTES);
        assert!(mapped > 7 * LEAF_BYTES);
        assert_eq!(instance_bytes(LEAF_BYTES, 0x1000), Some(7 * PAGE_BYTES));
        assert_eq!(instance_bytes(0, 0), Some(5 * PAGE_BYTES));
    }

    #[test]
    fn checked_arithmetic_rejects_overflow() {
        assert_eq!(attribute_bytes(u32::MAX, 1, 1, 1, 2, 1), None);
        assert_eq!(attribute_bytes(0, u32::MAX, 2, 1, 0, 1), None);
        assert_eq!(attribute_bytes(0, 0x1000_0000, 1, 1, 0, 1), None);
        assert_eq!(golden_bytes(u32::MAX), None);
        assert_eq!(instance_bytes(usize::MAX, 0x1000), None);
    }
}
