extern crate std;

use super::*;
use crate::gpu::wpr_blob::tests::sha256;
use std::vec;
use std::vec::Vec;

const BIT: u32 = 0;
const TOKEN: usize = 0x20;
const DOMAINS: usize = 0x40;
const PROGS: usize = 0xc0;
const NAFLLS: usize = 0x340;
const ADCS: usize = 0x400;
const CONTROLLERS: usize = 0x440;
const END: usize = CONTROLLERS + 7 + 42 * 10;
const BASE: u32 = 0x200;
const EXPANSION: u32 = 0x40;

const CALIBRATION: [(i8, i8); ADC_COUNT] = [
    (-64, 15),
    (63, -16),
    (0, 0),
    (1, -2),
    (-3, 4),
    (5, -6),
    (-7, 8),
];

fn synthetic_clk_rom(mclk: u16, gain: u32, limit: i32) -> Vec<u8> {
    let mut rom = vec![0; END];
    rom[..18].copy_from_slice(&[
        0xff,
        0xb8,
        b'B',
        b'I',
        b'T',
        0,
        0,
        1,
        12,
        6,
        1,
        0,
        b'C',
        2,
        28,
        0,
        TOKEN as u8,
        0,
    ]);
    for (i, table) in [DOMAINS, PROGS, NAFLLS, ADCS, CONTROLLERS]
        .into_iter()
        .enumerate()
    {
        let pointer = if table as u32 > BASE {
            table as u32 - EXPANSION
        } else {
            table as u32
        };
        idx::put_u32(&mut rom, TOKEN + 8 + i * 4, pointer);
    }

    rom[DOMAINS..DOMAINS + 7].copy_from_slice(&[0x10, 7, 9, 10, 3, 0xe8, 3]);
    for (i, (kind, first, last, fixed_or_master)) in [
        (1, 4, 4, 0),
        (2, 8, 8, 0),
        (1, 3, 3, 0),
        (2, 9, 9, 0),
        (2, 5, 7, 7),
        (2, 10, 10, 0),
        (0, 255, 255, 540),
        (1, 0, 2, 0),
        (0, 255, 255, 3),
        (0, 255, 255, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let row = &mut rom[DOMAINS + 7 + i * 9..][..9];
        row[..3].copy_from_slice(&[kind, first, last]);
        idx::put_u16(row, 3, fixed_or_master);
        row[7] = (i as u8) * 0x11;
    }

    rom[PROGS..PROGS + 8].copy_from_slice(&[0x10, 8, 13, 23, 3, 4, 2, 1]);
    for i in 0..23 {
        let row = &mut rom[PROGS + 8 + i * 27..][..27];
        let (flags, freq) = match i {
            0 => (0x11, 810),
            1 => (0x01, 1080),
            2 => (0x01, 1325),
            3 => (0x01, mclk),
            4 => (0xa0, 1912),
            5..=7 => (0x12, 810),
            8..=10 => (0x22, 1912),
            _ => (0, 1700),
        };
        row[0] = flags;
        idx::put_u16(row, 1, freq);
        row[3] = i as u8;
        for s in 0..4 {
            row[13 + 3 * s..16 + 3 * s].copy_from_slice(&[s as u8, 70 + s as u8, 0x85]);
        }
        row[25] = i as u8 + 9;
        row[26] = 0xff;
    }

    rom[NAFLLS..NAFLLS + 6].copy_from_slice(&[0x10, 6, 15, 10, 0, 0]);
    rom[ADCS..ADCS + 9].copy_from_slice(&[0x10, 9, 3, 9, 0, 0, 0, 0, 0]);
    rom[CONTROLLERS..CONTROLLERS + 7].copy_from_slice(&[0x10, 7, 42, 10, 100, 0, 1]);
    for (i, (domain, id)) in [
        (0, 3),
        (0, 4),
        (0, 5),
        (0, 6),
        (0, 7),
        (0, 8),
        (1, 2),
        (3, 0),
        (5, 10),
    ]
    .into_iter()
    .enumerate()
    {
        let row = &mut rom[NAFLLS + 6 + (i + 1) * 15..][..15];
        row[..11].copy_from_slice(&[
            1,
            domain,
            id,
            40,
            0,
            i.min(6) as u8,
            0xff,
            if i < 6 { 27 } else { 59 },
            0,
            6,
            i as u8,
        ]);
        idx::put_u16(row, 11, 405);
        idx::put_u16(row, 13, 405);

        let row = &mut rom[CONTROLLERS + 7 + i * 42..][..42];
        row[..6].copy_from_slice(&[1, domain, id, 2, 1, 0]);
        idx::put_u32(row, 6, gain);
        idx::put_u32(row, 10, 0x3400);
        idx::put_u32(row, 14, 0x1200);
        idx::put_u32(row, 18, (-limit) as u32);
        idx::put_u32(row, 22, limit as u32);
        idx::put_u16(row, 26, 7);
        idx::put_u16(row, 28, (-8i16) as u16);
        idx::put_u16(row, 30, 5);
        idx::put_u16(row, 32, (-6i16) as u16);
        row[38] = 0xff;
    }
    for (i, id) in [3, 4, 5, 6, 7, 8, 0].into_iter().enumerate() {
        let offset = ADCS + 9 + (i + 1) * 3;
        rom[offset..offset + 3].copy_from_slice(&[2, 0, id]);
    }
    rom
}

fn parse_rom(rom: &[u8]) -> Option<ClkTables<'_>> {
    ClkTables::parse(rom, BIT, BASE, EXPANSION)
}

