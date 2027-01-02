//! Pure GP100 (Tesla P100, `10de:15f8`) ECC state decode for `0x2080012f` and `0xc0e10108`,
//! and partial GP100 place checks for `0x2080b402`.
//!
//! [A] Static reading of stock 580.178.04 (`nv-kernel.o_binary`). GP100 does not use the
//! GV100/Turing FECS ECC register `0x409660`; it reads `0x409658`:
//!
//! - `_nv044344rm` / `_nv044316rm` (via `_nv044619rm`) give `FB+0x8cba = fecs[15] | fecs[19]`
//!   and `FB+0x8cbb = fecs[19] & fecs[16]`. `fecs[12]` is read and discarded by `_nv044619rm`.
//! - `_nv044317rm` sets `FB+0x1330 = 1` on a physical GPU when `0x9a050c` bit 4 is set, and
//!   skips the `0x9a050c` read on a virtual GPU. `_nv005807rm` hardwires `FB+0x1332 = 1` on
//!   GP100.
//! - `_nv044321rm` reads `0x9a0470`: bit 0 becomes `FB+0x8cf2`, bit 6 is unused by
//!   `_nv044618rm`, and bit 0 of the child object field `0x318` becomes `FB+0x8cb9`. That child
//!   field is not identified statically; it is supplied as
//!   [`Gp100EccOverrides::child_318_bit0`].
//! - `_nv044610rm` builds units 0/1: unit 0 = `a && (!c || d)`, unit 1 = `b || (c && d)` with
//!   `a = FB+0x8cf2`, `b = FB+0x8cb9`, `c = 0x8cba`, `d = 0x8cbb`; supported bytes are
//!   `FB+0x1330` / `FB+0x1332`.
//! - `_nv031925rm` / `_nv031929rm` / `_nv031931rm` build units 3/7/8 from FECS bits 3&0, 7&4
//!   and 11&8, falling back to GPU config bytes `0x28b` / `0x29f` / `0x2a1` only when the
//!   primary FECS bit is clear. Supported bytes are config bytes `0x28c` / `0x2a0` / `0x2a2`.
//! - `_nv029290rm` (`0xc0e10108`) is independent of FECS: bit 0 = `FB+0x1330`, bit 1 =
//!   `FB+0x1332`.
//!
//! `0x9a050c` bit 0 is **not** a GP100 ECC state input: fail closed rather than falling back to
//! it (no `ecc_enabled` / `ecc_raw_enabled` fallback for GP100).
//!
//! Caveats:
//! - The commit path of `_nv044618rm` is not modelled. Its early exits leave the previous
//!   `FB+0x8cf2`/`FB+0x8cb9` values in place, and its registry keys `RMEnableL1ECC`,
//!   `RMEnableSMECC`, `RMEnableSHMECC` and `RMNoECCFuseCheck` plus the VBIOS gate (config
//!   `0x2c2`, `0x53c`) decide whether GPU config bytes `0x288..0x2a2` are copied and whether
//!   the overrides are set. [`Gp100EccOverrides`] takes those derived bytes as inputs.
//! - Child object field `0x318` semantics are unknown.
//! - The formulas are static; the runtime values on a P100 were not captured in this slice and
//!   no live BAR0 access happens here.
//!
//! `0x2080b402` on GP100 (`_nv057610rm`): units 0, 5 and 6 go to `_nv031951rm` and are
//! GPC/TPC-bounded (`_nv033002rm` gives the TPC count of a GPC). Units 8 and 9 go to
//! `_nv044862rm`, which gates unit 8 on the unit 1 record (`FB+0x1820`) and unit 9 on the unit 0
//! record (`FB+0x17f8`), answering `NV_ERR_NOT_SUPPORTED` when the record is disabled. All other
//! units that reach `_nv031951rm` answer `NV_ERR_INVALID_ARGUMENT`.
//! Unit 6 requires the request word at +0xc to match the FB method 0x9e8 result.
//! Enabled units 8/9 require further FB bounds (0xb10, 0xb28, 0xb30, 0x1348) and
//! record checks (0x18b8, 0x18c0). The helper returns None at that point.
//!
//! Follow-ups for `0x2080b402` outside this slice:
//! - Units `0x19`/`0x1a` and the Nvlink dispatch for `0x20..0x23` are not modelled.

