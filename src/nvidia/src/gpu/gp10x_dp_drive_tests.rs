//! Synthetic DP tables only: no VBIOS bytes. Every value below is made up for the test.
use super::*;

const BIT_AT: usize = 0x10;
const TOKEN_PTR_AT: usize = 0x40;
const TABLE_AT: usize = 0x80;

/// A ROM with a BIT directory holding one `'d'` token (`version`, `size`) whose data is a
/// 16-bit pointer to `table`.
fn rom_with_token(rom: &mut [u8], tok_version: u8, tok_size: u16, table: u16) {
    let hdr = [0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 2, 0];
    let mut i = 0;
    while i < hdr.len() {
        rom[BIT_AT + i] = hdr[i];
        i += 1;
    }
    // Token 0: an unrelated 'B' token; token 1: 'd'.
    let t0 = BIT_AT + 12;
    rom[t0] = b'B';
    let t1 = t0 + 6;
    rom[t1] = BIT_TOKEN_DP;
    rom[t1 + 1] = tok_version;
    idx::put_u16(rom, t1 + 2, tok_size);
    idx::put_u16(rom, t1 + 4, TOKEN_PTR_AT as u16);
    idx::put_u16(rom, TOKEN_PTR_AT, table);
}

/// A version 0x42 table: two output records (groups 0 and 1), two groups of ten 3-byte entries
/// where entry `n` is `{dc 0x10 + n, pe 0x40 + n, pu 0x80 + n}`.
fn v42_rom() -> [u8; 0x200] {
    let mut rom = [0u8; 0x200];
    rom_with_token(&mut rom, 1, 2, TABLE_AT as u16);
    let t = TABLE_AT;
    // version, header len 8, output entry len 2, 2 outputs, record hdr 0x13, 2 groups,
    // entry len 3, 10 per group.
    let h = [0x42, 8, 2, 2, 0x13, 2, 3, 10];
    let mut i = 0;
    while i < h.len() {
        rom[t + i] = h[i];
        i += 1;
    }
    idx::put_u16(&mut rom, t + 8, 0x140);
    idx::put_u16(&mut rom, t + 10, 0x160);
    // Record 0: type 6, mask 0x0f41, group 0. Record 1: type 6, mask 0x0f44, group 1.
    idx::put_u16(&mut rom, 0x140, 0x0006);
    idx::put_u16(&mut rom, 0x142, 0x0f41);
    rom[0x144] = 0x02;
    rom[0x140 + 0x11] = 0;
    idx::put_u16(&mut rom, 0x160, 0x0006);
    idx::put_u16(&mut rom, 0x162, 0x0f44);
    rom[0x160 + 0x11] = 1;
    let cfg = t + 8 + 2 * 2;
    let mut n = 0;
    while n < 20 {
        rom[cfg + n * 3] = 0x10 + n as u8;
        rom[cfg + n * 3 + 1] = 0x40 + n as u8;
        rom[cfg + n * 3 + 2] = 0x80 + n as u8;
        n += 1;
    }
    rom
}

#[test]
fn drive_luts_into_matches_drive_luts_and_drops_stale_valid_bits() {
    let rom = v42_rom();
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    let out = t.find_output(&rom, 6, 0x0044).unwrap().1;
    let mut luts = DpDriveLuts::EMPTY;
    luts.valid = u64::MAX;
    t.drive_luts_into(&rom, &out, &mut luts).unwrap();
    assert_eq!(luts, t.drive_luts(&rom, &out).unwrap());
    assert_eq!(luts.valid.count_ones(), 10);
    assert_eq!(
        luts.lookup(0, 0, 1),
        None,
        "a stale bit no longer marks entry 16 valid"
    );
}

#[test]
fn lut_index_is_stocks_pe_plus_vs_times_4_plus_pc_times_16() {
    assert_eq!(lut_index(0, 0, 0), 0);
    assert_eq!(lut_index(0, 3, 0), 3);
    assert_eq!(lut_index(1, 0, 0), 4);
    assert_eq!(lut_index(0, 0, 1), 0x10);
    assert_eq!(lut_index(2, 1, 0), 9);
    assert_eq!(lut_index(3, 3, 3), 3 + 12 + 0x30);
}