#[test]
fn synthetic_quadro_and_tesla_match_reference_windows() {
    // SHA-256 of each full SET window from NVD-450 verify_unit_clk.py,
    // with the synthetic ROM and ADC calibration above as its only inputs.
    let quad = [
        "bb3c7687004c85c200800a73e7177fd5f1304c8de585c11e8318d9c36ad5a0e8",
        "ce3750bb10e7296368e07ba2ce3b271bb1c9555e0573b97414b7b1ddb230ccbf",
        "ba5ee23652147af521a7093775c9e0173e5b172574026daea35e8470852290d3",
        "547547683e2c6e86e20cba352f5e3ae766ec4326c75c252d59a4d7df9d411650",
        "21fbaa9cb203304ebd127e108f46016c1ddf613e3b00286b0b367d813b5a9dd1",
        "ce2c843208ef77562a78f30e181f63711bd86b365696e6da4bc3767e56c6de33",
    ];
    let tesla = [
        "bb3c7687004c85c200800a73e7177fd5f1304c8de585c11e8318d9c36ad5a0e8",
        "6c28ea59006249cbf732af9f38eecd7621444c4853cdc837b3b82f5b6f54bdf6",
        "ba5ee23652147af521a7093775c9e0173e5b172574026daea35e8470852290d3",
        "547547683e2c6e86e20cba352f5e3ae766ec4326c75c252d59a4d7df9d411650",
        "26f49cdef679af80c293baea1d9f6fbc06d2994a556224fe6ddff5e09673c5db",
        "78dd5756bb0ddf8709afd2c384831d0fc8582a3748e8eb3e417fe6279ec1cb22",
    ];
    for (mclk, gain, limit, expected) in
        [(850, 0x10d000, 31250, quad), (877, 0x0f0000, 75000, tesla)]
    {
        let rom = synthetic_clk_rom(mclk, gain, limit);
        let tables = parse_rom(&rom).unwrap();
        assert!(tables.adc_ids().eq([3, 4, 5, 6, 7, 8, 0]));
        for (group, digest) in ClkGroup::ALL.into_iter().zip(expected) {
            let len = group.set_window().len;
            let mut out = vec![0xa5; len + 1];
            tables
                .encode_set(group, &mut out, Some(&CALIBRATION))
                .unwrap();
            assert_eq!(sha256(&out[..len]), digest, "{group:?}, MCLK {mclk}");
            assert_eq!(out[len], 0xa5);
        }
    }
}

#[test]
fn truncated_and_unsupported_roms_are_rejected() {
    let rom = synthetic_clk_rom(850, 0x10d000, 31250);
    for end in 0..rom.len() {
        assert!(parse_rom(&rom[..end]).is_none(), "prefix {end:#x}");
    }
    for offset in [
        13,
        DOMAINS,
        PROGS,
        NAFLLS,
        ADCS,
        CONTROLLERS,
        PROGS + 1,
        PROGS + 2,
        PROGS + 3,
        PROGS + 4,
        PROGS + 5,
        PROGS + 6,
        PROGS + 7,
    ] {
        let mut bad = rom.clone();
        bad[offset] = 0xff;
        assert!(parse_rom(&bad).is_none(), "unsupported byte {offset:#x}");
    }

    let mut bad = rom.clone();
    bad[14] = 27;
    assert!(parse_rom(&bad).is_none());
    idx::put_u32(&mut bad, TOKEN + 0x18, u32::MAX);
    bad[14] = 28;
    assert!(parse_rom(&bad).is_none());
    idx::put_u32(&mut bad, TOKEN + 0x18, 0);
    assert!(parse_rom(&bad).is_none());
    assert!(ClkTables::parse(&rom, u32::MAX, BASE, EXPANSION).is_none());
}

