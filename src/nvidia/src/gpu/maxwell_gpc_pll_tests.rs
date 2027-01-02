use super::*;
use crate::gpu::chip_arch::BootId;
extern crate std;
use std::{vec, vec::Vec};

#[path = "maxwell_gpc_pll_vectors.rs"]
mod vectors;

const GM107: u32 = 0x117;
const GM204: u32 = 0x124;
const ENTRY: usize = 0x405;
const RECORD: usize = 0x440;
const NOISE: usize = 0x500;

fn chip(chip_id: u32) -> BootId {
    BootId::from_pmc_boot(0, chip_id << 20)
}

/// The tables with the values that the VBIOS images of these chips have: entry 8 of the PLL Info Table, and the
/// noise-aware PLL table.
fn rom(chip_id: u32) -> Vec<u8> {
    let mut r = vec![0xff; 0x1000];
    r[0x100..0x10b].copy_from_slice(b"\xff\xb8BIT\0\x00\x01\x0c\x08\x01");
    let sum = r[0x100..0x10b].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    r[0x10b] = 0u8.wrapping_sub(sum);
    r[0x10c..0x114].copy_from_slice(&[b'C', 1, 16, 0, 0x00, 0x03, 0, 0]);
    r[0x300..0x310].fill(0);
    put(&mut r, 0x308, &[0x400]);
    put(&mut r, 0x30e, &[NOISE as u16]);
    r[0x400..0x405].copy_from_slice(&[0x40, 5, 16, 1, 16]);
    r[ENTRY..ENTRY + 7].copy_from_slice(&[8, RECORD as u8, 4, 0x00, 0x70, 0x13, 0]);
    put(&mut r, ENTRY + 7, &[405, 405]);
    r[ENTRY + 11] = 2;
    let old = chip_id == GM107;
    let (switch, high, low, p) = if old {
        ([1400, 1600], [1200, 2404], [800, 1600], 63)
    } else {
        ([1600, 1800], [1400, 2800], [900, 1800], 2)
    };
    put(&mut r, ENTRY + 12, &switch);
    for (at, vco, input, m) in [(RECORD, high, 50, 8), (RECORD + 16, low, 40, 10)] {
        put(&mut r, at, &[vco[0], vco[1], input, 110]);
        r[at + 8..at + 14].copy_from_slice(&[m, m, 8, 255, 1, p]);
    }
    let sizes = if old { [0x10, 11, 7] } else { [0x20, 11, 9] };
    r[NOISE..NOISE + 3].copy_from_slice(&sizes);
    r[NOISE + 3..NOISE + 11].copy_from_slice(&[1, 1, 7, 82, 0xd8, 0x27, 5, 5]);
    r[NOISE + 11] = if old { 0 } else { 8 };
    if !old {
        r[NOISE + 12..NOISE + 16].copy_from_slice(&(-693i32).to_le_bytes());
        r[NOISE + 16..NOISE + 20].copy_from_slice(&1_100_837i32.to_le_bytes());
    }
    r
}

fn put(r: &mut [u8], at: usize, words: &[u16]) {
    for (index, word) in words.iter().enumerate() {
        r[at + 2 * index..at + 2 * index + 2].copy_from_slice(&word.to_le_bytes());
    }
}

fn pll(r: &[u8], chip_id: u32) -> Result<GpcPll, Refusal> {
    let read = |at: u32| {
        r.get(at as usize..at as usize + 4)
            .map(|word| le32(word, 0))
    };
    GpcPll::from_image(&mut VbiosImage::open(read, true).unwrap(), chip(chip_id))
}

fn values(setting: &Setting, detector: &Detector, uv: u32) -> [i64; 6] {
    let &Setting {
        m,
        n,
        p,
        sdm,
        scale,
        ..
    } = setting;
    [
        m.into(),
        n.into(),
        p.into(),
        sdm.into(),
        scale.into(),
        detector.steps(uv),
    ]
}