use super::bar0_poll::is_pri_fault_word;
use crate::rmapi::gpu::GrFloorsweeping;
use crate::rmapi::status;

/// FECS ECC readout register on GP100 (`_nv044344rm`, `_nv044316rm`, `_nv031925rm`,
/// `_nv031929rm`, `_nv031931rm`). Not the GV100/Turing `0x409660`.
pub const FECS_ECC_READOUT: u64 = 0x40_9658;
/// FBPA register read by `_nv044321rm` (through the `0x9a0000 + 0x470` broadcast mapping).
pub const FBPA_ECC_STATE: u64 = 0x9a_0470;
/// FBPA ECC control read by `_nv044317rm`; bit 4 sets `FB+0x1330` on a physical GPU, and a
/// virtual GPU skips the read.
pub const FBPA_ECC_CONTROL: u64 = 0x9a_050c;

/// GPU config bytes, child field and virtual-GPU inputs the pure decode needs beyond the three
/// registers and the two FB flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gp100EccOverrides {
    /// GPU config byte `+0x1fb8+0x28b` (`_nv031925rm`): unit 3 enabled when FECS bit 3 is clear.
    pub unit3_override_28b: bool,
    /// GPU config byte `+0x1fb8+0x29f` (`_nv031929rm`): unit 7 enabled when FECS bit 7 is clear.
    pub unit7_override_29f: bool,
    /// GPU config byte `+0x1fb8+0x2a1` (`_nv031931rm`): unit 8 enabled when FECS bit 11 is clear.
    pub unit8_override_2a1: bool,
    /// GPU config byte `+0x1fb8+0x28c`: unit 3 record supported byte (`!= 0`).
    pub unit3_supported_28c: bool,
    /// GPU config byte `+0x1fb8+0x2a0`: unit 7 record supported byte (`!= 0`).
    pub unit7_supported_2a0: bool,
    /// GPU config byte `+0x1fb8+0x2a2`: unit 8 record supported byte (`!= 0`).
    pub unit8_supported_2a2: bool,
    /// Effective `FB+0x8cf2` retained on early exit, or None to use `0x9a0470` bit 0.
    pub fb_8cf2: Option<bool>,
    /// Effective `FB+0x8cb9` (including retained state): bit 0 of the child object field `0x318` read by `_nv044321rm`. Semantics of
    /// field `0x318` are not identified statically.
    pub child_318_bit0: bool,
    /// Virtual GPU (`GPU+0x916 != 0`): `_nv044317rm` skips the `0x9a050c` bit-4 read.
    pub virtual_gpu: bool,
}

/// The unit enable/supported state and `0xc0e10108` mask derived by stock's GP100 paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gp100EccDecoded {
    /// `FB+0x8cba = fecs[15] | fecs[19]`.
    pub flag_8cba: bool,
    /// `FB+0x8cbb = fecs[19] & fecs[16]`.
    pub flag_8cbb: bool,
    /// Effective `FB+0x1330` after `_nv044317rm` (DRAM ECC enabled).
    pub fb_1330: bool,
    /// `FB+0x1332` (LTC ECC enabled; hardwired 1 on GP100 by `_nv005807rm`).
    pub fb_1332: bool,
    /// Unit 0 record enabled (`_nv044610rm`).
    pub unit0_enabled: bool,
    /// Unit 1 record enabled (`_nv044610rm`).
    pub unit1_enabled: bool,
    /// Unit 3 record enabled (`_nv031925rm`).
    pub unit3_enabled: bool,
    /// Unit 7 record enabled (`_nv031929rm`).
    pub unit7_enabled: bool,
    /// Unit 8 record enabled (`_nv031931rm`).
    pub unit8_enabled: bool,
    /// Unit 0 supported byte (`FB+0x1330`).
    pub unit0_supported: bool,
    /// Unit 1 supported byte (`FB+0x1332`).
    pub unit1_supported: bool,
    /// Unit 3 supported byte (`GPU config +0x28c`).
    pub unit3_supported: bool,
    /// Unit 7 supported byte (`GPU config +0x2a0`).
    pub unit7_supported: bool,
    /// Unit 8 supported byte (`GPU config +0x2a2`).
    pub unit8_supported: bool,
    /// `0xc0e10108` (`_nv029290rm`): bit 0 `FB+0x1330`, bit 1 `FB+0x1332`.
    pub mask_0xc0e1_0108: u32,
}

