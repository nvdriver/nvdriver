//! GP10x SOR DP link operations against the shared BAR0 mock, and the DPCD adapter against
//! the GP10x AUX register model. Register contents and drive-table values are synthetic.
extern crate std;
use super::*;
use crate::gpu::evo_v0205::{REG_PDISP_CLK_REM_SOR0, REG_PDISP_SOR0_PLL0};
use crate::gpu::gp10x_aux::tests::{AuxSink, PAD, PORT};
use crate::gpu::gp10x_aux::AuxPad;
use crate::gpu::gp10x_dp_drive::lut_index;
use crate::gpu::gp10x_sor_bringup::{LANE_MASK_MIRROR, LINK_RATE, LINK_RATE_STRIDE, SOR_LINK_CFG};
use crate::gpu::test_mmio::MockBar0;
use crate::rmapi::status::TIMEOUT;
use std::vec;
use std::vec::Vec;

const SOR: u32 = 1;
const SOFF: u32 = SOR * 0x800;

/// A drive table whose entry for (vs, pe, pc 0) is `{dc: 0x10 + vs, pe: 0x20 + pe, pu: 0x30 + vs + pe}`,
/// with (3, 0) left out.
fn luts() -> DpDriveLuts {
    let mut t = DpDriveLuts::default();
    for vs in 0..4u8 {
        for pe in 0..(4 - vs) {
            if (vs, pe) == (3, 0) {
                continue;
            }
            let i = lut_index(vs, pe, 0);
            t.drive_current[i] = 0x10 + u32::from(vs);
            t.preemphasis[i] = 0x20 + u32::from(pe);
            t.tx_pu[i] = 0x30 + u32::from(vs + pe);
            t.valid |= 1 << i;
        }
    }
    t
}

/// A link on `SOR` / sublink 0 / AUX port 0 that logs its delays into `$d`.
macro_rules! link {
    ($m:expr, $t:expr, $d:expr) => {
        Gp10xDpLink::new($m, SOR, 0, 0, $t, |us| $d.push(us)).unwrap()
    };
}

fn cfg(rate: LinkRate, lanes: u8) -> LinkConfig {
    LinkConfig {
        rate,
        lanes,
        enhanced_framing: true,
        downspread: false,
    }
}

const fn ld(swing: u8, pre_emphasis: u8) -> LaneDrive {
    LaneDrive {
        swing,
        pre_emphasis,
    }
}

const PATTERNS: [TrainingPattern; 5] = [
    TrainingPattern::Disabled,
    TrainingPattern::Tps1,
    TrainingPattern::Tps2,
    TrainingPattern::Tps3,
    TrainingPattern::Tps4,
];

#[test]
fn pattern_codes_and_bytes_and_lane_masks() {
    let codes: Vec<u32> = PATTERNS.into_iter().map(pattern_code).collect();
    assert_eq!(codes, vec![0, 1, 2, 3, 0xb]);
    // On the idle byte 0x50 (bit 6 kept): stock's encoding.
    let bytes: Vec<u32> = PATTERNS
        .into_iter()
        .map(|p| per_lane_bytes(0x50, 0x1f, pattern_bits(p), 0x1))
        .collect();
    assert_eq!(bytes, vec![0x50, 0x41, 0x42, 0x43, 0x5b]);
    // Only the masked lanes change; bits 7:5 of a rewritten byte are kept.
    assert_eq!(per_lane_bytes(0xe0e0_e0e0, 0x1f, 0x01, 0x3), 0xe0e0_e1e1);
    assert_eq!(per_lane_bytes(0x0f0f_0f0f, 0x1f, 0x10, 0xf), 0x1010_1010);
    assert_eq!(per_lane_bytes(0x1234_5678, 0x1f, 0x02, 0), 0x1234_5678);
    assert_eq!(per_lane_bytes(0x1234_5678, 0xff, 0x1ab, 0x4), 0x12ab_5678);
    assert_eq!(expected_lane_mask(4), Some(0x1f));
    assert_eq!(expected_lane_mask(3), None);
}