#[test]
fn v42_table_fills_the_ten_legal_pairs_of_the_outputs_group() {
    let rom = v42_rom();
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    assert_eq!((t.version, t.output_count, t.cfg_count()), (0x42, 2, 20));
    assert!(!t.has_postcursor());
    let out = t.find_output(&rom, 6, 0x0044).unwrap().1;
    assert_eq!((out.mask_hash, out.group), (0x0f44, 1));
    let luts = t.drive_luts(&rom, &out).unwrap();
    assert_eq!(luts.valid.count_ones(), 10);
    // Group 1 starts at entry 10; (VS 1, PE 2) is entry 10 + 4 + 2.
    let v = luts.lookup(1, 2, 0).unwrap();
    assert_eq!(
        (v.drive_current, v.preemphasis, v.tx_pu, v.postcursor),
        (0x10 + 16, 0x40 + 16, 0x80 + 16, 0)
    );
    // (VS 3, PE 0) is the last pair of the group.
    assert_eq!(luts.lookup(3, 0, 0).unwrap().drive_current, 0x10 + 19);
    assert_eq!(luts.lookup(0, 0, 0).unwrap().drive_current, 0x10 + 10);
    // DP-illegal and absent settings.
    assert_eq!(luts.lookup(2, 2, 0), None);
    assert_eq!(
        luts.lookup(0, 0, 1),
        None,
        "no postcursor levels in a 0x42 table"
    );
    assert_eq!(luts.lookup(4, 0, 0), None);
    // Group 0 output.
    let o0 = t.find_output(&rom, 6, 0x0041).unwrap().1;
    assert_eq!(
        t.drive_luts(&rom, &o0)
            .unwrap()
            .lookup(0, 3, 0)
            .unwrap()
            .preemphasis,
        0x40 + 3
    );
}

#[test]
fn v41_table_reads_the_postcursor_levels() {
    let mut rom = [0u8; 0x200];
    rom_with_token(&mut rom, 1, 2, TABLE_AT as u16);
    let t = TABLE_AT;
    // One output, record header 0x12 (has the group byte), 1 group of 40 4-byte entries.
    let h = [0x41, 8, 2, 1, 0x12, 1, 4, 40];
    let mut i = 0;
    while i < h.len() {
        rom[t + i] = h[i];
        i += 1;
    }
    idx::put_u16(&mut rom, t + 8, 0x1e0);
    idx::put_u16(&mut rom, 0x1e0, 0x0006);
    idx::put_u16(&mut rom, 0x1e2, 0x0f42);
    let cfg = t + 8 + 2;
    let mut n = 0;
    while n < 40 {
        rom[cfg + n * 4] = (n / 10) as u8; // postcursor level
        rom[cfg + n * 4 + 1] = n as u8;
        n += 1;
    }
    let tbl = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    assert!(tbl.has_postcursor());
    let out = tbl.output(&rom, 0).unwrap().unwrap();
    let luts = tbl.drive_luts(&rom, &out).unwrap();
    assert_eq!(luts.valid.count_ones(), 40);
    let v = luts.lookup(0, 1, 2).unwrap();
    assert_eq!((v.drive_current, v.postcursor), (21, 2));
    assert_eq!(luts.lookup(2, 1, 3).unwrap().drive_current, 30 + 7 + 1);
}

#[test]
fn missing_or_null_dp_table_is_none() {
    let mut rom = [0u8; 0x100];
    rom_with_token(&mut rom, 1, 2, 0);
    assert_eq!(DpInfoTable::find(&rom, BIT_AT as u32), Ok(None));
    rom[BIT_AT + 18] = b'x';
    assert_eq!(DpInfoTable::find(&rom, BIT_AT as u32), Ok(None));
}

#[test]
fn malformed_tables_are_errors_not_panics() {
    let rom = v42_rom();
    // Truncated before the drive-settings block ends.
    assert_eq!(
        DpInfoTable::find(&rom[..TABLE_AT + 20], BIT_AT as u32),
        Err(DpTableError::Bounds)
    );
    let mut bad = rom;
    bad[TABLE_AT] = 0x30;
    assert_eq!(
        DpInfoTable::find(&bad, BIT_AT as u32),
        Err(DpTableError::Version(0x30))
    );
    let mut bad = rom;
    bad[BIT_AT + 12 + 6 + 1] = 2;
    assert_eq!(
        DpInfoTable::find(&bad, BIT_AT as u32),
        Err(DpTableError::Token)
    );
    // A group past the drive-settings block.
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    let mut o = t.output(&rom, 1).unwrap().unwrap();
    o.group = 2;
    assert_eq!(t.drive_luts(&rom, &o), Err(DpTableError::Bounds));
    // Output index out of range; output pointer past the ROM.
    assert_eq!(t.output(&rom, 2), Err(DpTableError::Bounds));
    let mut bad = rom;
    idx::put_u16(&mut bad, TABLE_AT + 8, 0x1ff);
    assert_eq!(t.output(&bad, 0), Err(DpTableError::Bounds));
    assert_eq!(DpInfoTable::find(&[0u8; 4], 0), Err(DpTableError::Bit));
}