fn range(index: u8) -> Range {
    [Range::High, Range::Low][usize::from(index)]
}

#[test]
fn gm107_settings_are_those_of_stock() {
    let pll = pll(&rom(GM107), GM107).unwrap();
    let mut refused = 0;
    for &(fuse, at, uv, khz, used, want) in vectors::GM107 {
        let detector = Detector::gm107(fuse, 0xe600_0000 | at << 8).unwrap();
        let setting = pll.setting(khz, uv, &detector, Range::High);
        let Some(setting) = setting.filter(|_| want[0] != 0) else {
            assert!(setting.is_none() && want[0] == 0, "{khz} kHz {uv} uV");
            refused += 1;
            continue;
        };
        assert_eq!(setting.range, range(used), "{khz} kHz");
        assert_eq!(values(&setting, &detector, uv), want, "{khz} kHz {uv} uV");
        assert!(setting.khz.abs_diff(khz) < khz / 500, "{setting:?}");
    }
    assert_eq!(refused, 4);
}

#[test]
fn gm20x_settings_are_those_of_stock() {
    let pll = pll(&rom(GM204), GM204).unwrap();
    let mut refused = 0;
    for &(zero_uv, step_uv, uv, khz, in_use, used, want) in vectors::GM20X {
        let detector = Detector::new(zero_uv, step_uv).unwrap();
        let setting = pll.setting(khz, uv, &detector, range(in_use));
        // Stock gives an N below 0 when the part of the voltage is above the whole multiplier.
        let Some(setting) = setting.filter(|_| want[1] > 0) else {
            assert!(setting.is_none() && want[1] < 0, "{khz} kHz {uv} uV");
            refused += 1;
            continue;
        };
        assert_eq!(setting.range, range(used), "{khz} kHz");
        assert_eq!(values(&setting, &detector, uv), want, "{khz} kHz {uv} uV");
    }
    assert_eq!(refused, 1);
}

#[test]
fn between_the_switch_clocks_the_range_stays() {
    let pll = pll(&rom(GM107), GM107).unwrap();
    let detector = Detector::new(900_000, 9_000).unwrap();
    let used = |khz, in_use| {
        let setting = pll.setting(khz, 1_000_000, &detector, in_use);
        setting.unwrap().range
    };
    for in_use in [Range::High, Range::Low] {
        assert_eq!(used(1_399_999, in_use), Range::Low);
        assert_eq!(used(1_400_000, in_use), in_use);
        assert_eq!(used(1_600_000, in_use), in_use);
        assert_eq!(used(1_600_001, in_use), Range::High);
    }
}

#[test]
fn only_n_and_the_fraction_can_slide() {
    let pll = pll(&rom(GM107), GM107).unwrap();
    let detector = Detector::new(900_000, 9_000).unwrap();
    let at = |khz, in_use| pll.setting(khz, 1_000_000, &detector, in_use).unwrap();
    let high = at(2_000_000, Range::High);
    assert!(high.slides_to(&at(2_200_000, Range::High)));
    assert!(!high.slides_to(&at(810_000, Range::High)));
}

#[test]
fn a_fuse_without_a_slope_is_no_detector() {
    assert_eq!(Detector::gm107(0x0000_3ff0, 0), None);
    assert_eq!(
        Detector::gm107(0x4900_0000 | 250 << 14 | 800 << 4 | 7, 0xe600_0200),
        Detector::new(800_700 + 2 * 9_250 + 11_000, 9_250)
    );
}