/// Decodes GP100 ECC state from the three words and the two FB flags.
///
/// `fb_1330` is the value of `FB+0x1330` before `_nv044317rm`; on a physical GPU with bit 4 of
/// `reg_9a050c` set it becomes 1 (set-only, as stock does). `reg_9a050c` bit 0 is ignored.
pub fn gp100_ecc_decode(
    fecs: u32,
    reg_9a0470: u32,
    reg_9a050c: u32,
    fb_1330: bool,
    fb_1332: bool,
    overrides: Gp100EccOverrides,
) -> Gp100EccDecoded {
    let fecs = |bit: u32| (fecs >> bit) & 1 != 0;
    let flag_8cba = fecs(15) || fecs(19);
    let flag_8cbb = fecs(19) && fecs(16);

    // `_nv044317rm`: only a physical GPU sets `FB+0x1330` from bit 4 of `0x9a050c`.
    let fb_1330 = fb_1330 || (!overrides.virtual_gpu && (reg_9a050c & 0x10) != 0);

    // `FB+0x8cf2` (a) and `FB+0x8cb9` (b) feed `_nv044610rm`; 0x9a0470 bit 6 is unused.
    let a = overrides.fb_8cf2.unwrap_or(reg_9a0470 & 1 != 0);
    let b = overrides.child_318_bit0;
    let unit0_enabled = a && (!flag_8cba || flag_8cbb);
    let unit1_enabled = b || (flag_8cba && flag_8cbb);

    // `_nv031925rm`, `_nv031929rm`, `_nv031931rm`: the FECS primary bit wins and the override
    // byte is consulted only when that bit is clear.
    let unit3_enabled = if fecs(3) {
        fecs(0)
    } else {
        overrides.unit3_override_28b
    };
    let unit7_enabled = if fecs(7) {
        fecs(4)
    } else {
        overrides.unit7_override_29f
    };
    let unit8_enabled = if fecs(11) {
        fecs(8)
    } else {
        overrides.unit8_override_2a1
    };

    let mask_0xc0e1_0108 = u32::from(fb_1330) | (u32::from(fb_1332) << 1);
    Gp100EccDecoded {
        flag_8cba,
        flag_8cbb,
        fb_1330,
        fb_1332,
        unit0_enabled,
        unit1_enabled,
        unit3_enabled,
        unit7_enabled,
        unit8_enabled,
        unit0_supported: fb_1330,
        unit1_supported: fb_1332,
        unit3_supported: overrides.unit3_supported_28c,
        unit7_supported: overrides.unit7_supported_2a0,
        unit8_supported: overrides.unit8_supported_2a2,
        mask_0xc0e1_0108,
    }
}

/// Reads `0x409658`, `0x9a0470` and `0x9a050c` through `rd32` and decodes them as GP100 state
/// with default [`Gp100EccOverrides`].
pub fn read_gp100_ecc_state(rd32: impl FnMut(u64) -> Option<u32>) -> Option<Gp100EccDecoded> {
    read_gp100_ecc_state_with_overrides(rd32, Gp100EccOverrides::default())
}