const REC_AT: usize = 0x300;

/// A ROM holding a table with header `h` (its output count byte is set from `recs`), one output
/// record per `(type, mask, group)` at `REC_AT + 0x20 * i`, and drive entries where byte `k` of
/// entry `n` is `k * 0x40 + n`.
fn table_rom(h: [u8; 8], recs: &[(u16, u16, u8)]) -> [u8; 0x400] {
    let mut rom = [0u8; 0x400];
    rom_with_token(&mut rom, 1, 2, TABLE_AT as u16);
    let mut i = 0;
    while i < h.len() {
        rom[TABLE_AT + i] = h[i];
        i += 1;
    }
    rom[TABLE_AT + 3] = recs.len() as u8;
    let mut r = 0;
    while r < recs.len() {
        let at = REC_AT + 0x20 * r;
        idx::put_u16(&mut rom, TABLE_AT + 8 + 2 * r, at as u16);
        idx::put_u16(&mut rom, at, recs[r].0);
        idx::put_u16(&mut rom, at + 2, recs[r].1);
        rom[at + 0x11] = recs[r].2;
        r += 1;
    }
    let cfg = TABLE_AT + 8 + 2 * recs.len();
    let len = usize::from(h[6]);
    let mut n = 0;
    while n < usize::from(h[5]) * usize::from(h[7]) {
        let mut k = 0;
        while k < len {
            rom[cfg + n * len + k] = (k * 0x40 + n) as u8;
            k += 1;
        }
        n += 1;
    }
    rom
}

/// A record of a version `version` table, for the match rule alone.
fn record(version: u8, type_hash: u16, mask_hash: u16) -> DpOutput {
    DpOutput {
        offset: REC_AT,
        type_hash,
        mask_hash,
        flags: 0,
        group: 0,
        version,
    }
}

#[test]
fn groups_are_entries_per_group_apart_not_ten_per_level() {
    // Version 0x42, two groups of 12 entries: group 1 starts at entry 12, not 10.
    let rom = table_rom([0x42, 8, 2, 0, 0x13, 2, 3, 12], &[(0x0006, 0x0f41, 1)]);
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    assert_eq!(t.cfg_count(), 24);
    let (_, out) = t.find_output(&rom, 6, 0x0041).unwrap();
    let luts = t.drive_luts(&rom, &out).unwrap();
    assert_eq!(luts.lookup(0, 0, 0).unwrap().drive_current, 12);
    assert_eq!(luts.lookup(3, 0, 0).unwrap().drive_current, 12 + 9);
    assert_eq!(luts.valid.count_ones(), 10);

    // Version 0x41, two groups of 44 entries: group 1's postcursor level 2 starts at entry
    // 44 + 20; the drive current is byte 1 of the entry.
    let rom = table_rom([0x41, 8, 2, 0, 0x13, 2, 4, 44], &[(0x0006, 0x0f41, 1)]);
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    let (_, out) = t.find_output(&rom, 6, 0x0041).unwrap();
    let luts = t.drive_luts(&rom, &out).unwrap();
    assert_eq!(luts.valid.count_ones(), 40);
    let v = luts.lookup(1, 1, 2).unwrap();
    assert_eq!(
        (v.postcursor, v.drive_current),
        (44 + 20 + 5, 0x40 + 44 + 20 + 5)
    );
}

#[test]
fn a_group_must_lie_inside_the_tables_drive_block() {
    // Version 0x41 with ten entries per group: a group's forty entries overlap the next
    // groups. Group 0 fits in four groups' entries; group 1 runs past them.
    let rom = table_rom(
        [0x41, 8, 2, 0, 0x13, 4, 4, 10],
        &[(0x0006, 0x0f41, 0), (0x0006, 0x0f42, 1)],
    );
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    let (_, g0) = t.find_output(&rom, 6, 0x0041).unwrap();
    assert_eq!(t.drive_luts(&rom, &g0).unwrap().valid.count_ones(), 40);
    let (_, g1) = t.find_output(&rom, 6, 0x0042).unwrap();
    assert_eq!(t.drive_luts(&rom, &g1), Err(DpTableError::Bounds));
    // A group number at or past the group count, even with bytes to spare in the ROM.
    let rom = table_rom([0x42, 8, 2, 0, 0x13, 1, 3, 20], &[(0x0006, 0x0f41, 1)]);
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    let (_, o) = t.find_output(&rom, 6, 0x0041).unwrap();
    assert_eq!(t.drive_luts(&rom, &o), Err(DpTableError::Bounds));
}