#[test]
fn link_config_sets_the_lane_mask_and_leaves_an_unchanged_rate_alone() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    let lc = linkctl_reg(SOR, 0);
    let clk = REG_PDISP_CLK_REM_SOR0 + SOFF;
    m.set(lc, 0x000f_4001);
    m.set(clk, 0x03d1_0040);
    link!(&mut m, &t, d)
        .set_link_config(&cfg(LinkRate::Hbr2, 4))
        .unwrap();
    // The same lane mask written back, the HBR2 code already in place: no rate write, and the
    // link enable, the 0x653064 block, 0x61c6e4 and the 0x61c130 lane mirror are not touched.
    assert_eq!(m.writes, vec![(lc, 0x000f_4001)]);
    m.writes.clear();
    link!(&mut m, &t, d)
        .set_link_config(&cfg(LinkRate::Hbr, 2))
        .unwrap();
    assert_eq!(m.writes, vec![(lc, 0x0003_4001), (clk, 0x03a9_0040)]);
    assert!(m.writes_to(LINK_RATE + LINK_RATE_STRIDE).is_empty());
    assert!(m.writes_to(SOR_LINK_CFG + SOFF).is_empty());
    assert!(m.writes_to(LANE_MASK_MIRROR + SOFF).is_empty());
    assert!(m.writes_to(LANE_ENABLE + SOFF).is_empty());
    m.writes.clear();
    let r = link!(&mut m, &t, d).set_link_config(&cfg(LinkRate::Hbr2, 3));
    assert_eq!(r, Err(NOT_SUPPORTED));
    assert!(m.writes.is_empty());
    assert!(d.is_empty());
}

#[test]
fn pattern_goes_to_the_bytes_of_the_configured_lanes() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    let pat = PATTERN + SOFF;
    m.set(pat, 0x5050_5050);
    m.set(REG_PDISP_CLK_REM_SOR0 + SOFF, 0x0050_0000);
    let mut l = link!(&mut m, &t, d);
    assert_eq!(
        l.set_training_pattern(TrainingPattern::Tps1),
        Err(INVALID_STATE),
        "no pattern before the link is configured"
    );
    l.set_link_config(&cfg(LinkRate::Hbr2, 2)).unwrap();
    for p in PATTERNS
        .into_iter()
        .skip(1)
        .chain([TrainingPattern::Disabled])
    {
        l.set_training_pattern(p).unwrap();
    }
    assert_eq!(
        m.writes_to(pat),
        vec![
            0x5050_4141,
            0x5050_4242,
            0x5050_4343,
            0x5050_5b5b,
            0x5050_5050
        ]
    );
    // One write per pattern, nothing else: no update, no sequencer, no LINKCTL change.
    assert!(m.writes_to(DP_UPDATE + SOFF).is_empty());
    assert!(m.writes_to(SEQ + SOFF).is_empty());
    assert_eq!(m.writes_to(linkctl_reg(SOR, 0)).len(), 1);
    assert_eq!(m.writes.len(), 6);
}

#[test]
fn second_sublink_pattern_register_is_0x1c_up() {
    let t = luts();
    let mut m = MockBar0::new();
    m.set(PATTERN + SOFF + 0x1c, 0x5050_5050);
    let mut l = Gp10xDpLink::new(&mut m, SOR, 1, 0, &t, |_| {}).unwrap();
    l.set_link_config(&cfg(LinkRate::Hbr2, 4)).unwrap();
    l.set_training_pattern(TrainingPattern::Tps1).unwrap();
    assert_eq!(m.writes_to(PATTERN + SOFF + 0x1c), vec![0x4141_4141]);
    assert_eq!(m.last_write(linkctl_reg(SOR, 1)), Some(0x000f_0000));
}

#[test]
fn per_lane_drive_from_the_vbios_table_as_stock() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    m.set(LANE_DRIVE + SOFF, 0xffff_ffff);
    m.set(LANE_DRIVE_HI + SOFF, 0xffff_ffff);
    m.set(LANE_MASK_MIRROR + SOFF, 0x0040_440f);
    // Lane 1 asks for more than swing 2 allows: pre-emphasis is clamped to 1. Lane 3 is not
    // active and is ignored (its entry is missing from the table).
    let lanes = [ld(1, 0), ld(2, 2), ld(0, 0), ld(3, 0)];
    link!(&mut m, &t, d).set_drive(3, &lanes).unwrap();
    assert_eq!(
        m.writes,
        vec![
            (LANE_DRIVE + SOFF, 0xff10_1211),
            (LANE_PREEMPH + SOFF, 0x0020_2120),
            // The last lane's power-up value (lane 2: 0x30 + 0) in bits 11:8, 4 bits.
            (LANE_MASK_MIRROR + SOFF, 0x0040_400f),
        ]
    );
    // No pad calibration, no delay, no commit, and the 0x61c00c nibbles keep their default.
    assert!(d.is_empty());
    assert!(m.writes_to(PAD_CAL + SOFF).is_empty());
    assert!(m.writes_to(DP_UPDATE + SOFF).is_empty());
    assert!(m.writes_to(REG_PDISP_SOR0_PLL0 + SOFF).is_empty());
}