#[test]
fn values_far_outside_give_no_setting_and_no_panic() {
    assert_eq!(Detector::new(900_000, 0), None);
    assert_eq!(Detector::new(ZERO_MAX_UV + 1, 9_000), None);
    for chip_id in [GM107, GM204] {
        let mut wild = rom(chip_id);
        put(&mut wild, ENTRY + 7, &[u16::MAX, u16::MAX]);
        for at in [RECORD, RECORD + 16] {
            put(&mut wild, at, &[1, u16::MAX, 0, u16::MAX]);
            wild[at + 8..at + 14].copy_from_slice(&[0, 255, 0, 255, 0, 255]);
        }
        for image in [rom(chip_id), wild] {
            let pll = pll(&image, chip_id).unwrap();
            for detector in [Detector::new(ZERO_MAX_UV, 1), Detector::new(0, 1)] {
                for khz in [0, 1, 405_000, 2_000_000, u32::MAX] {
                    for uv in [0, 1_000_000, RAIL_MAX_UV, u32::MAX] {
                        let setting = pll.setting(khz, uv, &detector.unwrap(), Range::High);
                        assert!(setting.is_none() || khz != 0 && uv <= RAIL_MAX_UV);
                    }
                }
            }
        }
    }
}

#[test]
fn a_scale_or_a_p_that_its_register_cannot_hold_gives_no_setting() {
    let detector = Detector::new(900_000, 9_000).unwrap();
    let setting = |change: fn(&mut Vec<u8>)| {
        let mut r = rom(GM204);
        change(&mut r);
        let pll = pll(&r, GM204).unwrap();
        pll.setting(1_000_000, 990_000, &detector, Range::High)
    };
    fn scale(r: &mut [u8], scale: i32) {
        r[NOISE + 12..NOISE + 16].fill(0);
        r[NOISE + 16..NOISE + 20].copy_from_slice(&(scale * 10_000).to_le_bytes());
    }
    assert_eq!(setting(|r| scale(r, 127)).unwrap().scale, 127);
    assert_eq!(setting(|r| scale(r, 128)), None);

    fn p_only(r: &mut [u8], p: u8) {
        put(r, RECORD + 16, &[50_000, 65_000, 40, 110]);
        r[RECORD + 16 + 8..][..6].copy_from_slice(&[1, 1, 8, 255, p, p]);
    }
    assert_eq!(setting(|r| p_only(r, 63)).unwrap().p, 63);
    assert_eq!(setting(|r| p_only(r, 64)), None);
}

#[test]
fn an_image_without_the_tables_is_refused() {
    let refusal = |change: fn(&mut Vec<u8>)| {
        let mut r = rom(GM204);
        change(&mut r);
        pll(&r, GM204).unwrap_err()
    };
    assert_eq!(pll(&rom(GM204), 0x134).unwrap_err(), Refusal::Chip);
    assert_eq!(
        refusal(|r| r[ENTRY] = 7),
        Refusal::Limits(vbios_memclk::Refusal::PllEntry(8))
    );
    assert_eq!(refusal(|r| r[ENTRY + 11] = 1), Refusal::Entry);
    assert_eq!(refusal(|r| r[0x404] = 0), Refusal::Entry);
    assert_eq!(refusal(|r| r[0x404] = 13), Refusal::Entry);
    assert_eq!(refusal(|r| put(r, ENTRY + 7, &[810])), Refusal::Entry);
    assert_eq!(refusal(|r| put(r, ENTRY + 12, &[1900])), Refusal::Entry);
    assert_eq!(refusal(|r| put(r, RECORD + 16, &[0])), Refusal::Entry);
    assert_eq!(refusal(|r| r[RECORD + 12..][..2].fill(0)), Refusal::Entry);
    assert_eq!(refusal(|r| r[RECORD + 16 + 9] = 9), Refusal::Entry);
    assert_eq!(refusal(|r| r[RECORD + 11] = 7), Refusal::Entry);
    assert_eq!(refusal(|r| put(r, RECORD + 2, &[1399])), Refusal::Entry);
    assert_eq!(refusal(|r| r[NOISE + 4] = 0), Refusal::NoiseAwareOff);
    assert_eq!(
        refusal(|r| r[NOISE] = 0x30),
        Refusal::NoiseTable(VbiosError::Version)
    );
    assert_eq!(
        refusal(|r| r[NOISE + 11] = 7),
        Refusal::NoiseTable(VbiosError::Absent)
    );
}