#[test]
fn the_last_matching_record_wins() {
    let rom = table_rom(
        [0x42, 8, 2, 0, 0x13, 3, 3, 10],
        &[
            (0x0006, 0x0f41, 0),
            (0x0006, 0x0f43, 2),
            (0x0006, 0x0f42, 1),
        ],
    );
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    // OR 1 matches records 0 and 1; record 1 is the later one.
    let (i, out) = t.find_output(&rom, 6, 0x0041).unwrap();
    assert_eq!((i, out.group, out.offset), (1, 2, REC_AT + 0x20));
    let luts = t.drive_luts(&rom, &out).unwrap();
    assert_eq!(luts.lookup(0, 0, 0).unwrap().drive_current, 20);
    // OR 2 matches records 1 and 2; record 2 is the later one.
    assert_eq!(t.find_output(&rom, 6, 0x0042).unwrap().0, 2);
    assert_eq!(t.find_output(&rom, 6, 0x0048), None);
}

#[test]
fn unreadable_records_are_skipped() {
    let mut rom = table_rom(
        [0x42, 8, 2, 0, 0x13, 1, 3, 10],
        &[(0x0006, 0x0f41, 0), (0x0006, 0x0f41, 0)],
    );
    // Record 1 matches too, and its bytes up to the group byte are in the ROM, but its nineteen
    // bytes run past the end.
    let at = rom.len() - 0x12;
    idx::put_u16(&mut rom, TABLE_AT + 10, at as u16);
    idx::put_u16(&mut rom, at, 0x0006);
    idx::put_u16(&mut rom, at + 2, 0x0f41);
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    assert_eq!(t.output(&rom, 1), Err(DpTableError::Bounds));
    assert_eq!(t.find_output(&rom, 6, 0x0041).unwrap().0, 0);
}

#[test]
fn record_match_compares_type_location_and_caps_and_ignores_heads() {
    let d = (0x0006, 0x0f41);
    for v in [0x40, 0x41, 0x42] {
        assert!(record(v, 0x0006, 0x0f41).matches(d.0, d.1));
        // Heads (mask bits 15:8) are not compared.
        assert!(record(v, 0x0006, 0x0141).matches(d.0, d.1));
        assert!(record(v, 0x0006, 0x0041).matches(d.0, 0x0e41));
        // Type bits 7:6 are not compared.
        assert!(record(v, 0x00c6, 0x0f41).matches(d.0, d.1));
        // Type, location and caps bits 15:8 must be equal.
        assert!(!record(v, 0x0002, 0x0f41).matches(d.0, d.1));
        assert!(!record(v, 0x0016, 0x0f41).matches(d.0, d.1));
        assert!(!record(v, 0x0106, 0x0f41).matches(d.0, d.1));
        assert!(!record(v, 0x0006, 0x0f41).matches(0x8006, d.1));
    }
}

#[test]
fn record_match_needs_the_or_masks_to_overlap() {
    for v in [0x40, 0x41, 0x42] {
        // Overlap is enough: neither has to hold the other.
        assert!(record(v, 0x0006, 0x0f43).matches(6, 0x0f41));
        assert!(record(v, 0x0006, 0x0f41).matches(6, 0x0f43));
        assert!(record(v, 0x0006, 0x0f43).matches(6, 0x0f46));
        assert!(!record(v, 0x0006, 0x0f42).matches(6, 0x0f41));
        // Only OR bits 3:0 count: bits 5:4 alone are no overlap.
        assert!(!record(v, 0x0006, 0x0f10).matches(6, 0x0f10));
        assert!(record(v, 0x0006, 0x0f71).matches(6, 0x0f41));
        // No OR bits at all match nothing.
        assert!(!record(v, 0x0006, 0x0f40).matches(6, 0x0f40));
    }
}