/// Reads `0x409658`, `0x9a0470` and `0x9a050c` through `rd32` and decodes them as GP100 state
/// with caller-supplied GPU config / child-field / virtual inputs.
///
/// Refuses the whole state (`None`) on a failed read, all-ones (`0xffff_ffff`) or a PRI fault
/// word (`0xbad0_0000..=0xbadf_ffff`) in any register read: stock does not test for PRI fault
/// words and would decode arbitrary bits, while nvdriver fails closed and never falls back to
/// bit 0 of `0x9a050c`. A virtual GPU skips the `0x9a050c` read (`_nv044317rm`), so only
/// `0x409658` and `0x9a0470` are read and checked there. The initial `FB+0x1330` is 0 and
/// `FB+0x1332` is 1 (`_nv005807rm`).
pub fn read_gp100_ecc_state_with_overrides(
    mut rd32: impl FnMut(u64) -> Option<u32>,
    overrides: Gp100EccOverrides,
) -> Option<Gp100EccDecoded> {
    // Stock decodes PRI fault and all-ones words like any other (stock divergence SD-5109).
    let mut read = |addr: u64| rd32(addr).filter(|&word| !is_pri_fault_word(word));
    let fecs = read(FECS_ECC_READOUT)?;
    let reg_9a0470 = read(FBPA_ECC_STATE)?;
    // `_nv044317rm` skips this read on a virtual GPU.
    let reg_9a050c = if overrides.virtual_gpu {
        0
    } else {
        read(FBPA_ECC_CONTROL)?
    };
    Some(gp100_ecc_decode(
        fecs, reg_9a0470, reg_9a050c, false, true, overrides,
    ))
}