#[test]
fn lane_3_also_sets_byte_0_of_the_hi_registers() {
    let t = luts();
    let mut m = MockBar0::new();
    m.set(LANE_DRIVE_HI + SOFF, 0xabab_abab);
    m.set(LANE_PREEMPH_HI + SOFF, 0xcdcd_cdcd);
    let mut l = Gp10xDpLink::new(&mut m, SOR, 0, 0, &t, |_| {}).unwrap();
    l.set_drive(4, &[ld(0, 0), ld(0, 0), ld(0, 0), ld(2, 1)])
        .unwrap();
    assert_eq!(m.writes_to(LANE_DRIVE + SOFF), vec![0x1210_1010]);
    assert_eq!(m.writes_to(LANE_DRIVE_HI + SOFF), vec![0xabab_ab12]);
    assert_eq!(m.writes_to(LANE_PREEMPH + SOFF), vec![0x2120_2020]);
    assert_eq!(m.writes_to(LANE_PREEMPH_HI + SOFF), vec![0xcdcd_cd21]);
    // Power-up 0x33: 4 bits of it.
    assert_eq!(m.writes_to(LANE_MASK_MIRROR + SOFF), vec![0x0000_0300]);
}

#[test]
fn drive_of_the_second_sublink_is_0x80_up() {
    let t = luts();
    let mut m = MockBar0::new();
    let mut l = Gp10xDpLink::new(&mut m, SOR, 1, 0, &t, |_| {}).unwrap();
    l.set_drive(4, &[ld(0, 1); 4]).unwrap();
    assert_eq!(m.writes_to(LANE_DRIVE + SOFF + 0x80), vec![0x1010_1010]);
    assert_eq!(m.writes_to(LANE_PREEMPH_HI + SOFF + 0x80), vec![0x21]);
    assert_eq!(m.writes_to(LANE_MASK_MIRROR + SOFF + 0x80), vec![0x100]);
}

#[test]
fn drive_entry_missing_from_the_table_is_refused() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    let r = link!(&mut m, &t, d).set_drive(4, &[ld(0, 0), ld(0, 0), ld(0, 0), ld(3, 0)]);
    assert_eq!(r, Err(NOT_SUPPORTED));
    assert!(m.writes.is_empty());
}

#[test]
fn pad_calibration_when_asked() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    m.push_reads(PAD_CAL + SOFF, &[0x0000_0108, 0x8011_0108, 0x0011_0108]);
    let mut l = link!(&mut m, &t, d);
    l.pad_cal_on_drive = true;
    l.set_drive(1, &[ld(0, 1); 4]).unwrap();
    assert_eq!(m.writes_to(PAD_CAL + SOFF), vec![0x8011_0108]);
    assert_eq!(d, vec![1]);
}

#[test]
fn pad_calibration_error_and_timeout() {
    let t = luts();
    let mut d = Vec::new();
    // Error bit already set: no op started.
    let mut m = MockBar0::new();
    m.set(PAD_CAL + SOFF, 0x1000_0000);
    let mut l = link!(&mut m, &t, d);
    l.pad_cal_on_drive = true;
    assert_eq!(l.set_drive(1, &[ld(0, 0); 4]), Err(INVALID_STATE));
    assert!(m.writes_to(PAD_CAL + SOFF).is_empty());
    // Error bit after the op.
    let mut m = MockBar0::new();
    m.push_reads(PAD_CAL + SOFF, &[0, 0x1000_0000]);
    let mut l = link!(&mut m, &t, d);
    l.pad_cal_on_drive = true;
    assert_eq!(l.set_drive(1, &[ld(0, 0); 4]), Err(INVALID_STATE));
    // Go never clears.
    let mut m = MockBar0::new();
    m.push_reads(PAD_CAL + SOFF, &[0]);
    d.clear();
    let mut l = link!(&mut m, &t, d);
    l.pad_cal_on_drive = true;
    l.pad_cal_poll = Poll {
        iters: 3,
        step_us: 4,
    };
    assert_eq!(l.set_drive(1, &[ld(0, 0); 4]), Err(TIMEOUT));
    assert_eq!(d, vec![4, 4]);
}

#[test]
fn trainability_is_bit_0_of_0x61c1e0() {
    let t = luts();
    let mut m = MockBar0::new();
    m.set(DP_TRAIN_BLOCK + SOFF, 0xfffe);
    assert_eq!(
        link!(&mut m, &t, Vec::<u32>::new()).link_trainable(),
        Ok(true)
    );
    m.set(DP_TRAIN_BLOCK + SOFF, 1);
    assert_eq!(
        link!(&mut m, &t, Vec::<u32>::new()).link_trainable(),
        Ok(false)
    );
    assert!(m.writes.is_empty());
}

