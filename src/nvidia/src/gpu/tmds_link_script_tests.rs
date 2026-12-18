extern crate std;
use super::*;
use std::{vec, vec::Vec};

/// Synthetic PROM image builder (made-up values, not taken from any VBIOS).
struct Img(Vec<u8>);

impl Img {
    fn put(&mut self, off: usize, bytes: &[u8]) {
        self.0[off..off + bytes.len()].copy_from_slice(bytes);
    }
    fn u16(&mut self, off: usize, v: u16) {
        self.put(off, &v.to_le_bytes());
    }
}

fn wr(addr: u32, v: u32) -> Vec<u8> {
    let mut s = vec![0x7a];
    s.extend_from_slice(&addr.to_le_bytes());
    s.extend_from_slice(&v.to_le_bytes());
    s
}

fn seq(addr: u32, vals: &[u32]) -> Vec<u8> {
    let mut s = vec![0x58];
    s.extend_from_slice(&addr.to_le_bytes());
    s.push(vals.len() as u8);
    for v in vals {
        s.extend_from_slice(&v.to_le_bytes());
    }
    s
}

fn rmw(addr: u32, mask: u32, v: u32) -> Vec<u8> {
    let mut s = vec![0x6e];
    for w in [addr, mask, v] {
        s.extend_from_slice(&w.to_le_bytes());
    }
    s
}

fn call(target: u16) -> Vec<u8> {
    let mut s = vec![0x5b];
    s.extend_from_slice(&target.to_le_bytes());
    s
}

fn script(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut s: Vec<u8> = parts.concat();
    s.push(0x71);
    s
}

const TABLE: u16 = 0x1000;
const ON_LIST: u16 = 0x1400;
const S_HIGH: u16 = 0x2000;
const S_MID: u16 = 0x2100;
const S_LOW: u16 = 0x2200;
const S_MIN: u16 = 0x2300;
const SUB_COMMON: u16 = 0x2800;
const SUB_BAND: u16 = 0x2900;
const SUB_BAND_HIGH: u16 = 0x2a00;

/// A BIT header with a `'B'` and a `'U'` token, a table with a DP record, a sublink A TMDS
/// record and a sublink B TMDS record (key `0x82`) with four clock bands.
fn image() -> Img {
    let mut m = Img(vec![0u8; 0x1_0000]);
    m.put(
        0x100,
        &[0xff, 0xb8, b'B', b'I', b'T', 0, 0x00, 0x01, 12, 6, 2, 0],
    );
    m.put(0x10c, &[0x42, 1, 4, 0, 0x00, 0x03]);
    m.put(0x112, &[0x55, 1, 3, 0, 0x00, 0x02]);
    m.u16(0x200, TABLE);
    // Table header: version, header size, entry size, count, unused.
    m.put(TABLE as usize, &[0x22, 5, 2, 3, 0]);
    m.u16(TABLE as usize + 5, 0x1100);
    m.u16(TABLE as usize + 7, 0x1200);
    m.u16(TABLE as usize + 9, 0x1300);
    // DP record with the same key: skipped on the output type.
    m.put(0x1100, &[6, 0, 0x82, 0x0f, 1, 1, 0, 0, 0, 0, 0, 0, 0xff, 0]);
    m.u16(0x1100 + 14, 0x1500);
    // Sublink A TMDS record, one unconditional entry.
    m.put(0x1200, &[2, 0, 0x41, 0x0f, 1, 1, 0, 0, 0, 0, 0, 0, 0xff, 0]);
    m.u16(0x1200 + 14, 0x1450);
    // Sublink B TMDS record: a conditional entry first, then the unconditional one.
    m.put(0x1300, &[2, 0, 0x82, 0x0f, 1, 2, 0, 0, 0, 0, 0, 0, 0x01, 0]);
    m.u16(0x1300 + 14, 0x1500);
    m.put(0x1300 + 18, &[0xff, 0]);
    m.u16(0x1300 + 20, ON_LIST);
    for (i, (min, s)) in [(34001, S_HIGH), (16501, S_MID), (6501, S_LOW), (0, S_MIN)]
        .into_iter()
        .enumerate()
    {
        m.u16(ON_LIST as usize + 4 * i, min);
        m.u16(ON_LIST as usize + 4 * i + 2, s);
    }
    // The conditional entry's list would pick a script that sets nothing.
    m.u16(0x1500, 0);
    m.u16(0x1502, 0x2f00);
    m.put(0x2f00, &[0x71]);
    // Sublink A list: one band.
    m.u16(0x1450, 0);
    m.u16(0x1452, 0x2400);

    // Common prologue: an untracked write, then an opcode the walk does not know, which
    // ends this sub-script only.
    let mut common = wr(0x4061_c0e8, 0x1234_5678);
    common.extend_from_slice(&[0x75, 0x07]);
    common.extend_from_slice(&wr(0x4061_c0ec, 0x1));
    m.put(SUB_COMMON as usize, &common);
    let band = |top: u32, pll: u32, ctl: u32| {
        script(&[
            rmw(0x4061_c144, 0x00ff_ffff, top),
            rmw(0x4061_c1c4, 0x00ff_ffff, top),
            vec![0x74, 0x32, 0x00],
            seq(0x4061_c00c, &[pll, 0x0000_0a00]),
            seq(0x4061_c014, &[0x0001_0000, ctl]),
        ])
    };
    m.put(
        SUB_BAND as usize,
        &band(0x1100_0000, 0x0a0b_0000, 0x0011_1111),
    );
    m.put(
        SUB_BAND_HIGH as usize,
        &band(0x2200_0000, 0x0c0d_0e00, 0x0022_2222),
    );

    m.put(
        S_HIGH as usize,
        &script(&[
            call(SUB_COMMON),
            seq(0x6061_c118, &[0x1a1a_1a1a, 0x1a]),
            wr(0x6061_c120, 0x0003_0303),
            call(SUB_BAND_HIGH),
        ]),
    );
    m.put(
        S_MID as usize,
        &script(&[
            call(SUB_COMMON),
            seq(0x6061_c118, &[0x2b2b_2b2b, 0x2b]),
            // Other sublink, SOR-relative only: not this link's drive.
            wr(0x4061_c118, 0x7777_7777),
            wr(0x6061_c120, 0x0404_0404),
            call(SUB_BAND),
        ]),
    );
    m.put(
        S_LOW as usize,
        &script(&[
            call(SUB_COMMON),
            wr(0x6061_c118, 0xffff_ffff),
            // Read-modify-write over a full write keeps every bit known.
            rmw(0x6061_c118, 0xffff_ff00, 0x0000_0019),
            wr(0x6061_c120, 0),
            rmw(0x4061_c144, 0x00ff_ffff, 0x3300_0000),
            seq(0x4061_c014, &[0x0001_0000, 0x0033_3333]),
        ]),
    );
    // Lowest band never writes the link control word: incomplete.
    m.put(
        S_MIN as usize,
        &script(&[
            seq(0x6061_c118, &[0x0101_0101, 0x01]),
            wr(0x6061_c120, 0),
            rmw(0x4061_c144, 0x00ff_ffff, 0x4400_0000),
        ]),
    );
    m.put(
        0x2400,
        &script(&[
            seq(0x6061_c118, &[0x0505_0505, 0x05]),
            wr(0x4061_c198, 0x0606_0606),
            wr(0x6061_c120, 0x0000_0001),
            call(SUB_BAND),
        ]),
    );
    m
}