/// Check graphics places and FB record prerequisites for GP100 `0x2080b402`.
/// `request_word` and `fb_9e8` are the unit 6 request field and method result.
/// None means the caller must still validate the FB place for an enabled record.
pub fn gp100_ecc_place(
    decoded: &Gp100EccDecoded,
    gr: Option<&GrFloorsweeping>,
    unit: u32,
    loc: u32,
    subloc: u32,
    request_word: u32,
    fb_9e8: u32,
) -> Option<nv_rs_abi::NvStatus> {
    let exists = match unit {
        6 if request_word != fb_9e8 => false,
        0 | 5 | 6 => gr.is_some_and(|gr| {
            loc < gr.gpc_mask.count_ones()
                && gr
                    .tpc_masks
                    .get(loc as usize)
                    .is_some_and(|tpcs| subloc < tpcs.count_ones())
        }),
        8 if decoded.unit1_enabled => return None,
        9 if decoded.unit0_enabled => return None,
        8 | 9 => return Some(status::NOT_SUPPORTED),
        _ => false,
    };
    Some(if exists {
        status::OK
    } else {
        status::INVALID_ARGUMENT
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec;

    fn overrides() -> Gp100EccOverrides {
        Gp100EccOverrides::default()
    }

    #[test]
    fn vector1_all_zero_fecs_has_no_enabled_units() {
        let d = gp100_ecc_decode(0, 0, 0, false, false, overrides());
        assert!(!d.flag_8cba);
        assert!(!d.flag_8cbb);
        assert!(!d.unit3_enabled);
        assert!(!d.unit7_enabled);
        assert!(!d.unit8_enabled);
        assert!(!d.unit0_enabled);
        assert!(!d.unit1_enabled);
        assert_eq!(d.mask_0xc0e1_0108, 0);
    }

    #[test]
    fn vector2_bit15_needs_both_0x8cba_and_0x8cbb_for_units_0_and_1() {
        // fecs = 0x8000: bit 15 only -> 8cba = 1, 8cbb = 0.
        let off = gp100_ecc_decode(0x8000, 1, 0, false, false, overrides());
        assert!(off.flag_8cba);
        assert!(!off.flag_8cbb);
        assert!(!off.unit1_enabled);
        assert!(!off.unit0_enabled);

        // 8cb9 (child 0x318 bit 0) = 1 turns unit 1 on; unit 0 still needs !c || d.
        let on = gp100_ecc_decode(
            0x8000,
            1,
            0,
            false,
            false,
            Gp100EccOverrides {
                child_318_bit0: true,
                ..overrides()
            },
        );
        assert!(on.unit1_enabled);
        assert!(!on.unit0_enabled);
    }

    #[test]
    fn vector3_bits_15_16_19_enable_units_0_and_1() {
        // fecs = 0x98000: bits 15, 16, 19 -> 8cba = 1, 8cbb = 1.
        let d = gp100_ecc_decode(0x0009_8000, 1, 0, false, false, overrides());
        assert!(d.flag_8cba);
        assert!(d.flag_8cbb);
        assert!(d.unit0_enabled);
        assert!(d.unit1_enabled);
        assert!(d.unit0_supported == d.fb_1330);
        assert!(d.unit1_supported == d.fb_1332);
    }

    #[test]
    fn vector4_unit3_primary_fecs_bit_wins_over_override_28b() {
        let ov = Gp100EccOverrides {
            unit3_override_28b: true,
            ..overrides()
        };
        // bit 3 = 1, bit 0 = 0: FECS primary says off, override is ignored.
        assert!(!gp100_ecc_decode(1 << 3, 0, 0, false, false, ov).unit3_enabled);
        // bit 3 = 0, bit 0 = 1: primary clear so override decides.
        assert!(gp100_ecc_decode(1 << 0, 0, 0, false, false, ov).unit3_enabled);
        // bit 3 = 1, bit 0 = 1: enabled.
        assert!(gp100_ecc_decode((1 << 3) | 1, 0, 0, false, false, ov).unit3_enabled);
    }

    #[test]
    fn vector5_unit7_primary_fecs_bit_wins_over_override_29f() {
        let ov = Gp100EccOverrides {
            unit7_override_29f: true,
            ..overrides()
        };
        assert!(!gp100_ecc_decode(1 << 7, 0, 0, false, false, ov).unit7_enabled);
        assert!(gp100_ecc_decode(1 << 4, 0, 0, false, false, ov).unit7_enabled);
        assert!(gp100_ecc_decode((1 << 7) | (1 << 4), 0, 0, false, false, ov).unit7_enabled);
    }

    #[test]
    fn vector6_unit8_primary_fecs_bit_wins_over_override_2a1() {
        let ov = Gp100EccOverrides {
            unit8_override_2a1: true,
            ..overrides()
        };
        assert!(!gp100_ecc_decode(1 << 11, 0, 0, false, false, ov).unit8_enabled);
        assert!(gp100_ecc_decode(1 << 8, 0, 0, false, false, ov).unit8_enabled);
        assert!(gp100_ecc_decode((1 << 11) | (1 << 8), 0, 0, false, false, ov).unit8_enabled);
    }

    #[test]
    fn vector7_enabled_mask_uses_fb_1330_and_hardwired_fb_1332() {
        // Physical P100: 0x9a050c bit 4 sets FB+0x1330, FB+0x1332 is 1.
        let both = gp100_ecc_decode(0, 0, 0x10, false, true, overrides());
        assert!(both.fb_1330);
        assert!(both.fb_1332);
        assert_eq!(both.mask_0xc0e1_0108, 3);

        // Bit 4 clear, FB+0x1332 remains 1.
        let ltc_only = gp100_ecc_decode(0, 0, 0, false, true, overrides());
        assert!(!ltc_only.fb_1330);
        assert_eq!(ltc_only.mask_0xc0e1_0108, 2);

        // Virtual GPU: _nv044317rm is skipped even with bit 4 set.
        let virt = gp100_ecc_decode(
            0,
            0,
            0x10,
            false,
            true,
            Gp100EccOverrides {
                virtual_gpu: true,
                ..overrides()
            },
        );
        assert!(!virt.fb_1330);
        assert_eq!(virt.mask_0xc0e1_0108, 2);
    }

    #[test]
    fn bit0_of_0x9a050c_is_not_a_gp100_state_fallback() {
        // Bit 0 set, bit 4 clear: stock GP100 reads neither as unit/mask state.
        let d = gp100_ecc_decode(0, 0, 1, false, false, overrides());
        assert!(!d.unit0_enabled);
        assert!(!d.unit1_enabled);
        assert!(!d.unit3_enabled);
        assert!(!d.unit7_enabled);
        assert!(!d.unit8_enabled);
        assert_eq!(d.mask_0xc0e1_0108, 0);
    }

    #[test]
    fn supported_bytes_follow_fb_flags_and_config_bytes() {
        let ov = Gp100EccOverrides {
            unit3_supported_28c: true,
            unit7_supported_2a0: false,
            unit8_supported_2a2: true,
            ..overrides()
        };
        let d = gp100_ecc_decode(0, 0, 0x10, false, true, ov);
        assert!(d.unit0_supported);
        assert!(d.unit1_supported);
        assert!(d.unit3_supported);
        assert!(!d.unit7_supported);
        assert!(d.unit8_supported);
    }

    #[test]
    fn reader_rejects_failed_reads_at_each_gp100_register() {
        for (addr, name) in [
            (FECS_ECC_READOUT, "0x409658"),
            (FBPA_ECC_STATE, "0x9a0470"),
            (FBPA_ECC_CONTROL, "0x9a050c"),
        ] {
            let res = read_gp100_ecc_state(|a| if a == addr { None } else { Some(0) });
            assert!(res.is_none(), "{name} failed read must refuse");
        }
    }

    #[test]
    fn reader_rejects_pri_and_all_ones_words_before_decoding() {
        for fault in [u32::MAX, 0xbad0_0000, 0xbadf_5040, 0xbadf_ffff] {
            for bad_addr in [FECS_ECC_READOUT, FBPA_ECC_STATE, FBPA_ECC_CONTROL] {
                let res =
                    read_gp100_ecc_state(|a| if a == bad_addr { Some(fault) } else { Some(0) });
                assert!(
                    res.is_none(),
                    "fault {fault:#010x} at {bad_addr:#x} must refuse"
                );
            }
        }
    }

    #[test]
    fn reader_decodes_valid_words_and_ignores_bit0_fallback() {
        let mut seen = vec::Vec::new();
        let d = read_gp100_ecc_state(|a| {
            seen.push(a);
            Some(match a {
                FECS_ECC_READOUT => {
                    0x0009_8000 | (1 << 3) | 1 | (1 << 7) | (1 << 4) | (1 << 11) | (1 << 8)
                }
                FBPA_ECC_STATE => 1,
                FBPA_ECC_CONTROL => 0x10 | 1,
                _ => 0,
            })
        })
        .expect("valid words decode");
        assert_eq!(
            seen,
            vec![FECS_ECC_READOUT, FBPA_ECC_STATE, FBPA_ECC_CONTROL]
        );
        assert!(d.unit0_enabled);
        assert!(d.unit1_enabled);
        assert!(d.unit3_enabled);
        assert!(d.unit7_enabled);
        assert!(d.unit8_enabled);
        assert_eq!(d.mask_0xc0e1_0108, 3);
    }

    #[test]
    fn reader_skips_fbpa_control_on_a_virtual_gpu() {
        let mut seen = vec::Vec::new();
        let d = read_gp100_ecc_state_with_overrides(
            |a| {
                seen.push(a);
                match a {
                    FECS_ECC_READOUT => Some(1 << 3),
                    FBPA_ECC_STATE => Some(1),
                    FBPA_ECC_CONTROL => None,
                    _ => Some(0),
                }
            },
            Gp100EccOverrides {
                virtual_gpu: true,
                ..overrides()
            },
        )
        .expect("virtual GPU does not read 0x9a050c");
        assert_eq!(seen, vec![FECS_ECC_READOUT, FBPA_ECC_STATE]);
        assert!(d.unit0_enabled);
        assert!(!d.fb_1330);
        assert_eq!(d.mask_0xc0e1_0108, 2);
        // A physical GPU still reads and checks 0x9a050c.
        assert!(read_gp100_ecc_state_with_overrides(
            |a| if a == FBPA_ECC_CONTROL { None } else { Some(0) },
            overrides(),
        )
        .is_none());
    }

    #[test]
    fn reader_with_overrides_passes_config_child_and_virtual_inputs() {
        let d = read_gp100_ecc_state_with_overrides(
            |a| {
                Some(match a {
                    FECS_ECC_READOUT => 1 << 3,
                    FBPA_ECC_STATE => 1,
                    FBPA_ECC_CONTROL => 0x10,
                    _ => 0,
                })
            },
            Gp100EccOverrides {
                unit3_override_28b: true,
                unit3_supported_28c: true,
                child_318_bit0: true,
                virtual_gpu: true,
                ..overrides()
            },
        )
        .expect("valid words decode");
        assert!(!d.unit3_enabled);
        assert!(d.unit3_supported);
        assert!(d.unit1_enabled);
        assert!(!d.fb_1330);
        assert_eq!(d.mask_0xc0e1_0108, 2);
    }

    #[test]
    fn place_units_0_5_6_follow_gpc_and_tpc_bounds() {
        let gr = GrFloorsweeping {
            gpc_mask: 0b11_1111,
            tpc_masks: [0x7f, 0x7f, 0x7f, 0x7f, 0x3f, 0x3f, 0, 0],
        };
        let d = gp100_ecc_decode(0, 0, 0, false, false, overrides());
        for unit in [0, 5, 6] {
            assert_eq!(
                gp100_ecc_place(&d, Some(&gr), unit, 0, 6, 3, 3),
                Some(status::OK),
                "unit {unit} valid place"
            );
            assert_eq!(
                gp100_ecc_place(&d, Some(&gr), unit, 0, 7, 3, 3),
                Some(status::INVALID_ARGUMENT),
                "unit {unit} subloc past TPC count"
            );
            assert_eq!(
                gp100_ecc_place(&d, Some(&gr), unit, 4, 5, 3, 3),
                Some(status::OK),
                "unit {unit} GPC with 6 TPCs"
            );
            assert_eq!(
                gp100_ecc_place(&d, Some(&gr), unit, 4, 6, 3, 3),
                Some(status::INVALID_ARGUMENT),
                "unit {unit} subloc past that GPC's TPC count"
            );
            assert_eq!(
                gp100_ecc_place(&d, Some(&gr), unit, 6, 0, 3, 3),
                Some(status::INVALID_ARGUMENT),
                "unit {unit} inactive GPC"
            );
            assert_eq!(
                gp100_ecc_place(&d, None, unit, 0, 0, 3, 3),
                Some(status::INVALID_ARGUMENT),
                "unit {unit} without topology"
            );
        }
    }

    #[test]
    fn place_other_graphics_units_answer_invalid_argument() {
        let gr = GrFloorsweeping {
            gpc_mask: 0x3f,
            tpc_masks: [0x7f; 8],
        };
        let d = gp100_ecc_decode(0, 0, 0, false, false, overrides());
        for unit in [1, 2, 3, 4, 7, 0xa, 0xb] {
            assert_eq!(
                gp100_ecc_place(&d, Some(&gr), unit, 0, 0, 3, 3),
                Some(status::INVALID_ARGUMENT),
                "unit {unit}"
            );
        }
    }

    #[test]
    fn place_units_8_and_9_gate_on_distinct_records() {
        for (word, child, unit0, unit1) in [
            (0, false, false, false),
            (1, false, true, false),
            (0, true, false, true),
            (1, true, true, true),
        ] {
            let d = gp100_ecc_decode(
                0,
                word,
                0,
                false,
                true,
                Gp100EccOverrides {
                    child_318_bit0: child,
                    ..overrides()
                },
            );
            for (unit, enabled) in [(8, unit1), (9, unit0)] {
                assert_eq!(
                    gp100_ecc_place(&d, None, unit, 0, 0, 0, 0),
                    (!enabled).then_some(status::NOT_SUPPORTED)
                );
            }
        }
    }

    #[test]
    fn unit6_requires_matching_request_word_at_valid_place() {
        let gr = GrFloorsweeping {
            gpc_mask: 1,
            tpc_masks: [1, 0, 0, 0, 0, 0, 0, 0],
        };
        let d = Gp100EccDecoded::default();
        assert_eq!(
            gp100_ecc_place(&d, Some(&gr), 6, 0, 0, 2, 3),
            Some(status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn retained_fb_8cf2_wins_over_current_register() {
        for (word, retained) in [(0, true), (1, false)] {
            let d = read_gp100_ecc_state_with_overrides(
                |addr| Some(if addr == FBPA_ECC_STATE { word } else { 0 }),
                Gp100EccOverrides {
                    fb_8cf2: Some(retained),
                    ..overrides()
                },
            )
            .expect("valid words decode");
            assert_eq!(d.unit0_enabled, retained);
        }
    }
}