#[test]
fn link_off_clears_the_enable_and_restores_the_default_drive_nibbles() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    let lc = linkctl_reg(SOR, 0);
    m.set(lc, 0x000f_4003);
    m.set(REG_PDISP_SOR0_PLL0 + SOFF, 0x1a2b_3c4d);
    link!(&mut m, &t, d).link_off().unwrap();
    assert_eq!(
        m.writes,
        vec![(lc, 0x000f_4002), (REG_PDISP_SOR0_PLL0 + SOFF, 0x1525_334d)]
    );
}

#[test]
fn stream_attributes_write_nothing_on_gp10x() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    assert_eq!(link!(&mut m, &t, d).stream_attributes(), Ok(()));
    assert!(m.writes.is_empty());
    assert!(m.reads.is_empty());
}

#[test]
fn lane_mask_is_only_read_back() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    m.set(LANE_ENABLE + SOFF, 0x1f);
    let mut l = link!(&mut m, &t, d);
    assert_eq!(l.lane_mask_matches(4), Ok(true));
    assert_eq!(l.lane_mask_matches(2), Ok(false));
    assert_eq!(l.lane_mask_matches(3), Err(INVALID_ARGUMENT));
    assert!(m.writes.is_empty());
}

#[test]
fn constructor_rejects_out_of_range_indices() {
    let t = luts();
    let mut m = MockBar0::new();
    assert!(Gp10xDpLink::new(&mut m, 8, 0, 0, &t, |_| {}).is_err());
    assert!(Gp10xDpLink::new(&mut m, 0, 2, 0, &t, |_| {}).is_err());
    assert!(Gp10xDpLink::new(&mut m, 0, 0, gp10x_aux::AUX_PORTS, &t, |_| {}).is_err());
}

#[test]
fn dpcd_reads_and_writes_go_over_the_gp10x_aux_hal() {
    let mut s = AuxSink::new();
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    let t = luts();
    let want: Vec<u8> = s.dpcd[..20].to_vec();
    {
        let mut l = Gp10xDpLink::new(&mut s, 0, 0, PORT, &t, |_| {}).unwrap();
        // 20 bytes: one full 16-byte transaction, then 4.
        let mut buf = [0u8; 20];
        l.dpcd_read(0, &mut buf).unwrap();
        assert_eq!(buf.to_vec(), want);
        l.dpcd_write(0x100, &[0x14, 0x84]).unwrap();
        // The model's read-only capability field NACKs a write.
        assert_eq!(l.dpcd_write(0x000, &[1]), Err(INVALID_DATA));
    }
    assert_eq!(s.dpcd.len(), 0x100);
    let reads: Vec<u32> = s
        .ctl_log
        .iter()
        .copied()
        .filter(|v| v & 0x0001_0000 != 0)
        .collect();
    // Native read of 16 (0x900f), native read of 4 (0x9003), native write of 2, write of 1.
    assert_eq!(
        reads.iter().map(|v| v & 0xffff).collect::<Vec<_>>(),
        vec![0x900f, 0x9003, 0x8001, 0x8000]
    );
    pad.restore(&mut s, false);
}

#[test]
fn a_short_aux_reply_is_an_error() {
    let mut s = AuxSink::new();
    s.count_override = Some(3);
    let pad = AuxPad::power_up(&mut s, PAD).unwrap();
    let t = luts();
    {
        let mut l = Gp10xDpLink::new(&mut s, 0, 0, PORT, &t, |_| {}).unwrap();
        let mut buf = [0u8; 6];
        assert_eq!(l.dpcd_read(0x20, &mut buf), Err(INVALID_DATA));
    }
    pad.restore(&mut s, false);
}

#[test]
fn a_refused_lane_count_keeps_the_configured_lanes() {
    let t = luts();
    let mut d = Vec::new();
    let mut m = MockBar0::new();
    let pat = PATTERN + SOFF;
    m.set(REG_PDISP_CLK_REM_SOR0 + SOFF, 0x0050_0000);
    let mut l = link!(&mut m, &t, d);
    l.set_link_config(&cfg(LinkRate::Hbr2, 4)).unwrap();
    l.set_training_pattern(TrainingPattern::Tps1).unwrap();
    assert_eq!(
        l.set_link_config(&cfg(LinkRate::Hbr2, 3)),
        Err(NOT_SUPPORTED)
    );
    // Still four lanes configured: the pattern can be turned off.
    l.set_training_pattern(TrainingPattern::Disabled).unwrap();
    assert_eq!(m.writes_to(pat).len(), 2);
}