#[test]
fn malformed_rows_and_invalid_adc_output_are_rejected() {
    let rom = synthetic_clk_rom(850, 0x10d000, 31250);
    for (offset, value) in [
        (DOMAINS + 7, 3),
        (DOMAINS + 7 + 1, 23),
        (DOMAINS + 7 + 9 + 3, 10),
        (PROGS + 8 + 4 * 27, 0x32),
        (NAFLLS + 6 + 15 + 2, 32),
        (NAFLLS + 6 + 15 + 5, 7),
        (ADCS + 9 + 3 + 2, 4),
        (CONTROLLERS + 7 + 1, 10),
    ] {
        let mut bad = rom.clone();
        bad[offset] = value;
        assert!(parse_rom(&bad).is_none(), "bad row byte {offset:#x}");
    }

    let tables = parse_rom(&rom).unwrap();
    for group in ClkGroup::ALL {
        let mut short = vec![0x5a; group.set_window().len - 1];
        assert!(tables
            .encode_set(group, &mut short, Some(&CALIBRATION))
            .is_none());
        assert!(short.iter().all(|&b| b == 0x5a));
    }
    let mut adc = vec![0x5a; ADC_SET.len];
    let mut bad_cal = CALIBRATION;
    bad_cal[6] = (0, 16);
    for cal in [None, Some(&bad_cal)] {
        assert!(tables.encode_set(ClkGroup::Adc, &mut adc, cal).is_none());
        assert!(adc.iter().all(|&b| b == 0x5a));
    }
}

#[test]
fn set_and_status_windows_match_the_gv100_layout() {
    let layout = [
        ((0x079d30..0x07cfa0, 0x70, 0x190), None),
        (
            (0x07f3f0..0x08a370, 0x30, 0xb0),
            Some((0x159280..0x15a2a0, 0x30, 0x10)),
        ),
        (
            (0x079500..0x079d30, 0x30, 0x40),
            Some((0x0aabc0..0x0ab1d0, 0x10, 0x30)),
        ),
        (
            (0x07ebc0..0x07f3f0, 0x30, 0x40),
            Some((0x0ac840..0x0b8c50, 0x10, 0x620)),
        ),
        (
            (0x08a370..0x09a480, 0x110, 0x20),
            Some((0x0b8c50..0x108d60, 0x110, 0xa0)),
        ),
        (
            (0x07cfa0..0x07ebc0, 0x20, 0xe0),
            Some((0x0ab1d0..0x0ac840, 0x70, 0xb0)),
        ),
    ];
    let fields = |window: ClkWindow| (window.range(), window.header, window.entry);
    for (group, (set, status)) in ClkGroup::ALL.into_iter().zip(layout) {
        assert_eq!(fields(group.set_window()), set);
        assert_eq!(group.status_window().map(fields), status);
    }
}

fn synthetic_vf_status() -> Vec<u8> {
    let mut status = vec![0; VF_STATUS.header + VF_STATUS.entry * GPC_VF_POINTS];
    status[..6].copy_from_slice(&[5, 0xff, 5, 0, 132, 0]);
    status[8..24].fill(0xff);
    for i in 0..GPC_VF_POINTS {
        let row = clk_entry(&mut status, VF_STATUS, i);
        row[0] = 3;
        idx::put_u32(row, 8, 0x12345678); // Opaque field preceding the evaluated pair.
        idx::put_u32(row, 0x0c, 405 + i as u32 / 2 * 10);
        idx::put_u32(row, 0x10, LUT_MIN_UV + i as u32 * LUT_STEP_UV);
    }
    status
}

#[test]
fn vf_lookup_uses_voltage_ceiling_and_frequency_floor() {
    let status = synthetic_vf_status();
    let curve = ClkVfCurve::parse(&status).unwrap();
    assert_eq!(curve.points().count(), 128);
    assert_eq!(curve.min_voltage_for_freq(405), Some(450_000));
    assert_eq!(curve.min_voltage_for_freq(406), Some(462_500));
    assert_eq!(curve.min_voltage_for_freq(1036), None);
    assert_eq!(curve.freq_at_voltage(449_999), None);
    assert_eq!(curve.freq_at_voltage(462_499), Some(405));
    assert_eq!(curve.freq_at_voltage(462_500), Some(415));
    assert_eq!(curve.freq_at_voltage(1_300_000), Some(1035));
}

#[test]
fn vf_reader_rejects_truncation_invalid_headers_and_nonmonotonic_points() {
    let status = synthetic_vf_status();
    for cut in [0, VF_STATUS.header - 1, VF_STATUS.header, status.len() - 1] {
        assert!(ClkVfCurve::parse(&status[..cut]).is_none());
    }
    for (offset, value) in [(0, 1), (2, 1), (4, 127), (8, 0xfe), (VF_STATUS.header, 2)] {
        let mut bad = status.clone();
        bad[offset] = value;
        assert!(ClkVfCurve::parse(&bad).is_none());
    }
    for (point, offset, value) in [
        (0, 0x0c, 0),
        (127, 0x0c, 400),
        (0, 0x10, 0),
        (127, 0x10, 450_000),
    ] {
        let mut bad = status.clone();
        idx::put_u32(clk_entry(&mut bad, VF_STATUS, point), offset, value);
        assert!(ClkVfCurve::parse(&bad).is_none());
    }
}
