//! GSP-RM 580 programmable clock-domain VF offset parsing and patching.
//!
//! Matches NVML's live `nvmlDeviceSetGpcClkVfOffset` / `nvmlDeviceSetMemClkVfOffset`
//! sequence observed on Ada (`AD107`) GSP-RM 580.196.07:
//! - `0x2080_9029` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_INFO`, 904 B):
//!   - `+0x00`: `objMask: u32`
//!   - `+0x04`: `progMask: u32` (bitmask of programmable domains)
//!   - `+0x08 + i * 28` (`i in 0..32`): per-domain descriptor
//!     - `+0x04`: `domain: u32` (`0x01` = GPCCLK, `0x10` = MCLK)
//!     - `+0x10`: `freq_delta_max_khz: i32`
//!     - `+0x14`: `freq_delta_min_khz: i32`
//! - `0x2080_9030` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_CONTROL`, 1544 B) /
//!   `0x2080_d031` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_SET_CONTROL`, 1544 B):
//!   - `+0x00`: `objMask: u32`, `+0x04`: `progMask: u32`
//!   - `+0x08 + i * 48`: per-domain control record
//!     - `+0x08`: `delta_khz: i32` (signed real clock offset in kHz)

use crate::le::{get, set};

pub const CMD_CLK_DOMAINS_GET_INFO: u32 = 0x2080_9029;
pub const CMD_CLK_DOMAINS_GET_CONTROL: u32 = 0x2080_9030;
pub const CMD_CLK_DOMAINS_SET_CONTROL: u32 = 0x2080_d031;

pub const GET_INFO_BYTES: usize = 904;
pub const CONTROL_BYTES: usize = 1544;

const HEADER_BYTES: usize = 8;
const MAX_DOMAINS: usize = 32;
const INFO_STRIDE: usize = 28;
const CTRL_STRIDE: usize = 48;

pub const CLK_DOMAIN_GPCCLK: u32 = 0x0000_0001;
pub const CLK_DOMAIN_MCLK: u32 = 0x0000_0010;

/// One programmable clock domain entry extracted from `0x2080_9029`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainRange {
    pub index: u8,
    pub min_khz: i32,
    pub max_khz: i32,
}

impl DomainRange {
    /// Clamps `target_khz` to the VBIOS-advertised `[min_khz, max_khz]` range.
    #[inline]
    pub fn clamp_khz(self, target_khz: i64) -> i32 {
        let lo = i64::from(self.min_khz);
        let hi = i64::from(self.max_khz);
        if lo > hi {
            return 0;
        }
        target_khz.clamp(lo, hi) as i32
    }
}

/// Discovered programmable `GPCCLK` and `MCLK` slots from `0x2080_9029`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProgDomains {
    pub prog_mask: u32,
    pub gpc: Option<DomainRange>,
    pub mclk: Option<DomainRange>,
}

/// Result of patching a `0x2080_9030` control buffer for `0x2080_d031`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppliedOffsets {
    pub gpc_khz: i32,
    pub mclk_khz: i32,
    /// Bit 0 = GPCCLK patched, bit 1 = MCLK patched.
    pub patched_mask: u32,
}

/// Parses `0x2080_9029` (`GET_INFO`, 904 B) and returns programmable GPCCLK/MCLK ranges.
#[inline(never)]
pub fn parse_prog_domains(info: &[u8]) -> Option<ProgDomains> {
    if info.len() < GET_INFO_BYTES {
        return None;
    }
    let obj_mask = get::u32(info, 0)?;
    let prog_mask = get::u32(info, 4)? & obj_mask;
    let mut out = ProgDomains {
        prog_mask,
        gpc: None,
        mclk: None,
    };
    let mut i = 0usize;
    while i < MAX_DOMAINS {
        if (prog_mask & (1u32 << i)) != 0 {
            let base = HEADER_BYTES + i * INFO_STRIDE;
            let domain = get::u32(info, base + 0x04)?;
            let max_khz = get::u32(info, base + 0x10)? as i32;
            let min_khz = get::u32(info, base + 0x14)? as i32;
            if min_khz <= max_khz {
                let range = DomainRange {
                    index: i as u8,
                    min_khz,
                    max_khz,
                };
                if domain == CLK_DOMAIN_GPCCLK && out.gpc.is_none() {
                    out.gpc = Some(range);
                } else if domain == CLK_DOMAIN_MCLK && out.mclk.is_none() {
                    out.mclk = Some(range);
                }
            }
        }
        i += 1;
    }
    Some(out)
}