fn read(img: &Img, key: u8, pclk_khz: u32) -> Option<TmdsLinkDrive> {
    read_prom_tmds_link_drive(
        |addr| {
            let off = (addr - 0x30_0000) as usize;
            u32::from_le_bytes([img.0[off], img.0[off + 1], img.0[off + 2], img.0[off + 3]])
        },
        key,
        pclk_khz,
    )
}

const MID: TmdsLinkDrive = TmdsLinkDrive {
    drive: 0x2b2b_2b2b,
    drive_lane4: Some(0x2b),
    preemphasis: 0x0404_0404,
    pad_band: 0x11,
    link_ctl: 0x0011_1111,
    link_pll: Some(0x0a0b_0000),
};

#[test]
fn link_key_combines_sublink_and_or_mask() {
    assert_eq!(tmds_link_key(0x2, true), 0x82);
    assert_eq!(tmds_link_key(0x1, false), 0x41);
    assert_eq!(tmds_link_key(0x4, true), 0x84);
}

#[test]
fn picks_the_band_by_pixel_clock_with_inclusive_lower_bounds() {
    let img = image();
    assert_eq!(read(&img, 0x82, 241_500), Some(MID));
    assert_eq!(read(&img, 0x82, 165_010), Some(MID));
    assert_eq!(read(&img, 0x82, 340_000), Some(MID));
    let high = read(&img, 0x82, 340_010).unwrap();
    assert_eq!(
        high,
        TmdsLinkDrive {
            drive: 0x1a1a_1a1a,
            drive_lane4: Some(0x1a),
            preemphasis: 0x0003_0303,
            pad_band: 0x22,
            link_ctl: 0x0022_2222,
            link_pll: Some(0x0c0d_0e00),
        }
    );
    let low = read(&img, 0x82, 165_000).unwrap();
    assert_eq!(
        low,
        TmdsLinkDrive {
            drive: 0xffff_ff19,
            drive_lane4: None,
            preemphasis: 0,
            pad_band: 0x33,
            link_ctl: 0x0033_3333,
            link_pll: None,
        }
    );
    assert_eq!(read(&img, 0x82, 65_010), Some(low));
}