#[test]
fn record_match_link_bits_overlap_from_0x41_and_are_equal_in_0x40() {
    // Link bits are mask bits 7:6: 0x40 = link A, 0x80 = link B, 0xc0 = both.
    for v in [0x41, 0x42] {
        assert!(record(v, 6, 0x0fc1).matches(6, 0x0f41));
        assert!(record(v, 6, 0x0f41).matches(6, 0x0fc1));
        assert!(!record(v, 6, 0x0f81).matches(6, 0x0f41));
        // No link bits on either side is no overlap.
        assert!(!record(v, 6, 0x0f01).matches(6, 0x0f01));
    }
    assert!(record(0x40, 6, 0x0f41).matches(6, 0x0f41));
    assert!(record(0x40, 6, 0x0f01).matches(6, 0x0f01));
    assert!(!record(0x40, 6, 0x0fc1).matches(6, 0x0f41));
    assert!(!record(0x40, 6, 0x0f41).matches(6, 0x0fc1));
    assert!(!record(0x40, 6, 0x0f81).matches(6, 0x0f41));
}

#[test]
fn record_match_skips_the_link_test_for_a_non_zero_location() {
    // Location 1 (type bits 5:4): the link bits are not compared in any version.
    for v in [0x40, 0x41, 0x42] {
        assert!(record(v, 0x0016, 0x0f81).matches(0x0016, 0x0f41));
        assert!(record(v, 0x0016, 0x0f01).matches(0x0016, 0x0f01));
        assert!(record(v, 0x0026, 0x0fc1).matches(0x0026, 0x0f41));
    }
}

#[test]
fn the_group_byte_is_read_at_0x11_whatever_the_record_length() {
    // Version 0x41 with a 12-byte record length: the group byte still comes from +0x11.
    let rom = table_rom([0x41, 8, 2, 0, 0x0c, 2, 4, 40], &[(0x0006, 0x0f41, 1)]);
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    assert_eq!(t.output_header_len, 0x0c);
    let out = t.output(&rom, 0).unwrap().unwrap();
    assert_eq!((out.group, out.version), (1, 0x41));
    let luts = t.drive_luts(&rom, &out).unwrap();
    assert_eq!(luts.lookup(0, 0, 0).unwrap().postcursor, 40);
    // The same for version 0x40.
    let rom = table_rom([0x40, 8, 2, 0, 0x05, 2, 4, 40], &[(0x0006, 0x0f41, 1)]);
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    assert_eq!(t.output(&rom, 0).unwrap().unwrap().group, 1);
}

#[test]
fn output_hashes_carry_caps_15_8_and_the_link_bits_for_dp_like_types() {
    // Type 6, heads 0xf, location 1, OR 4; caps bits 15:8 = 0xab, link bits (5:4) = 2.
    let path = 0x0410_0f06;
    let e = Dcb4xDeviceEntry::decode(path, 0x0000_ab20);
    assert_eq!(output_hashes(&e), (0xab16, 0x0f84));
    // Bits outside caps 15:8 and 5:4 do not reach the hashes.
    let e = Dcb4xDeviceEntry::decode(path, 0xffff_00cf);
    assert_eq!(output_hashes(&e), (0x0016, 0x0f04));
    for ty in [2u32, 3, 8] {
        let e = Dcb4xDeviceEntry::decode((path & !0xf) | ty, 0x0000_ab20);
        assert_eq!(output_hashes(&e), (0xab10 | ty as u16, 0x0f84));
    }
    // Other types get neither.
    let e = Dcb4xDeviceEntry::decode(path & !0xf, 0x0000_ab20);
    assert_eq!(output_hashes(&e), (0x0010, 0x0f04));
}

#[test]
fn caps_15_8_select_the_record() {
    let rom = table_rom(
        [0x42, 8, 2, 0, 0x13, 2, 3, 10],
        &[(0x0006, 0x0f41, 0), (0x0106, 0x0f41, 1)],
    );
    let t = DpInfoTable::find(&rom, BIT_AT as u32).unwrap().unwrap();
    let path = 0x0100_0f06;
    let (th, mh) = output_hashes(&Dcb4xDeviceEntry::decode(path, 0x0000_0010));
    assert_eq!(t.find_output(&rom, th, mh).unwrap().1.group, 0);
    let (th, mh) = output_hashes(&Dcb4xDeviceEntry::decode(path, 0x0000_0110));
    assert_eq!(t.find_output(&rom, th, mh).unwrap().1.group, 1);
    let (th, mh) = output_hashes(&Dcb4xDeviceEntry::decode(path, 0x0000_0210));
    assert_eq!(t.find_output(&rom, th, mh), None);
}