/// Prepares a `0x2080_9030` (`GET_CONTROL`, 1544 B) request buffer with the
/// `progMask` from `0x2080_9029` at offset `+0x04` (required input for GSP-RM).
#[inline(never)]
pub fn prepare_get_control(domains: &ProgDomains, control: &mut [u8]) {
    crate::le::idx::zero(control);
    set::u32(control, 4, domains.prog_mask);
}

/// Patches a `0x2080_9030` (`GET_CONTROL`, 1544 B) reply buffer in place for `0x2080_d031`.
///
/// - `gpc_offset_mhz`: core offset in MHz (`1 MHz = 1000 kHz`).
/// - `mem_offset_mhz`: effective memory offset in MHz matching NVML
///   `nvmlDeviceSetMemClkVfOffset` (`1 MHz effective = 500 kHz` real MCLK).
///
/// A zero offset leaves that domain untouched. Non-zero offsets are clamped to the
/// VBIOS `[min_khz, max_khz]` range discovered from `0x2080_9029`.
#[inline(never)]
pub fn patch_control_offsets(
    domains: &ProgDomains,
    control: &mut [u8],
    gpc_offset_mhz: i32,
    mem_offset_mhz: i32,
) -> AppliedOffsets {
    let mut out = AppliedOffsets::default();
    if control.len() < CONTROL_BYTES {
        return out;
    }
    let obj_mask = get::u32(control, 0).unwrap_or(0);
    let prog_mask = get::u32(control, 4).unwrap_or(0) & obj_mask;
    if gpc_offset_mhz != 0 {
        if let Some(gpc) = domains.gpc {
            let idx = usize::from(gpc.index);
            if idx < MAX_DOMAINS && (prog_mask & (1u32 << idx)) != 0 {
                let khz = gpc.clamp_khz(i64::from(gpc_offset_mhz).saturating_mul(1000));
                if khz != 0 {
                    set::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08, khz as u32);
                    out.gpc_khz = khz;
                    out.patched_mask |= 1;
                }
            }
        }
    }
    if mem_offset_mhz != 0 {
        if let Some(mclk) = domains.mclk {
            let idx = usize::from(mclk.index);
            if idx < MAX_DOMAINS && (prog_mask & (1u32 << idx)) != 0 {
                let khz = mclk.clamp_khz(i64::from(mem_offset_mhz).saturating_mul(500));
                if khz != 0 {
                    set::u32(control, HEADER_BYTES + idx * CTRL_STRIDE + 0x08, khz as u32);
                    out.mclk_khz = khz;
                    out.patched_mask |= 2;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtx4060_info_fixture() -> [u8; GET_INFO_BYTES] {
        let mut buf = [0u8; GET_INFO_BYTES];
        // Observed RTX 4060 (AD107) 0x2080_9029 reply
        set::u32(&mut buf, 0x00, 0x0000_00ff);
        set::u32(&mut buf, 0x04, 0x0000_0003);
        // Domain 0: GPCCLK [-1000 MHz, +1000 MHz]
        set::u32(&mut buf, 0x08, 0x0000_0101);
        set::u32(&mut buf, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut buf, 0x10, 0x0000_0001);
        set::u32(&mut buf, 0x18, 1_000_000u32);
        set::u32(&mut buf, 0x1c, (-1_000_000i32) as u32);
        // Domain 1: MCLK [-1000 MHz real, +3000 MHz real] ([-2000, +6000] effective)
        set::u32(&mut buf, 0x24, 0x0000_0101);
        set::u32(&mut buf, 0x28, CLK_DOMAIN_MCLK);
        set::u32(&mut buf, 0x2c, 0x0000_0004);
        set::u32(&mut buf, 0x34, 3_000_000u32);
        set::u32(&mut buf, 0x38, (-1_000_000i32) as u32);
        buf
    }

    fn rtx4060_ctrl_fixture() -> [u8; CONTROL_BYTES] {
        let mut buf = [0u8; CONTROL_BYTES];
        set::u32(&mut buf, 0x00, 0x0000_00ff);
        set::u32(&mut buf, 0x04, 0x0000_0003);
        set::u32(&mut buf, 0x08, 0x0000_0101);
        set::u32(&mut buf, 0x38, 0x0000_0101);
        buf
    }

    #[test]
    fn parses_rtx4060_domains_and_patches_exact_nvml_offsets() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).expect("valid 904-byte info");
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: -1_000_000,
                max_khz: 1_000_000,
            })
        );
        assert_eq!(
            domains.mclk,
            Some(DomainRange {
                index: 1,
                min_khz: -1_000_000,
                max_khz: 3_000_000,
            })
        );

        assert_eq!(domains.prog_mask, 0x0000_0003);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 0), Some(0));
        assert_eq!(get::u32(&req, 4), Some(0x0000_0003));
        assert_eq!(get::u32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 150, 500);
        assert_eq!(applied.gpc_khz, 150_000);
        assert_eq!(applied.mclk_khz, 250_000);
        assert_eq!(applied.patched_mask, 3);
        // Must match exact observed NVML diff offsets: 0x0010 and 0x0040.
        assert_eq!(get::u32(&ctrl, 0x0010), Some(150_000));
        assert_eq!(get::u32(&ctrl, 0x0040), Some(250_000));
    }

    #[test]
    fn clamps_extreme_and_negative_offsets_to_vbios_bounds() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        assert_eq!(domains.prog_mask, 0x0000_0003);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 0), Some(0));
        assert_eq!(get::u32(&req, 4), Some(0x0000_0003));
        assert_eq!(get::u32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 5000, -9000);
        assert_eq!(applied.gpc_khz, 1_000_000);
        assert_eq!(applied.mclk_khz, -1_000_000);
        assert_eq!(applied.patched_mask, 3);
        assert_eq!(get::u32(&ctrl, 0x0010), Some(1_000_000));
        assert_eq!(get::u32(&ctrl, 0x0040), Some((-1_000_000i32) as u32));
    }

    #[test]
    fn rejects_short_buffers_and_noop_zero_offsets() {
        assert!(parse_prog_domains(&[0u8; 64]).is_none());
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        assert_eq!(domains.prog_mask, 0x0000_0003);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 0), Some(0));
        assert_eq!(get::u32(&req, 4), Some(0x0000_0003));
        assert_eq!(get::u32(&req, 8), Some(0));

        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, 0, 0);
        assert_eq!(applied, AppliedOffsets::default());
        assert_eq!(get::u32(&ctrl, 0x0010), Some(0));
        assert_eq!(get::u32(&ctrl, 0x0040), Some(0));
    }

    #[test]
    fn parse_masks_domains_by_obj_mask_and_drops_unusable_slots() {
        // objMask admits only domain 0; progMask names both 0 and 1. The MCLK entry at
        // index 1 is present in the buffer but must not be discovered or patched.
        let mut info = [0u8; GET_INFO_BYTES];
        set::u32(&mut info, 0x00, 0x1);
        set::u32(&mut info, 0x04, 0x3);
        set::u32(&mut info, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut info, 0x18, 500_000);
        set::u32(&mut info, 0x1c, (-500_000i32) as u32);
        set::u32(&mut info, 0x28, CLK_DOMAIN_MCLK);
        set::u32(&mut info, 0x34, 3_000_000);
        set::u32(&mut info, 0x38, (-1_000_000i32) as u32);
        let domains = parse_prog_domains(&info).expect("valid 904-byte info");
        assert_eq!(domains.prog_mask, 0x1);
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: -500_000,
                max_khz: 500_000,
            })
        );
        assert_eq!(domains.mclk, None);
        let mut req = [0xffu8; CONTROL_BYTES];
        prepare_get_control(&domains, &mut req);
        assert_eq!(get::u32(&req, 4), Some(0x1));

        // Even a control buffer naming domain 1 in both masks cannot patch it.
        let mut ctrl = [0u8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0x3);
        set::u32(&mut ctrl, 4, 0x3);
        set::u32(&mut ctrl, 8 + CTRL_STRIDE + 0x08, 0x1111_2222);
        let applied = patch_control_offsets(&domains, &mut ctrl, 200, 500);
        assert_eq!(applied.gpc_khz, 200_000);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(get::u32(&ctrl, 0x10), Some(200_000));
        assert_eq!(get::u32(&ctrl, 8 + CTRL_STRIDE + 0x08), Some(0x1111_2222));

        // min > max is unusable: the slot is skipped, and clamp_khz itself returns 0.
        let mut inverted = [0u8; GET_INFO_BYTES];
        set::u32(&mut inverted, 0x00, 0xff);
        set::u32(&mut inverted, 0x04, 0x1);
        set::u32(&mut inverted, 0x0c, CLK_DOMAIN_GPCCLK);
        set::u32(&mut inverted, 0x18, 100_000);
        set::u32(&mut inverted, 0x1c, 200_000);
        let bad = parse_prog_domains(&inverted).expect("valid 904-byte info");
        assert_eq!(bad.prog_mask, 1);
        assert_eq!(bad.gpc, None);
        assert_eq!(
            DomainRange {
                index: 0,
                min_khz: 200_000,
                max_khz: 100_000,
            }
            .clamp_khz(150_000),
            0
        );
        let mut ctrl = rtx4060_ctrl_fixture();
        let before = ctrl;
        assert_eq!(
            patch_control_offsets(&bad, &mut ctrl, 100, 500),
            AppliedOffsets::default()
        );
        assert_eq!(ctrl, before);

        // Only the first valid slot of each domain type is kept.
        let mut duplicate = [0u8; GET_INFO_BYTES];
        set::u32(&mut duplicate, 0x00, 0x7);
        set::u32(&mut duplicate, 0x04, 0x7);
        let slot = |i: usize| HEADER_BYTES + i * INFO_STRIDE;
        for (i, domain, max_khz) in [
            (0, CLK_DOMAIN_GPCCLK, 100_000u32),
            (1, CLK_DOMAIN_MCLK, 100_000),
            (2, CLK_DOMAIN_GPCCLK, 500_000),
        ] {
            let base = slot(i);
            set::u32(&mut duplicate, base + 0x04, domain);
            set::u32(&mut duplicate, base + 0x10, max_khz);
            set::u32(&mut duplicate, base + 0x14, 0);
        }
        let first = parse_prog_domains(&duplicate).expect("valid 904-byte info");
        assert_eq!(first.prog_mask, 0x7);
        assert_eq!(
            first.gpc,
            Some(DomainRange {
                index: 0,
                min_khz: 0,
                max_khz: 100_000,
            })
        );
        assert_eq!(
            first.mclk,
            Some(DomainRange {
                index: 1,
                min_khz: 0,
                max_khz: 100_000,
            })
        );
    }

    #[test]
    fn last_slot_domains_patch_only_their_delta_fields() {
        // Index 31 is the last 28-byte GET_INFO descriptor and the last 48-byte control
        // record that still fits: 8 + 31*48 + 8 = 1504 (4 bytes through 1507 < 1544).
        let mut info = [0u8; GET_INFO_BYTES];
        set::u32(&mut info, 0x00, 0xc000_0000);
        set::u32(&mut info, 0x04, 0xc000_0000);
        let info_base_31 = HEADER_BYTES + 31 * INFO_STRIDE;
        assert_eq!(info_base_31 + INFO_STRIDE, GET_INFO_BYTES);
        assert_eq!(info_base_31 + 0x14 + 4, GET_INFO_BYTES - 4);
        set::u32(&mut info, info_base_31 + 0x04, CLK_DOMAIN_GPCCLK);
        set::u32(&mut info, info_base_31 + 0x10, 200_000);
        set::u32(&mut info, info_base_31 + 0x14, (-100_000i32) as u32);
        let info_base_30 = HEADER_BYTES + 30 * INFO_STRIDE;
        set::u32(&mut info, info_base_30 + 0x04, CLK_DOMAIN_MCLK);
        set::u32(&mut info, info_base_30 + 0x10, 400_000);
        set::u32(&mut info, info_base_30 + 0x14, (-200_000i32) as u32);
        let domains = parse_prog_domains(&info).expect("valid last-slot info");
        assert_eq!(domains.prog_mask, 0xc000_0000);
        assert_eq!(
            domains.gpc,
            Some(DomainRange {
                index: 31,
                min_khz: -100_000,
                max_khz: 200_000,
            })
        );
        assert_eq!(
            domains.mclk,
            Some(DomainRange {
                index: 30,
                min_khz: -200_000,
                max_khz: 400_000,
            })
        );

        let mut ctrl = [0x5au8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0xc000_0000);
        set::u32(&mut ctrl, 4, 0xc000_0000);
        let applied = patch_control_offsets(&domains, &mut ctrl, 125, 600);
        assert_eq!(applied.gpc_khz, 125_000);
        assert_eq!(applied.mclk_khz, 300_000);
        assert_eq!(applied.patched_mask, 3);
        let gpc_off = 8 + 31 * CTRL_STRIDE + 0x08;
        let mclk_off = 8 + 30 * CTRL_STRIDE + 0x08;
        assert_eq!(gpc_off + 4, 1508);
        assert!(gpc_off >= CONTROL_BYTES - 40);
        assert_eq!(get::u32(&ctrl, gpc_off), Some(125_000));
        assert_eq!(get::u32(&ctrl, mclk_off), Some(300_000));
        // Every other byte stays as it was: only the two 4-byte delta fields changed.
        for (i, &b) in ctrl.iter().enumerate() {
            let expected = if (i < 8)
                || (gpc_off..gpc_off + 4).contains(&i)
                || (mclk_off..mclk_off + 4).contains(&i)
            {
                continue;
            } else {
                0x5a
            };
            assert_eq!(b, expected, "byte {i:#x}");
        }
    }

    #[test]
    fn control_masks_gate_patching_and_bad_inputs_are_untouched() {
        let info = rtx4060_info_fixture();
        let domains = parse_prog_domains(&info).unwrap();
        let gpc_off = 0x10;
        let mclk_off = 0x40;

        // Control buffer objMask omits domain 1: MCLK is not patched even though its
        // progMask bit is set and the discovered MCLK range is present.
        let mut ctrl = [0u8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0x1);
        set::u32(&mut ctrl, 4, 0x3);
        set::u32(&mut ctrl, mclk_off, 0x1111_2222);
        let applied = patch_control_offsets(&domains, &mut ctrl, 100, 500);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(get::u32(&ctrl, gpc_off), Some(100_000));
        assert_eq!(get::u32(&ctrl, mclk_off), Some(0x1111_2222));

        // Control buffer progMask omits domain 1: same result even with objMask = 0x3.
        let mut ctrl = [0u8; CONTROL_BYTES];
        set::u32(&mut ctrl, 0, 0x3);
        set::u32(&mut ctrl, 4, 0x1);
        set::u32(&mut ctrl, mclk_off, 0x3333_4444);
        let applied = patch_control_offsets(&domains, &mut ctrl, 100, 500);
        assert_eq!(applied.patched_mask, 1);
        assert_eq!(applied.mclk_khz, 0);
        assert_eq!(get::u32(&ctrl, gpc_off), Some(100_000));
        assert_eq!(get::u32(&ctrl, mclk_off), Some(0x3333_4444));

        // A short control buffer is refused without touching any byte.
        let mut short = [0x5au8; CONTROL_BYTES - 1];
        let before = short;
        assert_eq!(
            patch_control_offsets(&domains, &mut short, 100, 500),
            AppliedOffsets::default()
        );
        assert_eq!(short, before);

        // Zero offsets leave pre-existing nonzero delta bytes alone.
        let mut ctrl = rtx4060_ctrl_fixture();
        set::u32(&mut ctrl, gpc_off, 0x1234_5678);
        set::u32(&mut ctrl, mclk_off, 0x9abc_def0);
        let before = ctrl;
        assert_eq!(
            patch_control_offsets(&domains, &mut ctrl, 0, 0),
            AppliedOffsets::default()
        );
        assert_eq!(ctrl, before);

        // Saturated i32 MHz requests clamp to the advertised kHz bounds without overflow.
        let mut ctrl = rtx4060_ctrl_fixture();
        let applied = patch_control_offsets(&domains, &mut ctrl, i32::MAX, i32::MIN);
        assert_eq!(applied.gpc_khz, 1_000_000);
        assert_eq!(applied.mclk_khz, -1_000_000);
        assert_eq!(applied.patched_mask, 3);

        // prepare_get_control zeroes its whole buffer and tolerates tiny buffers.
        let mut tiny = [0xffu8; 4];
        prepare_get_control(&domains, &mut tiny);
        assert_eq!(tiny, [0u8; 4]);
        let mut big = [0xffu8; CONTROL_BYTES + 8];
        prepare_get_control(&domains, &mut big);
        assert_eq!(get::u32(&big, 4), Some(0x3));
        assert!(big[..4].iter().all(|&b| b == 0));
        assert!(big[8..].iter().all(|&b| b == 0));
    }
}