#[test]
fn incomplete_band_script_yields_none() {
    let img = image();
    assert_eq!(read(&img, 0x82, 65_000), None);
    assert_eq!(read(&img, 0x82, 25_175), None);
}

#[test]
fn sublink_a_record_tracks_the_a_registers() {
    let img = image();
    let a = read(&img, 0x41, 148_500).unwrap();
    assert_eq!(a.drive, 0x0505_0505);
    assert_eq!(a.drive_lane4, Some(0x05));
    assert_eq!(a.preemphasis, 1);
    assert_eq!(a.pad_band, 0x11);
}

#[test]
fn missing_record_token_or_table_yields_none() {
    let img = image();
    assert_eq!(read(&img, 0x84, 148_500), None);
    let mut no_u = image();
    no_u.put(0x112, &[0x56]);
    assert_eq!(read(&no_u, 0x82, 148_500), None);
    let mut bad_ver = image();
    bad_ver.put(TABLE as usize, &[0x21]);
    assert_eq!(read(&bad_ver, 0x82, 148_500), None);
    let mut no_bit = image();
    no_bit.put(0x102, b"X");
    assert_eq!(read(&no_bit, 0x82, 148_500), None);
}

#[test]
fn self_calling_script_stops_at_the_depth_limit() {
    let mut img = image();
    img.put(S_MID as usize, &script(&[call(S_MID)]));
    assert_eq!(read(&img, 0x82, 241_500), None);
}

#[test]
fn a_register_sequence_cut_off_by_the_image_end_yields_none() {
    let mut img = image();
    // Band, PLL and link control from the sub-script, pre-emphasis from a plain write, then a
    // three-value sequence at 0xfff0 whose last value (0x61c120) runs past the image end.
    img.put(0xffe4, &call(SUB_BAND_HIGH));
    img.put(0xffe7, &wr(0x6061_c120, 0x0003_0303));
    let cut = seq(0x6061_c118, &[0x1a1a_1a1a, 0x1a, 0x0505_0505]);
    img.put(0xfff0, &cut[..0x10]);
    img.u16(ON_LIST as usize + 2, 0xffe4);
    assert_eq!(read(&img, 0x82, 340_010), None);
}

#[test]
fn a_short_instruction_ending_at_the_image_end_is_read() {
    let mut img = image();
    // The last write ends exactly at the image end, inside the last 13 bytes.
    img.put(0xffe6, &call(SUB_BAND_HIGH));
    img.put(0xffe9, &seq(0x6061_c118, &[0x1a1a_1a1a, 0x1a]));
    img.put(0xfff7, &wr(0x6061_c120, 0x0003_0303));
    img.u16(ON_LIST as usize + 2, 0xffe6);
    assert_eq!(
        read(&img, 0x82, 340_010),
        Some(TmdsLinkDrive {
            drive: 0x1a1a_1a1a,
            drive_lane4: Some(0x1a),
            preemphasis: 0x0003_0303,
            pad_band: 0x22,
            link_ctl: 0x0022_2222,
            link_pll: Some(0x0c0d_0e00),
        })
    );
}

#[test]
fn prom_values_near_u32_max_do_not_overflow() {
    // A sequence whose addresses would wrap past u32::MAX records nothing and does not panic.
    let mut img = image();
    img.put(
        S_MID as usize,
        &script(&[
            seq(0xffff_fffc, &[1, 2]),
            call(SUB_COMMON),
            seq(0x6061_c118, &[0x2b2b_2b2b, 0x2b]),
            wr(0x6061_c120, 0x0404_0404),
            call(SUB_BAND),
        ]),
    );
    assert_eq!(read(&img, 0x82, 241_500), Some(MID));
    // An eight-byte BIT token whose 32-bit table pointer is 0xffffffff.
    let mut img = image();
    img.put(
        0x100,
        &[0xff, 0xb8, b'B', b'I', b'T', 0, 0x00, 0x01, 12, 8, 2, 0],
    );
    img.put(0x10c, &[0x42, 1, 4, 0, 0x00, 0x03, 0, 0]);
    img.put(0x114, &[0x55, 1, 4, 0, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(read(&img, 0x82, 241_500), None);
}

#[test]
fn sequential_byte_reads_share_one_word_read() {
    let img = image();
    let mut reads = 0u32;
    let got = read_prom_tmds_link_drive(
        |addr| {
            reads += 1;
            let off = (addr - 0x30_0000) as usize;
            u32::from_le_bytes([img.0[off], img.0[off + 1], img.0[off + 2], img.0[off + 3]])
        },
        0x82,
        241_500,
    );
    assert_eq!(got, Some(MID));
    assert!(reads < 400, "{reads} PROM word reads");
}
